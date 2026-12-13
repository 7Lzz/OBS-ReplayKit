// obs module entry points of the native replaykit plugin -- everything else lives in the rk namespace under src/ (the window shell, tray menu, notification bell, hotkeys and the pipe to the helper)
#include "prelude.hpp"

#include "app/clip_buffer.hpp"
#include "app/encoder_guard.hpp"
#include "app/frontend_events.hpp"
#include "app/main_window_filter.hpp"
#include "app/obs_actions.hpp"
#include "app/obs_menu.hpp"
#include "app/sdk_commands.hpp"
#include "app/tools_actions.hpp"
#include "core/async.hpp"
#include "core/cef_host.hpp"
#include "core/helper_client.hpp"
#include "core/crash_reporter.hpp"
#include "core/draw_util.hpp"
#include "core/elevation.hpp"
#include "core/program_preview.hpp"
#include "core/graphics_device.hpp"
#include "core/helper_launcher.hpp"
#include "core/ipc_pipe.hpp"
#include "core/idle_memory.hpp"
#include "core/locale.hpp"
#include "core/main_window.hpp"
#include "core/open_clips_hotkey.hpp"
#include "core/power_throttling.hpp"
#include "core/audio_group.hpp"
#include "core/process_group.hpp"
#include "core/state.hpp"
#include "core/window_state.hpp"
#include "layout/controls_dock.hpp"
#include "layout/ui_layout.hpp"
#include "notify/clip_sound.hpp"
#include "notify/clip_toast.hpp"
#include "notify/notify_tip.hpp"
#include "overlays/bongo.hpp"
#include "overlays/focus_card.hpp"
#include "shell/shell.hpp"
#include "share/share_audio.hpp"
#include "share/share_link.hpp"

OBS_DECLARE_MODULE()

bool obs_module_load(void)
{
	using namespace rk;
	// before anything starts, since a relaunch with administrator rights ends this copy at once
	ElevateIfAsked();
	LocaleLoad();
	OptOutOfPowerThrottling();
	GroupAudioWithHost();
	StartProcessGroup();
	RegisterBongo();
	RegisterFocusCard();
	g_callbacks = new QObject();
	ClipBufferInit();
	StartWorkers();
	StartReplayKitCrashReporter();
	InstallOpenClipsHotkeyFilter();
	obs_frontend_add_event_callback(OnFrontendEvent, nullptr);
	StartPipeServer();
	StartGraphicsWatch(
		*g_callbacks,
		[]() {
			ReleaseShareGraphics();
			ReleaseProgramPreviewGraphics();
			ReleaseFocusCardGraphics();
		},
		[]() {
			ClipBufferGraphicsChanged();
			RestartObsIfGraphicsStayLost();
		});
	ShareLinkStart();
	ToolsActionsRegister();
	// the dock first, since it may sit on an error page that no script in it can move
	SetHelperPortMoved([](int fromPort, int toPort) {
		QCefWidget *dock = ControlsDockBrowser();
		PointControlsDockAtHelper();
		MoveHelperPages(fromPort, toPort, dock);
	});
	HelperLauncherStart();
	return true;
}

// runs inside obs init, after every module has loaded but before the main window is first shown, which is the one point the frameless flag can still be set without qt recreating the native window. the layout for this whole process is decided here (see g_shellOn); the parts of the clean layout that need no dock (menu bar, preview strip, stage margin, title bar, rail) land before the first paint instead of flashing the stock chrome. the docks themselves wait for FINISHED_LOADING
void obs_module_post_load(void)
{
	using namespace rk;
	// before obs builds its outputs from the profile, so a gpu encoder that did not load never reaches them
	EnsureUsableEncoders();
	InitLayoutAtStartup();
	if (g_wantedLayout == UiLayout::Clean && !g_shellBootSkipped) {
		QSettings(WindowStateIniPath(), QSettings::IniFormat).setValue("shellBootPending", true);
		if (ShellEnableFrame(ObsMainWindowQt())) {
			ApplyLayoutChrome(true);
			ShellBuild();
		}
	}
}

void obs_module_unload(void)
{
	using namespace rk;
	obs_frontend_remove_event_callback(OnFrontendEvent, nullptr);
	SdkStopFocusTrace();
	StopPipeServer();
	ProgramPreviewStop();
	IdleMemory::Stop();
	StopWorkers();
	StopGraphicsWatch();
	ClipBufferShutdown();
	ClipSoundStop();
	ClipToastDestroy();
	NotifyTipDestroy();
	ToolsActionsUnregister();
	UnloadObsActions();
	UnloadObsMenus();
	ClearTintedSvgCache();
	// destroy queued callbacks before their code is unloaded with this module.
	delete g_callbacks;
	g_callbacks = nullptr;
	RemoveNotifyTrackFilter();
	RemoveOpenClipsHotkey();
	RemoveMainWindowCloseFilter();
	StopReplayKitCrashReporter();
	StopProcessGroup();
	StopAudioGroup();
}
