// obs actions the tray menu, the dock pages and the shell trigger
#include "prelude.hpp"
#include "app/obs_actions.hpp"

#include "app/clip_buffer.hpp"
#include "core/async.hpp"
#include "core/graphics_device.hpp"
#include "core/helper_client.hpp"
#include "core/json_lite.hpp"
#include "core/locale.hpp"
#include "core/state.hpp"
#include "shell/shell_views.hpp"
#include "tray/tray_menu.hpp"
#include "ui/confirm_dialog.hpp"

namespace rk {

namespace {

constexpr int kGraphicsRestartDelayMs = 5000;

// generic obs-lifecycle confirm (Exit / Restart). plain QMessageBox on purpose -- it should read like obss own dialogs, not the in-obs themed sheet. non-modal + single-instance: pressing the tray item again drops the box that is showing and pops a fresh one instead of stacking or being ignored.
QPointer<QMessageBox> g_lifecycleBox;
QList<QPointer<QMessageBox>> g_openBoxes;

void TrackBox(QMessageBox *box)
{
	g_openBoxes.erase(std::remove_if(g_openBoxes.begin(), g_openBoxes.end(), [](const QPointer<QMessageBox> &p) { return p.isNull(); }), g_openBoxes.end());
	g_openBoxes.append(QPointer<QMessageBox>(box));
}

void ReportActionFailure(const QString &title, const std::string &response);

void ShowLifecycleConfirm(const QString &title, const QString &body, const char *route)
{
	if (g_lifecycleBox)
		g_lifecycleBox->reject(); // its finished() -> deleteLater below; QPointer nulls itself

	auto *box = new QMessageBox(QMessageBox::Question, title, body, QMessageBox::Yes | QMessageBox::No, nullptr);
	box->setDefaultButton(QMessageBox::No);
	std::string r(route);
	QObject::connect(box, &QMessageBox::finished, box, [r, title](int result) {
		if (result == QMessageBox::Yes)
			RunAsync([r, title]() { ReportActionFailure(title, HttpRequest("POST", r.c_str(), nullptr, 5000)); });
	});
	QObject::connect(box, &QMessageBox::finished, box, &QObject::deleteLater);
	g_lifecycleBox = box;
	TrackBox(box);
	box->show();
	box->raise();
	box->activateWindow();
}

// the helper answers an action it could not start with {"ok":false,"message":...}. whoever confirmed the action sees why nothing happened, since the confirm that started it is already gone
void ReportActionFailure(const QString &title, const std::string &response)
{
	if (JsonBoolField(response, "ok", false))
		return;
	std::string message = ExtractJsonStringField(response, "message");
	QString text = message.empty() ? TrMessage("capture.replaykitDidNotAnswerRestartObs") : QString::fromStdString(message);
	QMetaObject::invokeMethod(
		g_callbacks,
		[title, text]() {
			auto *box = new QMessageBox(QMessageBox::Warning, title, text, QMessageBox::Ok, nullptr);
			QObject::connect(box, &QMessageBox::finished, box, &QObject::deleteLater);
			TrackBox(box);
			box->show();
			box->raise();
			box->activateWindow();
		},
		Qt::QueuedConnection);
}

} // namespace

// one confirm request from the dock (via the ipc CONFIRM verb) or the tray. runs the matching action on ok. ShowReplayKitConfirm owns the no-stacking guard, so a repeat while one is open just returns false here.
void HandleConfirmRequest(const std::string &kind)
{
	if (kind == "restart-obs") {
		// the home page offers this when it cannot reach obs; RestartObs asks first and does the close and reopen through the helper
		RestartObs();
		return;
	}
	bool ok = false;
	std::string route;
	if (kind == "sharepreview-setup") {
		ok = ShowReplayKitConfirm(
			TrMessage("capture.setUpDiscordScreenshare"),
			TrMessage("capture.thisInstallsAnAudioCableDriver"),
			TrMessage("capture.setUp"), false);
		route = "/install-discord-screenshare";
	} else if (kind == "streamable-relogin") {
		ok = ShowReplayKitConfirm(
			TrMessage("capture.forceReLoginToStreamable"),
			TrMessage("capture.thisClosesObsWipesTheStreamable"),
			TrMessage("capture.continue"), true);
		route = "/restart-obs-clean";
	}
	if (!ok || route.empty())
		return;
	// the setup can first have to fetch its own setup file when that is gone, so the answer is waited for longer than the quick restart routes
	const bool setup = kind == "sharepreview-setup";
	RunAsync([route, setup]() {
		std::string response = HttpRequest("POST", route.c_str(), nullptr, setup ? 180000 : 8000);
		ReportActionFailure(setup ? TrMessage("capture.discordScreenshareSetup") : TrMessage("capture.forceReLoginToStreamable"), response);
	});
}

// share preview is off because its audio cable was never set up. offer to do it now -- same flow as the dock Install path; on ok the helper runs the setup, which installs the cable and turns Share Preview on.
void PromptInstallSharePreview()
{
	if (g_menuShownTimer.isValid() && g_menuShownTimer.elapsed() < kMenuClickDebounceMs)
		return;
	HandleConfirmRequest("sharepreview-setup");
}

// posts to the same /share-preview route the dock uses so the share window and audio monitoring logic stays in one place -- fire and forget, since aboutToShow re-reads the real state next open so a failed toggle just looks unchanged
void ToggleSharePreview(bool checked)
{
	if (g_menuShownTimer.isValid() && g_menuShownTimer.elapsed() < kMenuClickDebounceMs)
		return;
	RunAsync([checked]() {
		std::string json = checked ? "{\"enabled\":true}" : "{\"enabled\":false}";
		std::string body = HttpRequest("POST", "/share-preview", json.c_str(), 8000);
		bool enabled = JsonBoolField(body, "enabled", !checked);
		QMetaObject::invokeMethod(
			g_callbacks,
			[enabled]() {
				if (g_sharePreviewAction)
					g_sharePreviewAction->setChecked(enabled);
			},
			Qt::QueuedConnection);
	});
}

void RestartObs()
{
	if (g_menuShownTimer.isValid() && g_menuShownTimer.elapsed() < kMenuClickDebounceMs)
		return;
	ShowLifecycleConfirm(
		TrMessage("common.restartObs"),
		TrMessage("capture.thisWillCloseAndReopenObs"),
		"/restart-obs");
}

// obs 33 rebuilds a lost d3d11 device only when a swap chain fails to present, and the clean layout keeps the native preview off, so the device never comes back and clipping stays off until obs starts again
void RestartObsIfGraphicsStayLost()
{
	const GraphicsState lost = GraphicsStatus();
	if (!lost.Lost())
		return;
	QTimer::singleShot(kGraphicsRestartDelayMs, g_callbacks, [lost]() {
		if (GraphicsStatus().revision != lost.revision)
			return;
		blog(LOG_WARNING, "[replaykit] the graphics device did not come back, restarting obs");
		RunAsync([]() {
			const std::string response = HttpRequest("POST", "/restart-obs", nullptr, 5000);
			if (!JsonBoolField(response, "ok", false))
				blog(LOG_WARNING, "[replaykit] the helper did not start the restart after the graphics loss: %s", response.c_str());
		});
	});
}

// opens obss fixed crash-report folder directly in explorer rather than guessing "the latest one", mkpath first since a machine that never crashed wont have the folder yet
void OpenCrashLogsFolder()
{
	if (g_menuShownTimer.isValid() && g_menuShownTimer.elapsed() < kMenuClickDebounceMs)
		return;
	QString path = qEnvironmentVariable("APPDATA") + "/obs-studio/crashes";
	QDir().mkpath(path);
	QDesktopServices::openUrl(QUrl::fromLocalFile(path));
}

// confirm the tray exit because the upward-opening menu can place it under the cursor
void ConfirmedExit()
{
	if (g_menuShownTimer.isValid() && g_menuShownTimer.elapsed() < kMenuClickDebounceMs)
		return;
	ShowLifecycleConfirm(
		TrMessage("capture.exitObs"),
		TrMessage("capture.thisWillCloseObsAnyActive"),
		"/exit-obs");
}

// obss own isEnabled() on sysTrayRecord/sysTrayReplayBuffer cannot be trusted (confirmed via logging: both reported enabled=0 at click time despite obs_frontend_..._active() proving the underlying feature was genuinely toggleable -- obs only calls setEnabled on sysTrayReplayBuffer from inside ResetOutputs, gated on whether the output handler happened to already have a replay buffer object at that exact moment, never re-enabled later, and sysTrayRecord has no setEnabled call anywhere in obs at all), so these drive the toggle directly through the same stable public entry points obs itself and every obs-websocket-style integration use, instead of routing through the actions own (occasionally-lying) enabled/triggered state.
void ToggleRecording()
{
	bool active = obs_frontend_recording_active();
	blog(LOG_INFO, "[replaykit] ToggleRecording: active=%d -> calling %s", active, active ? "stop" : "start");
	if (active)
		obs_frontend_recording_stop();
	else
		ShellStartOutputWhenFree([]() {
			if (!GraphicsStatus().Lost())
				obs_frontend_recording_start();
		});
}

void ToggleReplayBuffer()
{
	ClipBufferToggle();
}

// the members keep their place, and the group starts at their top left corner with scale 1, so the transform the helper sets on Group next means the same as in the scene file it writes
void GroupInputOverlay()
{
	obs_source_t *current = obs_frontend_get_current_scene();
	obs_scene_t *scene = obs_scene_from_source(current);
	if (scene && !obs_scene_get_group(scene, kInputOverlayGroupName)) {
		obs_sceneitem_t *items[] = {obs_scene_find_source(scene, kWasdSourceName), obs_scene_find_source(scene, kMouseSourceName)};
		if (items[0] && items[1])
			obs_scene_insert_group(scene, kInputOverlayGroupName, items, 2);
		else
			blog(LOG_WARNING, "[replaykit] input overlay group: %s or %s is not in the current scene", kWasdSourceName, kMouseSourceName);
	}
	obs_source_release(current);
}

void UnloadObsActions()
{
	if (g_lifecycleBox) {
		g_lifecycleBox->close();
		delete g_lifecycleBox.data();
	}
	for (const QPointer<QMessageBox> &box : g_openBoxes) {
		if (box) {
			box->close();
			delete box.data();
		}
	}
	g_openBoxes.clear();
}

} // namespace rk
