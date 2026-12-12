// what each line the helper sends over the pipe does
#include "prelude.hpp"
#include "app/ipc_commands.hpp"
#include <QJsonDocument>
#include <QJsonObject>
#include <util/config-file.h>

#include "app/clip_buffer.hpp"
#include "app/capture_context.hpp"
#include "app/obs_actions.hpp"
#include "app/obs_menu.hpp"
#include "app/sdk_commands.hpp"
#include "app/settings_poll.hpp"
#include "core/app_icon.hpp"
#include "core/ipc_pipe.hpp"
#include "core/main_window.hpp"
#include "core/program_preview.hpp"
#include "core/open_clips_hotkey.hpp"
#include "core/shared_values.hpp"
#include "core/state.hpp"
#include "core/window_state.hpp"
#include "notify/notify_button.hpp"
#include "notify/notify_panel.hpp"
#include "app/obs_requests.hpp"
#include "share/share_audio.hpp"
#include "share/share_monitoring.hpp"
#include "shell/shell_account.hpp"
#include "shell/shell_grip.hpp"
#include "shell/shell_history.hpp"
#include "shell/shell_notify_reader.hpp"
#include "shell/shell_done_popup.hpp"
#include "shell/shell_page.hpp"
#include "shell/shell_quick_menu.hpp"
#include "shell/shell_state.hpp"
#include "shell/shell_storage_modal.hpp"
#include "shell/shell_types.hpp"
#include "shell/shell_views.hpp"
#include "ui/anchored_panel.hpp"
#include "windows/clips_window.hpp"
#include "windows/obs_settings.hpp"
#include "windows/settings_window.hpp"
#include "windows/setup_window.hpp"
#include "share/share_card.hpp"

