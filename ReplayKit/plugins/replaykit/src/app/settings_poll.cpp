// reads the settings from the helper whenever it pushes a change, and applies them
#include "prelude.hpp"
#include "app/settings_poll.hpp"

#include <QApplication>
#include <optional>

#include "app/always_on_top.hpp"
#include "app/capture_context.hpp"
#include "capture/capture_switch.hpp"
#include "app/clip_buffer.hpp"
#include "app/sdk_commands.hpp"
#include "chrome/title_keybind_badge.hpp"
#include "core/async.hpp"
#include "core/dev_log.hpp"
#include "core/draw_util.hpp"
#include "core/helper_client.hpp"
#include "core/json_lite.hpp"
#include "core/native_hotkeys.hpp"
#include "core/open_clips_hotkey.hpp"
#include "core/state.hpp"
#include "core/theme.hpp"
#include "core/ui_font.hpp"
#include "core/window_state.hpp"
#include "notify/clip_sound.hpp"
#include "notify/clip_toast.hpp"
#include "notify/notify_button.hpp"
#include "notify/notify_panel.hpp"
#include "overlays/focus_card.hpp"
#include "ui/anchored_panel.hpp"
#include "shell/shell.hpp"
#include "shell/shell_state.hpp"
#include "shell/shell_layout.hpp"
#include "share/share_monitoring.hpp"
#include "shell/shell_sleep.hpp"
#include "windows/setup_window.hpp"

