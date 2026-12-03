// the clip buffer: obs keeps it in memory as its replay buffer, or this keeps it on disk as short pieces and the helper joins the newest of them into a clip
#include "prelude.hpp"
#include "app/clip_buffer.hpp"
#include "notify/clip_sound.hpp"
#include "app/capture_context.hpp"

#include <QDateTime>
#include <QFileInfo>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QStringList>
#include <deque>
#include <optional>
#include <util/config-file.h>
#include <util/platform.h>
#include <vector>

#include "core/app_icon.hpp"
#include "core/async.hpp"
#include "core/graphics_device.hpp"
#include "core/helper_client.hpp"
#include "core/json_lite.hpp"
#include "core/locale.hpp"
#include "core/shared_values.hpp"
#include "core/state.hpp"
#include "core/state_files.hpp"
#include "core/win32.hpp"
#include "notify/clip_toast.hpp"
#include "shell/shell_views.hpp"
#include "windows/clips_window.hpp"

namespace rk {

namespace {

enum class Mode { Memory, Disk };

// the length of one piece; a clip is cut from whole pieces, so the buffer holds the clip length plus about one piece
constexpr int kPieceSeconds = 10;
// a split lands on the next keyframe and the next audio packet after it
constexpr int kSplitWaitMs = 6000;
constexpr int kStopCheckMs = 100;
constexpr ULONGLONG kGraphicsFailureMatchMs = 1000;
constexpr qint64 kCaptureStallMs = 5000;
constexpr auto kNoPacketRevision = UINT64_MAX;

struct Piece {
	std::string path;
	qint64 startMs = 0;
	qint64 endMs = 0;
	qint64 captureStartMs = 0;
	qint64 captureEndMs = 0;
	std::uint64_t group = 0;
};

Mode g_mode = Mode::Memory;
obs_output_t *g_out = nullptr;
obs_encoder_t *g_video = nullptr;
std::vector<obs_encoder_t *> g_audio;
std::deque<Piece> g_pieces;
Piece g_current;
GraphicsState g_outputGraphics;
std::atomic<std::uint64_t> g_packetGraphics{kNoPacketRevision};
std::optional<GraphicsState> g_failedGraphics;
ULONGLONG g_matchGraphicsUntil = 0;
bool g_diskStopRequested = false;
std::optional<long long> g_pendingStop;
QPointer<QTimer> g_stopTimer;
std::future<void> g_outputRelease;
std::uint64_t g_pieceGroup = 0;
std::uint64_t g_startRequest = 0;
std::optional<std::uint64_t> g_startAfterDisk;
std::uint64_t g_diskStateStamp = 0;
std::atomic<qint64> firstFrameAt{0}, lastFrameAt{0}, lastKeyframeAt{0};

void ReportState();

void CapturePacket(obs_output_t *output, encoder_packet *packet, encoder_packet_time *time, void *)
{
	if (!packet || packet->type != OBS_ENCODER_VIDEO || !time || time->cts == 0)
		return;
	const uint64_t now = os_gettime_ns();
	if (time->cts > now || now - time->cts > 3600000000000ULL)
		return;
	const qint64 at = qint64(GetTickCount64()) - qint64((now - time->cts) / 1000000ULL);
	qint64 empty = 0;
	firstFrameAt.compare_exchange_strong(empty, at);
	lastFrameAt.store(qMax(lastFrameAt.load(), at));
	if (packet->keyframe)
		lastKeyframeAt.store(at);
	const auto graphics = GraphicsStatus();
	if (!graphics.Lost() && time->cts >= GraphicsReadySince() && g_packetGraphics.exchange(graphics.revision) != graphics.revision && g_callbacks) {
		QMetaObject::invokeMethod(g_callbacks, [output]() {
			if (g_out == output) {
				ReportState();
				RefreshTrayIcon();
			}
		}, Qt::QueuedConnection);
	}
}
std::vector<std::string> g_doomed;
QPointer<QTimer> g_purgeTimer;
QPointer<QTimer> g_splitTimer;
// a split was asked for and the muxer has not moved to the next piece yet
bool g_splitAsked = false;
int g_clipSeconds = 20;
bool g_saving = false;
QStringList g_savePieceNames;
bool g_awaitingSplit = false;
int g_saveGen = 0;
// when the running save was pressed, the number the helper knows it by; a time and not the count above, which starts over with obs while the helper may not
qint64 g_saveStamp = 0;
// the encoders came from the recording output of obs, so a recording and the buffer share one encode
bool g_sharedEncoders = false;
// a stop that is only the first half of moving onto those encoders, which keeps the pieces already recorded
bool g_restartShared = false;
bool g_closing = false;
bool g_resumeAfterClose = false;
bool g_shuttingDown = false;
obs_hotkey_id g_saveHotkey = OBS_INVALID_HOTKEY_ID;
std::vector<obs_key_combination_t> g_mirrored;
QString g_gameName, g_saveFormat, g_saveFolder;
qint64 g_memoryNameUntil = 0;
qint64 g_memoryStartedMs = 0;
qint64 g_memoryPredictedUntilMs = 0;

qint64 NowMs()
{
	return QDateTime::currentMSecsSinceEpoch();
}

QString PieceDir()
{
	return TempScratchPath() + QLatin1Char('/') + QString::fromLatin1(kTempClipBufferFolder);
}

const char *ModeName(Mode mode)
{
	return mode == Mode::Disk ? "disk" : "memory";
}

// the mode is known before the helper is up, since obs starts the buffer while it loads: the setting is read straight from the settings file, and anything but memory is disk the way the helper reads it
Mode ModeFromSettingsFile()
{
	QFile file(StateFilePath(QString::fromLatin1(kSettingsFile)));
	QString chosen;
	if (file.open(QIODevice::ReadOnly) && file.size() < 4 * 1024 * 1024)
		chosen = QJsonDocument::fromJson(file.readAll()).object().value(QStringLiteral("recordingBuffer")).toString();
	return chosen == QLatin1String("memory") ? Mode::Memory : Mode::Disk;
}

bool DiskActive()
{
	return g_out && obs_output_active(g_out);
}

bool DiskCapturing()
{
	const auto graphics = GraphicsStatus();
	const auto last = lastFrameAt.load();
	return !g_pendingStop && DiskActive() && !graphics.Lost() && g_packetGraphics.load() == graphics.revision &&
	       last > 0 && qint64(GetTickCount64()) - last < kCaptureStallMs;
}

bool DiskCanSaveRetained()
{
	return g_mode == Mode::Disk && !g_pieces.empty();
}

// an encode error that a confirmed graphics loss explains, so the buffer starts again once obs recovers
bool DiskWaitsForGraphics()
{
	return g_failedGraphics && !g_matchGraphicsUntil;
}

// what the helper was last told, -1 before the first report
int g_sentCapturing = -1;
int g_sentRetained = -1;

std::string DiskStateQuery(const char *activeKey)
{
	g_diskStateStamp = std::max<std::uint64_t>(g_diskStateStamp + 1, os_gettime_ns());
	const bool capturing = DiskCapturing();
	const bool retained = DiskCanSaveRetained();
	g_sentCapturing = capturing;
	g_sentRetained = retained;
	return std::string("?") + activeKey + (capturing ? "=1" : "=0") + (retained ? "&retained=1" : "&retained=0") + "&clipStamp=" + std::to_string(g_diskStateStamp);
}

void ReportState()
{
	const std::string path = "/clip-buffer/state" + DiskStateQuery("active");
	RunAsync([path]() { HttpRequest("POST", path.c_str(), nullptr, 2000); });
}

// capturing also ends on its own when the frames stall, which no event says, so the ticks the buffer runs anyway look for it; the helper keeps what it was told for as long as the plugin is connected
void ReportStateIfChanged()
{
	if (int(DiskCapturing()) != g_sentCapturing || int(DiskCanSaveRetained()) != g_sentRetained)
		ReportState();
}

void ForgetPiece(const std::string &path)
{
	const QString name = QFileInfo(QString::fromStdString(path)).fileName();
	if (!g_savePieceNames.contains(name, Qt::CaseInsensitive) && (!os_unlink(path.c_str()) || !os_file_exists(path.c_str())))
		return;
	// still held by the muxer or a reader; tried again on the next sweep
	g_doomed.push_back(path);
}

void ClearPieceDir()
{
	QDir dir(PieceDir());
	if (!dir.exists())
		return;
	for (const QFileInfo &info : dir.entryInfoList({QStringLiteral("*.mp4"), QStringLiteral("*.mkv")}, QDir::Files))
		ForgetPiece(QDir::toNativeSeparators(info.absoluteFilePath()).toStdString());
}

// pieces older than the clip length plus a spare piece are no use to any clip and go; never while a save is reading them
void Purge()
{
	if (g_saving || g_pendingStop)
		return;
	std::vector<std::string> doomed;
	doomed.swap(g_doomed);
	for (const std::string &path : doomed)
		ForgetPiece(path);
	const qint64 keepFrom = NowMs() - qint64(g_clipSeconds + 2 * kPieceSeconds) * 1000;
	while (!g_pieces.empty() && g_pieces.front().endMs < keepFrom) {
		ForgetPiece(g_pieces.front().path);
		g_pieces.pop_front();
	}
}

// the time split of the obs mp4 writer only fires on a keyframe that lands within a millisecond of the piece length, so one frame the encoder drops moves every later keyframe off that grid and the writer never splits by time again, leaving one piece that grows for as long as clipping runs; the pieces are split from here instead, on the first keyframe after the piece length
void SplitWhenDue()
{
	if (g_pendingStop || !DiskActive() || g_splitAsked || g_current.path.empty() || NowMs() - g_current.startMs < qint64(kPieceSeconds) * 1000)
		return;
	g_splitAsked = true;
	calldata_t cd = {};
	proc_handler_call(obs_output_get_proc_handler(g_out), "split_file", &cd);
	calldata_free(&cd);
}

void ReleaseEncoders()
{
	if (g_video)
		obs_encoder_release(g_video);
	g_video = nullptr;
	for (obs_encoder_t *audio : g_audio)
		obs_encoder_release(audio);
	g_audio.clear();
	g_sharedEncoders = false;
}

void OnFileChanged(void *, calldata_t *cd);
void OnOutputStop(void *, calldata_t *cd);
void StartDisk(bool keepPieces);
void SendSave();

void DisconnectOutput(obs_output_t *output)
{
	obs_output_remove_packet_callback(output, CapturePacket, nullptr);
	signal_handler_t *handler = obs_output_get_signal_handler(output);
	signal_handler_disconnect(handler, "file_changed", OnFileChanged, output);
	signal_handler_disconnect(handler, "stop", OnOutputStop, output);
}

void StartAfterDrain()
{
	if (g_startAfterDisk != g_startRequest) {
		g_startAfterDisk.reset();
		return;
	}
	if (g_out || g_pendingStop || g_closing || g_shuttingDown || GraphicsStatus().Lost())
		return;
	g_startAfterDisk.reset();
	g_failedGraphics.reset();
	ClipBufferStart(true);
}

void ResumeAfterGraphics()
{
	if (!g_failedGraphics || g_closing || g_shuttingDown || g_mode != Mode::Disk)
		return;
	if (g_matchGraphicsUntil && GetTickCount64() > g_matchGraphicsUntil) {
		g_failedGraphics.reset();
		return;
	}
	const GraphicsState current = GraphicsStatus();
	if (current.Lost())
		g_matchGraphicsUntil = 0;
	if (current.RecoveredSince(*g_failedGraphics)) {
		g_failedGraphics.reset();
		ClipBufferStart(true);
	}
}

void DiskStopped(long long code)
{
	if (g_shuttingDown)
		return;
	const bool movingEncoders = g_restartShared;
	g_restartShared = false;
	if (movingEncoders && code == OBS_OUTPUT_SUCCESS) {
		// the piece that was being written is finished by the stop and stays part of the buffer
		if (!g_current.path.empty() && os_file_exists(g_current.path.c_str())) {
			g_current.endMs = NowMs();
			if (g_current.captureStartMs == 0) g_current.captureStartMs = firstFrameAt.load();
			g_current.captureEndMs = lastFrameAt.load();
			g_pieces.push_back(g_current);
		}
		g_current = Piece();
		g_startAfterDisk = g_startRequest;
		StartAfterDrain();
		return;
	}
	if (g_purgeTimer)
		g_purgeTimer->stop();
	if (g_splitTimer)
		g_splitTimer->stop();
	if (g_awaitingSplit) {
		g_awaitingSplit = false;
		SendSave();
	}
	const bool preserve = code != OBS_OUTPUT_SUCCESS && g_mode == Mode::Disk && !g_closing;
	if (preserve && code == OBS_OUTPUT_ENCODE_ERROR && (!g_diskStopRequested || movingEncoders)) {
		const auto lastPacketGraphics = g_packetGraphics.load();
		g_failedGraphics = lastPacketGraphics == kNoPacketRevision ? g_outputGraphics : GraphicsState{lastPacketGraphics};
		const auto status = GraphicsStatus();
		g_matchGraphicsUntil = status.revision == g_failedGraphics->revision ? GetTickCount64() + kGraphicsFailureMatchMs : 0;
	}
	if (preserve) {
		++g_pieceGroup;
		if (!g_current.path.empty())
			g_doomed.push_back(g_current.path);
	} else {
		g_pieces.clear();
		// the muxer lets go of its last file a moment after it reports the stop
		QTimer::singleShot(1500, g_callbacks, []() {
			if (!g_out && !g_pendingStop && g_pieces.empty())
				ClearPieceDir();
		});
	}
	g_current = Piece();
	g_splitAsked = false;
	ReportState();
	RefreshTrayIcon();
	blog(LOG_INFO, "[replaykit] disk clip buffer stopped");
	if (g_resumeAfterClose && !g_closing)
		ClipBufferCancelClose();
	StartAfterDrain();
	ResumeAfterGraphics();
}

void FinishDiskStopWhenInactive()
{
	if (!g_pendingStop || g_shuttingDown || DiskActive())
		return;
	if (!g_outputRelease.valid()) {
		// even an inactive output can wait for the writer or a shared encoder lock when released
		try {
			g_outputRelease = std::async(std::launch::async, [output = g_out, video = g_video, audio = g_audio]() {
				DisconnectOutput(output);
				obs_output_release(output);
				obs_encoder_release(video);
				for (obs_encoder_t *encoder : audio)
					obs_encoder_release(encoder);
			});
		} catch (const std::exception &ex) {
			g_stopTimer->stop();
			blog(LOG_ERROR, "[replaykit] could not start disk clip cleanup: %s", ex.what());
			return;
		}
		g_out = nullptr;
		g_video = nullptr;
		g_audio.clear();
		g_sharedEncoders = false;
	}
	if (g_outputRelease.wait_for(std::chrono::seconds(0)) != std::future_status::ready)
		return;
	g_outputRelease.get();
	const long long code = *g_pendingStop;
	g_pendingStop.reset();
	g_stopTimer->stop();
	DiskStopped(code);
}

// a piece is finished when the muxer moves on to the next file; a save waiting on that split goes ahead from here
void PieceChanged(const std::string &next, qint64 captureAt)
{
	const qint64 now = NowMs();
	g_splitAsked = false;
	if (!g_current.path.empty()) {
		g_current.endMs = now;
		if (g_current.captureStartMs == 0) g_current.captureStartMs = firstFrameAt.load();
		g_current.captureEndMs = captureAt;
		g_pieces.push_back(g_current);
	}
	g_current = Piece{next, now, 0, captureAt, 0, g_pieceGroup};
	if (g_awaitingSplit) {
		g_awaitingSplit = false;
		SendSave();
	}
}

void OnFileChanged(void *output, calldata_t *cd)
{
	const char *next = calldata_string(cd, "next_file");
	const std::string path = next ? next : "";
	const qint64 captured = lastKeyframeAt.load();
	if (g_callbacks)
		QMetaObject::invokeMethod(g_callbacks, [output, path, captured]() {
			if (g_out == output)
				PieceChanged(path, captured);
		}, Qt::QueuedConnection);
}

void OnOutputStop(void *output, calldata_t *cd)
{
	const long long code = calldata_int(cd, "code");
	if (code != OBS_OUTPUT_SUCCESS)
		blog(LOG_WARNING, "[replaykit] disk clip buffer stopped with code %lld", code);
	if (g_callbacks)
		QMetaObject::invokeMethod(g_callbacks, [output, code]() {
			if (g_out != output || g_shuttingDown)
				return;
			if (g_pendingStop) {
				if (*g_pendingStop == OBS_OUTPUT_SUCCESS)
					g_pendingStop = code;
				return;
			}
			// obs signals stop before the encoder drains, and releasing the output would wait on it
			g_pendingStop = code;
			ReportState();
			RefreshTrayIcon();
			g_stopTimer->start();
			FinishDiskStopWhenInactive();
		}, Qt::QueuedConnection);
}

std::string ProfileString(config_t *config, const char *section, const char *key)
{
	const char *value = config ? config_get_string(config, section, key) : nullptr;
	return value ? value : "";
}

QString GameName(const QString &name)
{
	if (name.size() > 160)
		return {};
	QString clean;
	const QString unsafe = QStringLiteral("<>:\"/\\|?*%");
	for (QChar letter : name) {
		if (letter.isNull() || letter.category() == QChar::Other_Control)
			return {};
		clean += unsafe.contains(letter) ? QChar('-') : letter;
	}
	clean = clean.simplified().left(80);
	if (!clean.isEmpty() && clean.back().isHighSurrogate())
		clean.chop(1);
	while (clean.endsWith('.') || clean.endsWith(' '))
		clean.chop(1);
	return clean;
}

// clips of a game go in a folder named after it inside the clip folder; the screenshots folder and windows device names stay with the clip folder itself
QString GameFolder(const QString &game)
{
	static const QStringList reserved = {QStringLiteral("screenshots"), QStringLiteral("con"), QStringLiteral("prn"), QStringLiteral("aux"), QStringLiteral("nul")};
	const QString lower = game.toLower();
	const bool device = lower.size() == 4 && (lower.startsWith(QStringLiteral("com")) || lower.startsWith(QStringLiteral("lpt"))) && lower[3] >= '1' && lower[3] <= '9';
	return game.isEmpty() || device || reserved.contains(lower) ? QString() : game;
}

QString ReplayFormat(const QString &game, QString format, QString prefix, const QString &suffix)
{
	const QString name = GameName(game);
	if (!name.isEmpty())
		prefix = name;
	if (format.isEmpty())
		format = QStringLiteral("%CCYY-%MM-%DD %hh-%mm-%ss");
	if (!prefix.isEmpty())
		format.prepend(prefix + " ");
	if (!suffix.isEmpty())
		format += " " + suffix;
	return format;
}

QString CurrentReplayFormat()
{
	config_t *config = obs_frontend_get_profile_config();
	return ReplayFormat(g_gameName, QString::fromStdString(ProfileString(config, "Output", "FilenameFormatting")),
		QString::fromStdString(ProfileString(config, "SimpleOutput", "RecRBPrefix")), QString::fromStdString(ProfileString(config, "SimpleOutput", "RecRBSuffix")));
}

void ApplyMemoryName()
{
	if (g_mode != Mode::Memory || NowMs() < g_memoryNameUntil)
		return;
	obs_output_t *output = obs_frontend_get_replay_buffer_output();
	if (!output)
		return;
	// obs makes the folder itself when the replay is written
	const QString folder = GameFolder(g_gameName);
	const QByteArray format = (folder.isEmpty() ? CurrentReplayFormat() : folder + '/' + CurrentReplayFormat()).toUtf8();
	obs_data_t *current = obs_output_get_settings(output);
	const bool changed = format != obs_data_get_string(current, "format");
	obs_data_release(current);
	if (changed) {
		obs_data_t *settings = obs_data_create();
		obs_data_set_string(settings, "format", format.constData());
		obs_output_update(output, settings);
		obs_data_release(settings);
	}
	obs_output_release(output);
}

// the encoders obs has put on its recording output once it has recorded or run its replay buffer; taking them means a recording and this buffer share one encode instead of two
bool TakeRecordingEncoders()
{
	obs_output_t *recording = obs_frontend_get_recording_output();
	if (!recording)
		return false;
	obs_encoder_t *video = obs_output_get_video_encoder(recording);
	std::vector<obs_encoder_t *> audio;
	for (size_t i = 0; i < MAX_AUDIO_MIXES; i++) {
		obs_encoder_t *track = obs_output_get_audio_encoder(recording, i);
		if (!track)
			break;
		audio.push_back(track);
	}
	if (video && !audio.empty()) {
		g_video = obs_encoder_get_ref(video);
		for (obs_encoder_t *track : audio)
			if (obs_encoder_t *held = obs_encoder_get_ref(track))
				g_audio.push_back(held);
	}
	obs_output_release(recording);
	if (g_video && !g_audio.empty() && g_audio.size() == audio.size())
		return true;
	ReleaseEncoders();
	return false;
}

// the same encoders obs builds for its recording and replay buffer, from the same profile: the advanced output encoder, its saved settings, the rescale, and one audio encoder for each recorded track
bool BuildEncoders(config_t *config)
{
	std::string encoderId = ProfileString(config, "AdvOut", "RecEncoder");
	const bool useStream = encoderId.empty() || encoderId == "none";
	if (useStream)
		encoderId = ProfileString(config, "AdvOut", "Encoder");
	if (encoderId.empty())
		return false;
	char *profile = obs_frontend_get_current_profile_path();
	const std::string settingsPath = std::string(profile ? profile : "") + (useStream ? "/streamEncoder.json" : "/recordEncoder.json");
	bfree(profile);
	obs_data_t *settings = obs_data_create_from_json_file_safe(settingsPath.c_str(), "bak");
	if (!settings)
		settings = obs_data_create();
	g_video = obs_video_encoder_create(encoderId.c_str(), "replaykit_clip_buffer_video", settings, nullptr);
	obs_data_release(settings);
	if (!g_video)
		return false;
	obs_encoder_set_video(g_video, obs_get_video());
	const std::string rescale = ProfileString(config, "AdvOut", "RecRescaleRes");
	const int filter = (int)config_get_int(config, "AdvOut", "RecRescaleFilter");
	unsigned int cx = 0, cy = 0;
	if (!useStream && filter != OBS_SCALE_DISABLE && sscanf_s(rescale.c_str(), "%ux%u", &cx, &cy) == 2 && cx >= 16 && cy >= 16) {
		obs_encoder_set_scaled_size(g_video, cx, cy);
		obs_encoder_set_gpu_scale_type(g_video, (enum obs_scale_type)filter);
	}

	std::string audioId = ProfileString(config, "AdvOut", "RecAudioEncoder");
	if (audioId.empty())
		audioId = "ffmpeg_aac";
	int tracks = (int)config_get_int(config, "AdvOut", "RecTracks");
	if (tracks <= 0)
		tracks = 1;
	for (size_t mix = 0; mix < MAX_AUDIO_MIXES; mix++) {
		if (!(tracks & (1 << mix)))
			continue;
		obs_data_t *audioSettings = obs_data_create();
		const std::string bitrateKey = "Track" + std::to_string(mix + 1) + "Bitrate";
		const int bitrate = (int)config_get_int(config, "AdvOut", bitrateKey.c_str());
		obs_data_set_int(audioSettings, "bitrate", bitrate > 0 ? bitrate : 160);
		const std::string name = "replaykit_clip_buffer_audio_" + std::to_string(mix);
		obs_encoder_t *audio = obs_audio_encoder_create(audioId.c_str(), name.c_str(), audioSettings, mix, nullptr);
		obs_data_release(audioSettings);
		if (!audio)
			return false;
		obs_encoder_set_audio(audio, obs_get_audio());
		g_audio.push_back(audio);
	}
	return !g_audio.empty();
}

void StartDisk(bool keepPieces)
{
	if (g_out || g_pendingStop || g_mode != Mode::Disk || g_closing || g_shuttingDown || GraphicsStatus().Lost())
		return;
	g_failedGraphics.reset();
	g_diskStopRequested = false;
	config_t *config = obs_frontend_get_profile_config();
	if (!config || ProfileString(config, "Output", "Mode") != "Advanced") {
		blog(LOG_WARNING, "[replaykit] disk clip buffer needs the advanced output mode of obs, not started");
		return;
	}
	if (obs_frontend_replay_buffer_active())
		obs_frontend_replay_buffer_stop();
	g_clipSeconds = qBound(5, (int)config_get_int(config, "AdvOut", "RecRBTime"), 3600);
	g_sharedEncoders = TakeRecordingEncoders();
	if (!g_sharedEncoders && !BuildEncoders(config)) {
		blog(LOG_WARNING, "[replaykit] disk clip buffer could not build its encoders, not started");
		ReleaseEncoders();
		return;
	}

	const QString dirPath = PieceDir();
	QDir().mkpath(dirPath);
	if (!keepPieces) {
		ClearPieceDir();
		g_pieces.clear();
	}
	const std::string dir = QDir::toNativeSeparators(dirPath).toStdString();
	const char *format = "rkbuffer %CCYY-%MM-%DD %hh-%mm-%ss";
	char *first = os_generate_formatted_filename("mp4", true, format);
	const std::string base = dir + "\\" + (first ? first : "rkbuffer.mp4");
	bfree(first);
	std::string path = base;
	for (int suffix = 1; os_file_exists(path.c_str()); ++suffix)
		path = base.substr(0, base.size() - 4) + "-" + std::to_string(suffix) + ".mp4";

	obs_data_t *settings = obs_data_create();
	obs_data_set_string(settings, "path", path.c_str());
	obs_data_set_string(settings, "directory", dir.c_str());
	obs_data_set_string(settings, "format", format);
	obs_data_set_string(settings, "extension", "mp4");
	obs_data_set_bool(settings, "allow_spaces", true);
	obs_data_set_bool(settings, "allow_overwrite", false);
	obs_data_set_bool(settings, "split_file", true);
	// splits come from SplitWhenDue, not from the time limit of the writer
	obs_data_set_int(settings, "max_time_sec", 0);
	obs_data_set_int(settings, "max_size_mb", 0);
	// the mp4 writer of obs runs inside obs, so the buffer needs no muxer process of its own
	g_out = obs_output_create("mp4_output", "replaykit_clip_buffer", settings, nullptr);
	obs_data_release(settings);
	if (!g_out) {
		ReleaseEncoders();
		blog(LOG_WARNING, "[replaykit] disk clip buffer output could not be created");
		return;
	}
	obs_output_set_video_encoder(g_out, g_video);
	for (size_t i = 0; i < g_audio.size(); i++)
		obs_output_set_audio_encoder(g_out, g_audio[i], i);
	signal_handler_t *sh = obs_output_get_signal_handler(g_out);
	signal_handler_connect(sh, "file_changed", OnFileChanged, g_out);
	signal_handler_connect(sh, "stop", OnOutputStop, g_out);
	firstFrameAt.store(0);
	lastFrameAt.store(0);
	lastKeyframeAt.store(0);
	g_packetGraphics.store(kNoPacketRevision);
	obs_output_add_packet_callback(g_out, CapturePacket, nullptr);
	g_outputGraphics = GraphicsStatus();
	g_current = Piece{path, NowMs(), 0, 0, 0, g_pieceGroup};
	if (!obs_output_start(g_out)) {
		const char *error = obs_output_get_last_error(g_out);
		blog(LOG_WARNING, "[replaykit] disk clip buffer did not start: %s", error ? error : "no reason given");
		DisconnectOutput(g_out);
		obs_output_release(g_out);
		g_out = nullptr;
		ReleaseEncoders();
		ReportState();
		return;
	}
	if (!g_purgeTimer) {
		g_purgeTimer = new QTimer(g_callbacks);
		QObject::connect(g_purgeTimer, &QTimer::timeout, g_callbacks, []() {
			Purge();
			ReportStateIfChanged();
		});
	}
	if (!keepPieces)
		CaptureContextResetBuffer();
	g_purgeTimer->start(5000);
	g_splitAsked = false;
	if (!g_splitTimer) {
		g_splitTimer = new QTimer(g_callbacks);
		QObject::connect(g_splitTimer, &QTimer::timeout, g_callbacks, []() {
			SplitWhenDue();
			ReportStateIfChanged();
		});
	}
	g_splitTimer->start(1000);
	blog(LOG_INFO, "[replaykit] disk clip buffer started: %d s clips in %d s pieces, %zu audio track(s), %s encoders%s", g_clipSeconds, kPieceSeconds, g_audio.size(),
	     g_sharedEncoders ? "the recording" : "its own", keepPieces ? ", pieces kept" : "");
	ReportState();
	RefreshTrayIcon();
}

void StopDisk()
{
	g_diskStopRequested = true;
	if (g_pendingStop) {
		if (!g_stopTimer->isActive())
			g_stopTimer->start();
	} else if (DiskActive()) {
		obs_output_stop(g_out);
	}
}

// the clips pages put a card in for a clip that is being saved, and the clip takes its place once it is written
void TellPagesClipSaving(const char *state, const std::string &path = std::string())
{
	const QString name = path.empty() ? QString() : QFileInfo(QString::fromStdString(path)).fileName();
	const std::string args = QJsonDocument(QJsonArray{QString::fromUtf8(state), name}).toJson(QJsonDocument::Compact).toStdString();
	ShellClipSaving(args);
	ClipsWindowClipSaving(args);
}

// the helper keeps the save too, for a clips page that opens or comes back while it runs; the number lets it drop a notice that arrives after its save already ended
void TellHelperClipSaving(qint64 stamp, const char *state)
{
	const std::string json = QJsonDocument(QJsonObject{{"id", stamp}, {"state", QString::fromUtf8(state)}}).toJson(QJsonDocument::Compact).toStdString();
	RunAsync([json]() { HttpRequest("POST", "/clip-buffer/saving", json.c_str(), 3000); });
}

// the newest finished pieces that cover the clip, plus one more, so the helper can always cut the full length from them
void SendSave()
{
	std::vector<std::string> paths;
	qint64 covered = 0;
	for (auto it = g_pieces.rbegin(); it != g_pieces.rend(); ++it) {
		if (it->group != g_pieces.back().group)
			break;
		paths.insert(paths.begin(), it->path);
		// the piece just taken is the spare once the ones after it already cover the clip
		if (covered >= qint64(g_clipSeconds) * 1000)
			break;
		covered += it->endMs - it->startMs;
	}
	if (paths.empty()) {
		g_saving = false;
		TellPagesClipSaving("failed");
		TellHelperClipSaving(g_saveStamp, "failed");
		blog(LOG_WARNING, "[replaykit] disk clip buffer has nothing to save yet");
		return;
	}

	config_t *config = obs_frontend_get_profile_config();
	const std::string format = g_saveFormat.toStdString();
	const std::string container = ProfileString(config, "AdvOut", "RecFormat2");
	const char *ext = container.find("mkv") != std::string::npos ? "mkv" : container.find("mov") != std::string::npos ? "mov" : "mp4";
	char *name = os_generate_formatted_filename(ext, true, format.c_str());
	QJsonArray segments;
	QJsonArray capturePieces;
	for (const std::string &path : paths) {
		segments.append(QString::fromStdString(path));
		g_savePieceNames.append(QFileInfo(QString::fromStdString(path)).fileName());
	}
	for (const std::string &path : paths)
		for (const auto &piece : g_pieces)
			if (piece.path == path)
				capturePieces.append(QJsonObject{{"path", QString::fromStdString(path)}, {"s", piece.captureStartMs}, {"e", piece.captureEndMs}});
	CaptureContextBindSave(g_saveStamp, capturePieces);
	const QByteArray body = QJsonDocument(QJsonObject{{"id", g_saveStamp}, {"segments", segments}, {"seconds", g_clipSeconds}, {"name", QString::fromUtf8(name ? name : "")}, {"folder", g_saveFolder}})
					.toJson(QJsonDocument::Compact);
	bfree(name);
	blog(LOG_INFO, "[replaykit] disk clip buffer saving %d s from %zu piece(s)", g_clipSeconds, paths.size());
	const std::string json = body.toStdString();
	RunAsync([json]() {
		const std::string answer = HttpRequest("POST", "/clip-buffer/save", json.c_str(), 130000);
		QMetaObject::invokeMethod(
			g_callbacks,
			[answer]() {
				g_saving = false;
				g_savePieceNames.clear();
				if (DiskActive())
					Purge();
				if (!JsonBoolField(answer, "ok", false)) {
					const std::string message = ExtractJsonStringField(answer, "message");
					blog(LOG_WARNING, "[replaykit] disk clip buffer save failed: %s", message.empty() ? "no answer from the helper" : message.c_str());
					TellPagesClipSaving("failed");
					return;
				}
				const std::string path = ExtractJsonStringField(answer, "path");
				TellPagesClipSaving("done", path);
				blog(LOG_INFO, "[replaykit] disk clip buffer saved a clip");
				calldata_t cd = {};
				calldata_set_string(&cd, "path", path.c_str());
				signal_handler_signal(obs_get_signal_handler(), "replaykit_clip_saved", &cd);
				calldata_free(&cd);
			},
			Qt::QueuedConnection);
	});
}

// how much footage the disk buffer currently holds in its latest group, capped at the clip length, so the toast appears on the press without waiting for the split and mux
double PredictedDiskDuration()
{
	qint64 ms = 0;
	const std::uint64_t group = !g_current.path.empty() ? g_current.group : (g_pieces.empty() ? 0 : g_pieces.back().group);
	for (auto it = g_pieces.rbegin(); it != g_pieces.rend(); ++it) {
		if (it->group != group)
			break;
		ms += qMax<qint64>(0, it->endMs - it->startMs);
		if (ms >= qint64(g_clipSeconds) * 1000)
			return double(g_clipSeconds);
	}
	if (DiskCapturing() && !g_current.path.empty() && g_current.startMs > 0)
		ms += qMax<qint64>(0, NowMs() - g_current.startMs);
	return qMin(double(ms) / 1000.0, double(g_clipSeconds));
}

double PredictedMemoryDuration()
{
	const int cap = ClipBufferNameWindow();
	if (g_memoryStartedMs <= 0)
		return double(cap);
	const double elapsed = double(qMax<qint64>(0, NowMs() - g_memoryStartedMs)) / 1000.0;
	return cap > 0 ? qMin(elapsed, double(cap)) : elapsed;
}

void PredictMemorySave()
{
	if (g_mode != Mode::Memory || !obs_frontend_replay_buffer_active())
		return;
	g_memoryPredictedUntilMs = NowMs() + 15000;
	const double duration = PredictedMemoryDuration();
	ClipSoundPlay(ClipSound::ClipSaved, [duration]() { ClipToastShow(ClipToastKind::Clip, duration); });
}

void SaveDisk()
{
	const bool capturing = DiskCapturing();
	if (!capturing && g_pieces.empty())
		return;
	if (g_saving) {
		blog(LOG_INFO, "[replaykit] disk clip buffer is already saving a clip");
		return;
	}
	g_saving = true;
	CaptureContextRefresh();
	g_saveFormat = CurrentReplayFormat();
	g_saveFolder = GameFolder(g_gameName);
	g_awaitingSplit = capturing;
	const int gen = ++g_saveGen;
	g_saveStamp = QDateTime::currentMSecsSinceEpoch();
	// show the toast in sync with the save sound on the press, assuming the save will finish
	const double duration = PredictedDiskDuration();
	ClipSoundPlay(ClipSound::ClipSaved, [duration]() { ClipToastShow(ClipToastKind::Clip, duration); });
	TellPagesClipSaving("start");
	TellHelperClipSaving(g_saveStamp, "start");
	if (!capturing) {
		SendSave();
		return;
	}
	// the piece being written is closed first, so the clip runs right up to the press
	calldata_t cd = {};
	proc_handler_call(obs_output_get_proc_handler(g_out), "split_file", &cd);
	calldata_free(&cd);
	QTimer::singleShot(kSplitWaitMs, g_callbacks, [gen]() {
		if (!g_awaitingSplit || gen != g_saveGen)
			return;
		g_awaitingSplit = false;
		blog(LOG_WARNING, "[replaykit] disk clip buffer did not split in time, saving the pieces it has");
		SendSave();
	});
}

obs_hotkey_id FindReplaySaveHotkey()
{
	obs_hotkey_id found = OBS_INVALID_HOTKEY_ID;
	obs_enum_hotkeys(
		[](void *data, obs_hotkey_id id, obs_hotkey_t *key) {
			const auto type = obs_hotkey_get_registerer_type(key);
			const char *name = obs_hotkey_get_name(key);
			if (type == OBS_HOTKEY_REGISTERER_FRONTEND && strcmp(name, "OBSBasic.SaveReplayBuffer") == 0) {
				*static_cast<obs_hotkey_id *>(data) = id;
				return false;
			}
			if (type == OBS_HOTKEY_REGISTERER_OUTPUT && strcmp(name, "ReplayBuffer.Save") == 0)
				*static_cast<obs_hotkey_id *>(data) = id;
			return true;
		},
		&found);
	return found;
}

bool SameCombos(const std::vector<obs_key_combination_t> &a, const std::vector<obs_key_combination_t> &b)
{
	if (a.size() != b.size())
		return false;
	for (size_t i = 0; i < a.size(); i++)
		if (a[i].key != b[i].key || a[i].modifiers != b[i].modifiers)
			return false;
	return true;
}

// the mirrored key saves disk clips and marks memory requests; obs alone performs the memory save
void SyncSaveHotkey()
{
	if (g_saveHotkey == OBS_INVALID_HOTKEY_ID)
		return;
	std::vector<obs_key_combination_t> combos;
	const obs_hotkey_id source = FindReplaySaveHotkey();
	if (source != OBS_INVALID_HOTKEY_ID) {
		struct Collect {
			obs_hotkey_id id;
			std::vector<obs_key_combination_t> *combos;
		} collect{source, &combos};
		obs_enum_hotkey_bindings(
			[](void *data, size_t, obs_hotkey_binding_t *binding) {
				auto *c = static_cast<Collect *>(data);
				if (obs_hotkey_binding_get_hotkey_id(binding) == c->id)
					c->combos->push_back(obs_hotkey_binding_get_key_combination(binding));
				return true;
			},
			&collect);
	}
	if (SameCombos(combos, g_mirrored))
		return;
	g_mirrored = combos;
	obs_hotkey_load_bindings(g_saveHotkey, g_mirrored.data(), g_mirrored.size());
}

void OnSaveHotkey(void *, obs_hotkey_id, obs_hotkey_t *, bool pressed)
{
	if (!pressed || !g_callbacks)
		return;
	// the hotkey thread is not the one the sampler and the clip name live on, so the press is marked on the ui thread like every other clip request
	QMetaObject::invokeMethod(g_callbacks, []() {
		CaptureContextRequested();
		if (g_mode == Mode::Disk)
			SaveDisk();
		else
			PredictMemorySave();
	}, Qt::QueuedConnection);
}

// the hotkey lock is held while this is signalled, so the mirror is redone later on the ui thread; changes to the mirror itself are its own echo and are left alone
void OnHotkeyBindingsChanged(void *, calldata_t *cd)
{
	obs_hotkey_t *key = static_cast<obs_hotkey_t *>(calldata_ptr(cd, "hotkey"));
	if (!key || obs_hotkey_get_id(key) == g_saveHotkey || !g_callbacks)
		return;
	QMetaObject::invokeMethod(g_callbacks, []() { SyncSaveHotkey(); }, Qt::QueuedConnection);
}

// the auto start script asks this instead of starting the obs replay buffer itself, so a disk buffer never starts the memory one first
void SwitchMode(Mode next)
{
	const Mode previous = g_mode;
	const bool pendingStart = g_startAfterDisk == g_startRequest || g_restartShared || g_resumeAfterClose;
	const bool diskWanted = (!g_diskStopRequested && (DiskActive() || g_pendingStop.has_value())) || DiskWaitsForGraphics();
	const bool wasActive = pendingStart || (previous == Mode::Disk ? diskWanted : ClipBufferActive());
	++g_startRequest;
	g_failedGraphics.reset();
	g_restartShared = false;
	g_resumeAfterClose = false;
	g_mode = next;
	blog(LOG_INFO, "[replaykit] clip buffer moves from %s to %s", ModeName(previous), ModeName(next));
	SyncSaveHotkey();
	if (previous == Mode::Disk)
		StopDisk();
	else if (obs_frontend_replay_buffer_active())
		obs_frontend_replay_buffer_stop();
	if (wasActive) {
		g_startAfterDisk = g_startRequest;
		StartAfterDrain();
	}
}

} // namespace

void ClipBufferInit()
{
	g_mode = ModeFromSettingsFile();
	g_stopTimer = new QTimer(g_callbacks);
	g_stopTimer->setInterval(kStopCheckMs);
	QObject::connect(g_stopTimer, &QTimer::timeout, g_stopTimer, FinishDiskStopWhenInactive);
	signal_handler_add(obs_get_signal_handler(), "void replaykit_clip_saved(string path)");
	signal_handler_connect(obs_get_signal_handler(), "hotkey_bindings_changed", OnHotkeyBindingsChanged, nullptr);
	g_saveHotkey = obs_hotkey_register_frontend("ReplayKit.SaveClip", TrMessage("shell.hotkeySaveClipDiskBuffer").toUtf8().constData(), OnSaveHotkey, nullptr);
	blog(LOG_INFO, "[replaykit] clip buffer mode at startup: %s", ModeName(g_mode));
}

void ClipBufferShutdown()
{
	if (g_shuttingDown)
		return;
	g_shuttingDown = true;
	g_restartShared = false;
	if (g_stopTimer)
		g_stopTimer->stop();
	if (g_outputRelease.valid())
		g_outputRelease.get();
	g_pendingStop.reset();
	if (g_purgeTimer)
		g_purgeTimer->stop();
	if (g_splitTimer)
		g_splitTimer->stop();
	signal_handler_disconnect(obs_get_signal_handler(), "hotkey_bindings_changed", OnHotkeyBindingsChanged, nullptr);
	if (g_saveHotkey != OBS_INVALID_HOTKEY_ID)
		obs_hotkey_unregister(g_saveHotkey);
	g_saveHotkey = OBS_INVALID_HOTKEY_ID;
	if (g_out) {
		blog(LOG_INFO, "[replaykit] stopping disk clip buffer before scene teardown");
		DisconnectOutput(g_out);
		obs_output_force_stop(g_out);
		obs_output_release(g_out);
		g_out = nullptr;
	}
	ReleaseEncoders();
	blog(LOG_INFO, "[replaykit] clip buffer shutdown complete");
}

void ClipBufferGraphicsChanged()
{
	if (g_shuttingDown)
		return;
	if (GraphicsStatus().Lost()) {
		auto *tray = static_cast<QSystemTrayIcon *>(obs_frontend_get_system_tray());
		if (tray)
			tray->showMessage(TrMessage("common.replaykit"), TrMessage("capture.graphicsDeviceLost"), QSystemTrayIcon::Warning);
	}
	ReportState();
	RefreshTrayIcon();
	StartAfterDrain();
	ResumeAfterGraphics();
}

bool ClipBufferPrepareClose()
{
	++g_startRequest;
	g_failedGraphics.reset();
	if (!g_out && !g_pendingStop)
		return true;
	if (!g_closing) {
		g_closing = true;
		g_resumeAfterClose = !g_pendingStop && DiskActive();
		g_restartShared = false;
		blog(LOG_INFO, "[replaykit] draining disk clip buffer before closing");
		StopDisk();
	}
	return false;
}

void ClipBufferCancelClose()
{
	g_closing = false;
	if (g_resumeAfterClose && !g_out && !g_pendingStop) {
		g_resumeAfterClose = false;
		ClipBufferStart(true);
	}
}

bool ClipBufferActive()
{
	return g_mode == Mode::Disk ? DiskCapturing() : obs_frontend_replay_buffer_active();
}

bool ClipBufferCanSave()
{
	return ClipBufferActive() || DiskCanSaveRetained();
}

bool ClipBufferCanStop()
{
	return g_mode == Mode::Disk ? DiskActive() || g_pendingStop.has_value() || g_startAfterDisk == g_startRequest || DiskWaitsForGraphics()
				    : ClipBufferActive();
}

void ClipBufferStart(bool deferUntilReady)
{
	if (g_closing || g_shuttingDown)
		return;
	const auto request = ++g_startRequest;
	ShellStartOutputWhenFree([request, deferUntilReady]() {
		if (g_closing || g_shuttingDown || request != g_startRequest)
			return;
		if (GraphicsStatus().Lost() || g_pendingStop || (g_out && (g_mode == Mode::Memory || g_diskStopRequested))) {
			if (deferUntilReady)
				g_startAfterDisk = request;
			return;
		}
		if (g_mode == Mode::Disk)
			StartDisk(!g_pieces.empty());
		else
			obs_frontend_replay_buffer_start();
	});
}

void ClipBufferStop()
{
	++g_startRequest;
	g_failedGraphics.reset();
	g_restartShared = false;
	g_resumeAfterClose = false;
	if (g_mode == Mode::Disk)
		StopDisk();
	else if (obs_frontend_replay_buffer_active())
		obs_frontend_replay_buffer_stop();
}

void ClipBufferToggle()
{
	const bool active = ClipBufferCanStop();
	blog(LOG_INFO, "[replaykit] clip buffer toggle (%s): active=%d", ModeName(g_mode), active);
	if (active)
		ClipBufferStop();
	else
		ClipBufferStart();
}

void ClipBufferSave()
{
	CaptureContextRequested();
	if (g_mode == Mode::Disk) {
		SaveDisk();
	} else if (obs_frontend_replay_buffer_active()) {
		PredictMemorySave();
		obs_frontend_replay_buffer_save();
	}
}

bool ClipBufferConsumePredictedSave()
{
	const bool predicted = g_memoryPredictedUntilMs > NowMs();
	g_memoryPredictedUntilMs = 0;
	return predicted;
}

double ClipBufferPredictedMemoryDuration()
{
	return PredictedMemoryDuration();
}

void ClipBufferApplySettings(const std::string &settingsBody)
{
	if (g_closing || g_shuttingDown)
		return;
	const std::string mode = ExtractJsonStringField(settingsBody, "clipBufferMode");
	// a helper that did not answer says nothing about the mode
	if (mode != "disk" && mode != "memory")
		return;
	const Mode next = mode == "disk" ? Mode::Disk : Mode::Memory;
	if (next != g_mode)
		SwitchMode(next);
	SyncSaveHotkey();
}

void ClipBufferGameName(const QString &name)
{
	g_gameName = GameName(name);
	ApplyMemoryName();
}

void ClipBufferPrepareName()
{
	g_memoryNameUntil = 0;
	ApplyMemoryName();
	g_memoryNameUntil = NowMs() + 120000;
}

int ClipBufferNameWindow()
{
	if (g_mode == Mode::Disk)
		return g_clipSeconds;
	obs_output_t *output = obs_frontend_get_replay_buffer_output();
	if (!output)
		return 0;
	obs_data_t *settings = obs_output_get_settings(output);
	const int seconds = int(obs_data_get_int(settings, "max_time_sec"));
	obs_data_release(settings);
	obs_output_release(output);
	return qBound(1, seconds, 3600);
}

std::string ClipBufferPollQuery()
{
	return DiskStateQuery("clip");
}

namespace {

void MoveOntoRecordingEncoders()
{
	if (g_closing || g_shuttingDown || g_mode != Mode::Disk || !DiskActive() || g_pendingStop || g_diskStopRequested ||
	    g_sharedEncoders || g_restartShared)
		return;
	// a save reads the pieces as they are, so the move waits for it
	if (g_saving) {
		QTimer::singleShot(500, g_callbacks, []() { MoveOntoRecordingEncoders(); });
		return;
	}
	blog(LOG_INFO, "[replaykit] a recording started, moving the disk clip buffer onto its encoders");
	g_restartShared = true;
	StopDisk();
}

} // namespace

void ClipBufferOnFrontendEvent(enum obs_frontend_event event)
{
	if (g_shuttingDown)
		return;
	if (event == OBS_FRONTEND_EVENT_REPLAY_BUFFER_STARTED)
		g_memoryStartedMs = NowMs();
	if (event == OBS_FRONTEND_EVENT_REPLAY_BUFFER_STOPPED) {
		g_memoryStartedMs = 0;
		g_memoryPredictedUntilMs = 0;
	}
	if (event == OBS_FRONTEND_EVENT_REPLAY_BUFFER_STARTED || event == OBS_FRONTEND_EVENT_REPLAY_BUFFER_STOPPED || event == OBS_FRONTEND_EVENT_REPLAY_BUFFER_SAVED || event == OBS_FRONTEND_EVENT_PROFILE_CHANGED) {
		g_memoryNameUntil = 0;
		ApplyMemoryName();
	}
	if (g_mode != Mode::Disk)
		return;
	// something started the memory buffer behind the setting (the obs controls, an auto start of obs itself): it is stopped and the disk one runs instead
	if (event == OBS_FRONTEND_EVENT_REPLAY_BUFFER_STARTED) {
		blog(LOG_INFO, "[replaykit] the memory replay buffer started while the clip buffer is on disk, switching it over");
		obs_frontend_replay_buffer_stop();
		ClipBufferStart();
	}
	// a recording that starts while the buffer runs on encoders of its own would make the video encode twice, so the buffer moves onto the encoders of the recording; the pieces it has stay, and only the moment of the move is missing from the buffer
	if (event == OBS_FRONTEND_EVENT_RECORDING_STARTED)
		MoveOntoRecordingEncoders();
	// another profile has its own encoders and clip length
	if (event == OBS_FRONTEND_EVENT_PROFILE_CHANGED && DiskActive()) {
		g_restartShared = false;
		g_startAfterDisk = ++g_startRequest;
		StopDisk();
	}
}

QJsonObject ClipBufferProbe()
{
	return {{"mode", ModeName(g_mode)},
		{"active", ClipBufferActive()},
		{"outputPending", g_out != nullptr || g_pendingStop.has_value()},
		{"outputDraining", g_pendingStop.has_value()},
		{"graphicsDeviceLost", GraphicsStatus().Lost()},
		{"closing", g_closing},
		{"shuttingDown", g_shuttingDown},
		{"diskPieces", (int)g_pieces.size()},
		{"saving", g_saving},
		{"game", g_gameName},
		{"folder", GameFolder(g_gameName)},
		{"sharedEncoders", g_sharedEncoders},
		{"clipSeconds", g_clipSeconds},
		{"hotkeyKeys", (int)g_mirrored.size()}};
}

} // namespace rk