namespace rk {

namespace {

bool SaveLanguage(const std::string &code)
{
	auto *config = obs_frontend_get_user_config();
	if (!config)
		return false;
	const char *previous = config_get_string(config, "General", "Language");
	const std::string old = previous ? previous : "";
	const bool hadValue = config_has_user_value(config, "General", "Language");
	if (code == "-")
		config_remove_value(config, "General", "Language");
	else
		config_set_string(config, "General", "Language", code.c_str());
	if (config_save_safe(config, "tmp", nullptr) == CONFIG_SUCCESS)
		return true;
	if (hadValue)
		config_set_string(config, "General", "Language", old.c_str());
	else
		config_remove_value(config, "General", "Language");
	return false;
}

bool SaveMonitoringDevice(const std::string &payload)
{
	const auto request = QJsonDocument::fromJson(QByteArray::fromStdString(payload)).object();
	const auto id = request.value("id").toString();
	const auto name = request.value("name").toString();
	if (id.isEmpty() || id.size() > 512 || name.isEmpty() || name.size() > 256 ||
	    id.contains(QChar('\0')) || name.contains(QChar('\0')))
		return false;
	auto *config = obs_frontend_get_profile_config();
	if (!config)
		return false;
	const char *liveId = nullptr, *liveName = nullptr;
	obs_get_audio_monitoring_device(&liveName, &liveId);
	const std::string oldId = liveId ? liveId : "", oldName = liveName ? liveName : "";
	const bool changed = id.compare(QString::fromStdString(oldId), Qt::CaseInsensitive) != 0;
	const auto idUtf8 = id.toUtf8();
	const auto nameUtf8 = name.toUtf8();
	if (changed && !obs_set_audio_monitoring_device(nameUtf8.constData(), idUtf8.constData()))
		return false;
	obs_get_audio_monitoring_device(&liveName, &liveId);
	if (!liveId || id.compare(QString::fromUtf8(liveId), Qt::CaseInsensitive) != 0) {
		if (changed && !oldId.empty())
			obs_set_audio_monitoring_device(oldName.c_str(), oldId.c_str());
		return false;
	}
	const auto read = [config](const char *key) {
		const char *value = config_get_string(config, "Audio", key);
		return std::string(value ? value : "");
	};
	const auto oldProfileId = read("MonitoringDeviceId"), oldProfileName = read("MonitoringDeviceName");
	if (oldProfileId == idUtf8.constData() && oldProfileName == nameUtf8.constData())
		return true;
	const bool hadId = config_has_user_value(config, "Audio", "MonitoringDeviceId");
	const bool hadName = config_has_user_value(config, "Audio", "MonitoringDeviceName");
	config_set_string(config, "Audio", "MonitoringDeviceId", idUtf8.constData());
	config_set_string(config, "Audio", "MonitoringDeviceName", nameUtf8.constData());
	if (config_save_safe(config, "tmp", nullptr) == CONFIG_SUCCESS)
		return true;
	const auto restore = [config](const char *key, const std::string &value, bool existed) {
		if (existed) config_set_string(config, "Audio", key, value.c_str());
		else config_remove_value(config, "Audio", key);
	};
	restore("MonitoringDeviceId", oldProfileId, hadId);
	restore("MonitoringDeviceName", oldProfileName, hadName);
	if (changed && !oldId.empty())
		obs_set_audio_monitoring_device(oldName.c_str(), oldId.c_str());
	return false;
}

} // namespace

void PipeDispatchLine(const std::string &line)
{
	if (line == "OPENCLIPS") {
		QMetaObject::invokeMethod(g_callbacks, []() { ShowClips(); }, Qt::QueuedConnection);
	} else if (line == "OPENSETTINGS" || line.rfind("OPENSETTINGS ", 0) == 0) {
		// an optional tab to land on. the name goes into a script for the shell page, so only a short lowercase word passes and anything else opens the settings where they were left
		const std::string page = line.size() > 13 ? line.substr(13) : std::string();
		const bool valid = !page.empty() && page.size() <= 20 && std::all_of(page.begin(), page.end(), [](unsigned char c) { return c >= 'a' && c <= 'z'; });
		const QString tab = valid ? QString::fromStdString(page) : QString();
		QMetaObject::invokeMethod(g_callbacks, [tab]() {
			// a menu that asked for this is done with its job, and would sit on top of the page it opened
			AnchoredPanel::HideAll();
			if (g_shellOn && !tab.isEmpty())
				ShellOpenSettingsPage(tab);
			else
				ShowSettings();
		}, Qt::QueuedConnection);
	} else if (line == "OPENSTORAGE") {
		QMetaObject::invokeMethod(g_callbacks, []() { StorageModalOpen(); }, Qt::QueuedConnection);
	} else if (line == "CLOSESTORAGE") {
		QMetaObject::invokeMethod(g_callbacks, []() { StorageModalClose(); }, Qt::QueuedConnection);
	} else if (line == "GROUPINPUTOVERLAY") {
		QMetaObject::invokeMethod(g_callbacks, []() { GroupInputOverlay(); }, Qt::QueuedConnection);
	} else if (line == "OPENOBSSETTINGS") {
		QMetaObject::invokeMethod(g_callbacks, []() { OpenObsSettings(); }, Qt::QueuedConnection);
	} else if (line.rfind("OBSMENU ", 0) == 0) {
		// the position of one of the obs menu bar menus, one or two digits
		const std::string digits = line.substr(8);
		if (!digits.empty() && digits.size() <= 2 && std::all_of(digits.begin(), digits.end(), [](unsigned char c) { return c >= '0' && c <= '9'; })) {
			const int index = std::stoi(digits);
			QMetaObject::invokeMethod(g_callbacks, [index]() { ShowObsMenu(index); }, Qt::QueuedConnection);
		}
	} else if (line.rfind("SDK ", 0) == 0) {
		// a command of the local command channel; it is queued to the interface thread and its answer goes back to the helper over http
		SdkDispatch(line.substr(4));
	} else if (line == "CLIPBUFFER on" || line == "CLIPBUFFER off" || line == "CLIPBUFFER toggle") {
		// the disk clip buffer, turned on, off or over for the helper, which answers the replay buffer requests while it is the buffer in use
		const std::string state = line.substr(11);
		QMetaObject::invokeMethod(g_callbacks, [state]() {
			if (state == "toggle")
				ClipBufferToggle();
			else if (state == "on" && !ClipBufferActive())
				ClipBufferStart();
			else if (state == "off")
				ClipBufferStop();
		}, Qt::QueuedConnection);
	} else if (line.rfind("QUICKACTION ", 0) == 0) {
		// a pick from the quick action menu: the view it was made in and the action, both checked again where they are carried out
		const std::string rest = line.substr(12);
		const size_t space = rest.find(' ');
		if (space != std::string::npos) {
			const QString view = QString::fromStdString(rest.substr(0, space));
			const QString id = QString::fromStdString(rest.substr(space + 1));
			QMetaObject::invokeMethod(g_callbacks, [view, id]() { ShellQuickMenu::Run(view, id); }, Qt::QueuedConnection);
		}
	} else if (line == "ACCOUNT") {
		QMetaObject::invokeMethod(g_callbacks, []() { ShellAccountPoll(); }, Qt::QueuedConnection);
	} else if (line == "CLIPSAVE") {
		QMetaObject::invokeMethod(g_callbacks, []() { ClipBufferSave(); }, Qt::QueuedConnection);
	} else if (line.rfind("CAPTURENAME ", 0) == 0 && line.size() <= size_t(kIpcMaxLineBytes)) {
		const QJsonObject data = QJsonDocument::fromJson(QByteArray::fromStdString(line.substr(12))).object();
		QMetaObject::invokeMethod(g_callbacks, [data]() { CaptureContextName(data); }, Qt::QueuedConnection);
	} else if (line == "OPENSETUP") {
		QMetaObject::invokeMethod(g_callbacks, []() { ShowSetup(false); }, Qt::QueuedConnection);
	} else if (line == "OPENSETUPQUIET") {
		QMetaObject::invokeMethod(g_callbacks, []() { ShowSetup(true); }, Qt::QueuedConnection);
	} else if (line.rfind("SETICON ", 0) == 0) {
		QString iconPath = QString::fromUtf8(line.substr(8).c_str());
		QMetaObject::invokeMethod(g_callbacks, [iconPath]() { ApplyAppIcon(iconPath); }, Qt::QueuedConnection);
	} else if (line.rfind("SETICONDOT ", 0) == 0) {
		bool on = line.substr(11) != "0";
		QMetaObject::invokeMethod(
			g_callbacks, [on]() { g_recordingDotEnabled = on; RefreshTrayIcon(); }, Qt::QueuedConnection);
	} else if (line.rfind("RKICON ", 0) == 0) {
		QString p = QString::fromUtf8(line.substr(7).c_str());
		QMetaObject::invokeMethod(
			g_callbacks, [p]() { g_rkIconPath = p; RefreshAppIcon(); }, Qt::QueuedConnection);
	} else if (line.rfind("CLIPSFULLSCREEN ", 0) == 0) {
		bool active = line.substr(16) == "1";
		QMetaObject::invokeMethod(g_callbacks, [active]() {
			if (g_shellOn) {
				ShellSetClipsFullscreen(active);
				return;
			}
			g_clipsFullscreenActive = active;
			if (!active) ScheduleClipsGeometrySave();
		}, Qt::QueuedConnection);
	} else if (line.rfind("CLOSEVIEW ", 0) == 0) {
		// the helper relays a page asking to close itself (settings OK / Cancel, the wizard finishing); only meaningful for the pages the clean shell embeds
		const std::string which = line.substr(10);
		QMetaObject::invokeMethod(g_callbacks, [which]() {
			if (!g_shellOn)
				return;
			if (which == "settings")
				ShellCloseView(ShellView::Settings);
			else if (which == "setup") {
				SetupPendingChanged(false);
				ShellCloseView(ShellView::Setup);
			} else if (which == "clips")
				ShellCloseView(ShellView::Clips);
		}, Qt::QueuedConnection);
	} else if (line.rfind("VIEWSHOWN ", 0) == 0) {
		// the shell browser reporting which page it now shows, so it is lifted above the preview only once that page is really on screen
		const std::string which = line.substr(10);
		QMetaObject::invokeMethod(g_callbacks, [which]() {
			if (g_shellOn)
				ShellHostShown(which);
		}, Qt::QueuedConnection);
	} else if (line.rfind("NOTIFYREADER ", 0) == 0) {
		const std::string id = line.substr(13);
		const bool safe = !id.empty() && id.size() <= 80 && std::all_of(id.begin(), id.end(), [](char c) { return std::isalnum((unsigned char)c) || c == '-' || c == '_' || c == '.'; });
		if (safe) {
			QMetaObject::invokeMethod(g_callbacks, [id]() {
				// the card sits over the obs window, which only the clean layout keeps the bell on; the classic layout has bells on the clips and settings windows too, so there the panel opens the row itself
				if (!g_shellOn) {
					for (const QPointer<NotifyButton> &bell : g_notifyButtons) {
						if (bell && bell->Panel() && bell->Panel()->IsOpen())
							bell->Panel()->RunScript(QString::fromStdString("window.__replaykitReaderUnavailable && window.__replaykitReaderUnavailable('" + id + "');"));
					}
					return;
				}
				NotifyReaderOpen(id);
			}, Qt::QueuedConnection);
		}
	} else if (line == "NOTIFYREADERCLOSE") {
		QMetaObject::invokeMethod(g_callbacks, []() { NotifyReaderClose(); }, Qt::QueuedConnection);
	} else if (line.rfind("DONEPOPUP ", 0) == 0) {
		// the helper made the id itself; it is checked again before it goes into a script of the card
		const std::string id = line.substr(10);
		const bool safe = !id.empty() && id.size() <= 64 && std::all_of(id.begin(), id.end(), [](char c) { return std::isalnum((unsigned char)c); });
		if (safe) {
			QMetaObject::invokeMethod(g_callbacks, [id]() { DonePopupRequest(id); }, Qt::QueuedConnection);
		}
	} else if (line == "DONEPOPUPCLOSE") {
		QMetaObject::invokeMethod(g_callbacks, []() { DonePopupClose(); }, Qt::QueuedConnection);
	} else if (line.rfind("SETTINGSDIRTY ", 0) == 0) {
		const bool dirty = line.substr(14) == "1";
		QMetaObject::invokeMethod(g_callbacks, [dirty]() { g_settingsDirty = dirty; }, Qt::QueuedConnection);
	} else if (line.rfind("SETTINGSLEAVE ", 0) == 0) {
		// the answer of the unsaved-changes prompt of the settings page, with the view that was held back
		const std::string target = line.substr(14);
		QMetaObject::invokeMethod(g_callbacks, [target]() {
			if (g_shellOn)
				ShellLeaveSettings(target);
		}, Qt::QueuedConnection);
	} else if (line.rfind("SHELLNAV ", 0) == 0) {
		// a page of the shell saw alt + an arrow, or a side button of the mouse: the history is kept here, so the page only says which way
		const std::string which = line.substr(9);
		const int direction = which == "back" ? -1 : which == "forward" ? 1 : 0;
		if (direction != 0) {
			QMetaObject::invokeMethod(g_callbacks, [direction]() {
				if (g_shellOn)
					ShellHistoryRequest(direction);
			}, Qt::QueuedConnection);
		}
	} else if (line.rfind("SHELLPONG ", 0) == 0) {
		// the shell page answering a ping of the plugin, with the number it was sent with
		const std::string digits = line.substr(10);
		if (!digits.empty() && digits.size() <= 9 && std::all_of(digits.begin(), digits.end(), [](unsigned char c) { return c >= '0' && c <= '9'; })) {
			const int n = std::stoi(digits);
			QMetaObject::invokeMethod(g_callbacks, [n]() { ShellHostPong(n); }, Qt::QueuedConnection);
		}
	} else if (line == "POLLSETTINGS") {
		// the settings changed, an update badge changed or the helper just connected: the plugin has no timer of its own for them
		QMetaObject::invokeMethod(g_callbacks, []() { PollHelperSettings(); }, Qt::QueuedConnection);
	} else if (line == "NOTIFY") {
		QMetaObject::invokeMethod(g_callbacks, []() { PollNotificationCount(); }, Qt::QueuedConnection);
	} else if (line == "RELEASEOUTPUTS") {
		// the helper is about to start the replay buffer or a recording and waits for the ack
		QMetaObject::invokeMethod(g_callbacks, []() {
			ShellStartOutputWhenFree([]() {
				g_pipeSendOutputsReleasedAck.store(true);
				PipeWake();
			});
		}, Qt::QueuedConnection);
	} else if (line.rfind("SHARECARD ", 0) == 0) {
		// drawn on the ui thread, where qt draws text and svg
		const std::string request = line.substr(10);
		QMetaObject::invokeMethod(g_callbacks, [request]() {
			g_pipeShareCardAck.store(RenderShareCard(request) ? 1 : 0);
			PipeWake();
		}, Qt::QueuedConnection);
	} else if (line == "PROGRAMPREVIEW on") {
		ProgramPreviewKeepAlive();
	} else if (line == "PROGRAMPREVIEW off") {
		ProgramPreviewStop();
	} else if (line.rfind("LANGUAGE ", 0) == 0 || line.rfind("MONITORDEVICE ", 0) == 0) {
		const auto start = line.find(' ') + 1;
		const auto end = line.find(' ', start);
		if (end != start + 32)
			return;
		const auto id = line.substr(start, 32);
		if (id.find_first_not_of("0123456789abcdef") != std::string::npos)
			return;
		const auto value = line.substr(end + 1);
		const bool language = line[0] == 'L';
		if (language && value != "-" && std::none_of(std::begin(kSupportedLocales), std::end(kSupportedLocales), [&value](const char *supported) { return value == supported; }))
			return;
		QMetaObject::invokeMethod(g_callbacks, [id, value, language]() {
			QueueConfigReply(id, language ? SaveLanguage(value) : SaveMonitoringDevice(value));
		}, Qt::QueuedConnection);
	} else if (line.rfind("HOTKEYCAPTURE ", 0) == 0 || line.rfind("OPENCLIPSKEYS ", 0) == 0) {
		const auto start = line.find(' ') + 1;
		const auto end = line.find(' ', start);
		if (end != start + 32)
			return;
		const auto id = line.substr(start, 32);
		if (id.find_first_not_of("0123456789abcdef") != std::string::npos)
			return;
		const auto value = line.substr(end + 1);
		const bool capture = line[0] == 'H';
		if (capture && value != "0" && value != "1")
			return;
		QMetaObject::invokeMethod(g_callbacks, [id, value, capture]() {
			QueueConfigReply(id, capture ? SetHotkeyCapture(value == "1") : RegisterOpenClipsHotkey(value));
		}, Qt::QueuedConnection);
	} else if (line == "SETTINGSAPPLIED") {
		QMetaObject::invokeMethod(g_callbacks, []() {
			if (g_shellOn)
				ShellDropParkedObsSettings();
		}, Qt::QueuedConnection);
	} else if (line.rfind("CONFIRM ", 0) == 0) {
		std::string kind = line.substr(8);
		QMetaObject::invokeMethod(
			g_callbacks, [kind]() { HandleConfirmRequest(kind); }, Qt::QueuedConnection);
	} else if (line == "SHELLRESIZE right" || line == "SHELLRESIZE bottom" || line == "SHELLRESIZE corner") {
		const Qt::Edges edges = line == "SHELLRESIZE right" ? Qt::Edges(Qt::RightEdge) : line == "SHELLRESIZE bottom" ? Qt::Edges(Qt::BottomEdge) : (Qt::RightEdge | Qt::BottomEdge);
		QMetaObject::invokeMethod(g_callbacks, [edges]() { ShellStartEdgeResize(edges); }, Qt::QueuedConnection);
	} else if (line == "SHAREAUDIOHOLD 0" || line == "SHAREAUDIOHOLD 1") {
		ShareAudioSetHeld(line.back() == '1');
		QMetaObject::invokeMethod(g_callbacks, []() { ShareMonitoringEnsure(); }, Qt::QueuedConnection);
	} else if (line == "ALLOWCLOSE") {
		// a real restart/exit is coming -- let the next WM_CLOSE through the close-to-tray filter for 60s, and ack so the helper knows the filter saw it before it posts the close.
		g_allowCloseUntilMs.store(GetTickCount64() + 60000);
		g_pipeSendAllowCloseAck.store(true);
		PipeWake();
	} else if (line.rfind("OBSREQ ", 0) == 0 && line.size() <= size_t(kIpcMaxLineBytes)) {
		ObsRequestDispatch(line.substr(7));
	}
}

} // namespace rk