namespace rk {

namespace {

bool g_openClipsHotkeyRequestInFlight = false;
// a read asked for while one was in flight, which runs once that one has answered so nothing the helper pushed is missed
bool g_readAgain = false;
// the full settings ask obs about ten things through the plugin, so a read takes the saved file alone and asks for the full read only when obs may hold something newer: at the start, after the obs settings dialog closes, after a profile change
bool g_fullSyncDue = true;
bool g_obsSettingsWasOpen = false;

bool ObsSettingsOpen()
{
	if (g_obsSettingsDialog)
		return true;
	for (QWidget *w : QApplication::topLevelWidgets()) {
		if (w->isVisible() && qstrcmp(w->metaObject()->className(), "OBSBasicSettings") == 0)
			return true;
	}
	return false;
}
bool g_startMinSeen = false;
// what the switch of obs held when it was last looked at, so a flip made in the settings of obs is told apart from a change made in replaykit
bool g_startMinLastObs = false;
// set from the moment the switch was flipped in obs until the helper shows the same value
bool g_startMinPushing = false;

// the native chrome, menus and bells follow the appearance theme: menuColors comes back on the same settings read, so this costs no extra request and lands as soon as the helper pushes the change
void ApplyNotifyThemeColors(const std::string &settingsBody)
{
	std::string menuColors = ExtractJsonObjectField(settingsBody, "menuColors");
	if (menuColors.empty())
		return;
	QColor surface(QString::fromStdString(ExtractJsonStringField(menuColors, "surface")));
	QColor border(QString::fromStdString(ExtractJsonStringField(menuColors, "border")));
	QColor tip(QString::fromStdString(ExtractJsonStringField(menuColors, "tip")));
	QColor tipInk(QString::fromStdString(ExtractJsonStringField(menuColors, "text")));
	QColor accent(QString::fromStdString(ExtractJsonStringField(menuColors, "accent")));
	QColor accentLight(QString::fromStdString(ExtractJsonStringField(menuColors, "accentLight")));
	QColor onAccent(QString::fromStdString(ExtractJsonStringField(menuColors, "onAccent")));
	QColor mPanel(QString::fromStdString(ExtractJsonStringField(menuColors, "panel")));
	QColor mField(QString::fromStdString(ExtractJsonStringField(menuColors, "field")));
	QColor mFieldHover(QString::fromStdString(ExtractJsonStringField(menuColors, "fieldHover")));
	QColor mBorderStrong(QString::fromStdString(ExtractJsonStringField(menuColors, "borderStrong")));
	QColor mDanger(QString::fromStdString(ExtractJsonStringField(menuColors, "danger")));
	QColor mMuted(QString::fromStdString(ExtractJsonStringField(menuColors, "muted")));
	bool changed = (accent.isValid() && accent != g_menuAccent) ||
		(accentLight.isValid() && accentLight != g_menuAccentLight) ||
		(onAccent.isValid() && onAccent != g_menuOnAccent) ||
		(mPanel.isValid() && mPanel != g_menuPanel) ||
		(mField.isValid() && mField != g_menuField) ||
		(mFieldHover.isValid() && mFieldHover != g_menuFieldHover) ||
		(mBorderStrong.isValid() && mBorderStrong != g_menuBorderStrong) ||
		(mDanger.isValid() && mDanger != g_menuDanger) ||
		(mMuted.isValid() && mMuted != g_menuMuted);
	if (accent.isValid()) g_menuAccent = accent;
	if (accentLight.isValid()) g_menuAccentLight = accentLight;
	if (onAccent.isValid()) g_menuOnAccent = onAccent;
	if (mPanel.isValid()) g_menuPanel = mPanel;
	if (mField.isValid()) g_menuField = mField;
	if (mFieldHover.isValid()) g_menuFieldHover = mFieldHover;
	if (mBorderStrong.isValid()) g_menuBorderStrong = mBorderStrong;
	if (mDanger.isValid()) g_menuDanger = mDanger;
	if (mMuted.isValid()) g_menuMuted = mMuted;
	QColor chromeBg(QString::fromStdString(ExtractJsonStringField(menuColors, "bg")));
	QColor chromeBar(QString::fromStdString(ExtractJsonStringField(menuColors, "bar")));
	QColor chromeSuccess(QString::fromStdString(ExtractJsonStringField(menuColors, "success")));
	QColor chromeWarning(QString::fromStdString(ExtractJsonStringField(menuColors, "warning")));
	if (chromeWarning.isValid() && chromeWarning != g_chromeWarning) {
		g_chromeWarning = chromeWarning;
		changed = true;
	}
	if (chromeBg.isValid() && chromeBg != g_chromeBg) {
		g_chromeBg = chromeBg;
		changed = true;
	}
	if (chromeBar.isValid() && chromeBar != g_chromeBar) {
		g_chromeBar = chromeBar;
		changed = true;
	}
	if (chromeSuccess.isValid() && chromeSuccess != g_chromeSuccess) {
		g_chromeSuccess = chromeSuccess;
		changed = true;
	}
	if (tip.isValid() && tip != g_notifyTipBg) {
		g_notifyTipBg = tip;
		changed = true;
	}
	if (tipInk.isValid() && tipInk != g_notifyTipFg) {
		g_notifyTipFg = tipInk;
		changed = true;
	}
	if (surface.isValid() && surface != g_notifySurface) {
		g_notifySurface = surface;
		changed = true;
	}
	if (border.isValid() && border != g_notifyBorder) {
		g_notifyBorder = border;
		changed = true;
	}
	if (!changed)
		return;
	ClearTintedSvgCache();
	AnchoredPanel::SetGround(g_notifySurface);
	RefreshNotifyBadges();
	ShellRepaintChrome();
	// the shell paints its very first frame before the helper has answered, so the colours it cannot do without are kept from the last run
	QSettings ini(WindowStateIniPath(), QSettings::IniFormat);
	ini.setValue("chromeBg", g_chromeBg.name());
	ini.setValue("chromeBar", g_chromeBar.name());
	ini.setValue("chromeInk", g_notifyTipFg.name());
}

void WriteObsStartMinimized(config_t *config, bool on)
{
	config_set_bool(config, "BasicWindow", "SysTrayWhenStarted", on);
	config_save_safe(config, "tmp", nullptr);
	g_startMinLastObs = on;
	DevLog("start minimized: obs set to %s", on ? "on" : "off");
}

// obs decides on its own whether it starts in the tray, from a switch in its system tray settings; replaykit shows the same choice, so a change on either side is carried to the other, and the saved choice of replaykit wins on the first look
void SyncStartMinimized(const std::string &settingsBody)
{
	// an answer without the field means the helper did not answer, and then nothing is changed
	const auto present = JsonBoolIfPresent(settingsBody, "startMinimized");
	if (!present)
		return;
	const bool setting = *present;
	config_t *config = obs_frontend_get_user_config();
	if (!config)
		return;
	const bool inObs = config_get_bool(config, "BasicWindow", "SysTrayWhenStarted");
	if (!g_startMinSeen) {
		g_startMinSeen = true;
		g_startMinLastObs = inObs;
		if (inObs != setting)
			WriteObsStartMinimized(config, setting);
		return;
	}
	if (inObs != g_startMinLastObs) {
		g_startMinLastObs = inObs;
		g_startMinPushing = true;
	}
	if (g_startMinPushing) {
		if (setting == inObs) {
			g_startMinPushing = false;
			return;
		}
		const std::string body = std::string("{\"startMinimized\":") + (inObs ? "true" : "false") + "}";
		RunAsync([body]() { HttpRequest("POST", "/settings", body.c_str(), 3000); });
		return;
	}
	if (setting != inObs)
		WriteObsStartMinimized(config, setting);
}

// obs asks before it exits unless replaykit turned that off; set only when the setting changes, so a flip made in the settings of obs holds until replaykit changes it again
std::optional<bool> g_closeWarningOff;

void SyncCloseWarning(const std::string &settingsBody)
{
	const auto off = JsonBoolIfPresent(settingsBody, "disableObsCloseWarning");
	if (!off || off == g_closeWarningOff)
		return;
	g_closeWarningOff = off;
	for (config_t *config : {obs_frontend_get_user_config(), obs_frontend_get_app_config()})
		if (config)
			config_set_bool(config, "General", "ConfirmOnExit", !*off);
}

} // namespace

void RequestFullSettingsSync()
{
	g_fullSyncDue = true;
	g_obsSettingsWasOpen = ObsSettingsOpen();
	PollHelperSettings();
}

void SettingsPollStart()
{
	// the settings of obs can only change while its dialog is open, and closing it hands the focus back to a window, so the full read follows that instead of a timer
	QObject::connect(qApp, &QGuiApplication::focusWindowChanged, g_callbacks, [](QWindow *) {
		const bool open = ObsSettingsOpen();
		const bool closed = g_obsSettingsWasOpen && !open;
		g_obsSettingsWasOpen = open;
		if (closed)
			RequestFullSettingsSync();
	});
	PollHelperSettings();
}

void PollHelperSettings()
{
	if (g_openClipsHotkeyRequestInFlight) {
		g_readAgain = true;
		return;
	}
	g_readAgain = false;
	const bool full = g_fullSyncDue;
	g_fullSyncDue = false;
	g_openClipsHotkeyRequestInFlight = true;
	const std::string path = full ? "/settings" : "/settings/native" + ClipBufferPollQuery();
	RunAsync([full, path]() {
		std::string settingsBody = HttpRequest("GET", path.c_str(), nullptr, 3000);
		QMetaObject::invokeMethod(g_callbacks, [settingsBody, full]() {
			g_openClipsHotkeyRequestInFlight = false;
			// a helper that did not answer is asked for the full read again on its next push, which it sends when it connects to the pipe
			if (full && settingsBody.empty())
				g_fullSyncDue = true;
			if (g_readAgain)
				QTimer::singleShot(0, g_callbacks, []() { PollHelperSettings(); });
			// the settings of the helper are taken only as it sends them; one it did not send leaves the switch as it was
			if (const auto closeToTray = JsonBoolIfPresent(settingsBody, "closeToTray"))
				g_closeToTray = *closeToTray;
			if (const auto days = JsonIntIfPresent(settingsBody, "deletedHistoryDays"))
				g_deletedHistoryOn = *days > 0;
			const bool setupPending = JsonBoolField(settingsBody, "setupWizardPending", g_setupPending);
			if (setupPending != g_setupPending)
				SetupPendingChanged(setupPending);
			// development mode is what lets the two development settings do anything; a helper that did not answer leaves both as they were, or the interface log went quiet for as long as the helper was restarting
			if (const auto development = JsonBoolIfPresent(settingsBody, "developmentMode")) {
				DevLogSetEnabled(*development && JsonBoolField(settingsBody, "logInterfaceEvents", false));
				SdkSetEnabled(*development && JsonBoolField(settingsBody, "sdkMode", false));
			}
			if (const auto recognition = JsonBoolIfPresent(settingsBody, "gameRecognition"))
				CaptureContextSetRecognition(*recognition);
			SyncStartMinimized(settingsBody);
			SyncCloseWarning(settingsBody);
			AlwaysOnTopApplySettings(settingsBody);
			RegisterOpenClipsHotkey(settingsBody);
			NativeHotkeysApplySettings(settingsBody);
			ApplyNotifyThemeColors(settingsBody);
			// what is sized to its text measures again, then every widget paints with the new family
			if (UiFontApplySettings(settingsBody)) {
				ShellFontChanged();
				PositionAllTitleKeybindBadges();
				for (QWidget *w : QApplication::allWidgets())
					w->update();
			}
			ClipToastApplySettings(settingsBody);
			ClipSoundApplySettings(settingsBody);
			RefreshTitleKeybindBadges(settingsBody);
			ShellApplySettings(settingsBody);
			ShellSleepApplySettings(settingsBody);
			ClipBufferApplySettings(settingsBody);
			FocusCardApplySettings(settingsBody);
			ShareMonitoringApplySettings(settingsBody);
			CaptureSwitchApplySettings(settingsBody);
		}, Qt::QueuedConnection);
	});
}

} // namespace rk
