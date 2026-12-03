// opens the first-run setup window; the clean layout shows its setup view instead
#include "prelude.hpp"
#include "windows/setup_window.hpp"

#include "app/always_on_top.hpp"
#include "core/app_icon.hpp"
#include "core/async.hpp"
#include "core/cef_host.hpp"
#include "core/helper_client.hpp"
#include "core/state.hpp"
#include "shell/shell_state.hpp"
#include "shell/shell_types.hpp"
#include "shell/shell_views.hpp"
#include "windows/cef_host_window.hpp"

namespace rk {

namespace {

bool g_setupCheckInFlight = false;

void SyncSetupWindowClose()
{
	if (!g_setupWindow)
		return;
	if (HMENU menu = GetSystemMenu((HWND)g_setupWindow->winId(), FALSE))
		EnableMenuItem(menu, SC_CLOSE, MF_BYCOMMAND | (g_setupPending ? MF_GRAYED : MF_ENABLED));
}

// twin of CreateSettingsWindow for the one-time first-run wizard; it gets the same native icon path so the favicon of cef cannot leave setup looking diffrent from clips and settings
void CreateSetupWindow(bool quiet)
{
	if (!CefOpen()) {
		blog(LOG_WARNING, "[replaykit] obs-browser is unavailable or shutting down; cannot open the setup wizard");
		return;
	}

	CefHostWindow *win = new CefHostWindow();
	win->setAttribute(Qt::WA_DeleteOnClose, false);
	win->setWindowTitle(kSetupWindowTitle);
	win->resize(820, 640);
	win->setMinimumSize(kSetupWindowMinWidth, kSetupWindowMinHeight);

	QVBoxLayout *layout = new QVBoxLayout(win);
	layout->setContentsMargins(0, 0, 0, 0);
	QCefWidget *browser = g_cef->create_widget(win, HelperUrl("/setup-view"), nullptr);
	if (!browser) {
		blog(LOG_WARNING, "[replaykit] obs-browser returned null creating the setup window");
		delete win;
		return;
	}
	layout->addWidget(browser);
	win->browser = browser;

	ForceTaskbarButton(win);
	win->show();
	AlwaysOnTopFollow(win);
	if (!quiet) {
		win->raise();
		win->activateWindow();
	}
	g_setupWindow = win;
	SyncSetupWindowClose();
	RefreshAppIcon();
	QTimer::singleShot(500, g_callbacks, []() { if (g_setupWindow) ApplyAuxWindowIcon(g_setupWindow, &g_ownedIconSetup, &g_taggedSetup); });
	QTimer::singleShot(1600, g_callbacks, []() { if (g_setupWindow) ApplyAuxWindowIcon(g_setupWindow, &g_ownedIconSetup, &g_taggedSetup); });
}

} // namespace

void SetupPendingChanged(bool pending)
{
	g_setupPending = pending;
	if (g_shellRail)
		g_shellRail->SyncLock();
	SyncSetupWindowClose();
}

// quiet = show it without pulling focus off obs. a pending first run is opened loud now, so a window sitting in the tray comes out and takes focus; only an older helper still asks for quiet.
void ShowSetup(bool quiet)
{
	if (g_shellOn) {
		ShellOpenView(ShellView::Setup, quiet);
		return;
	}
	if (g_setupWindow) {
		g_setupWindow->show();
		if (!quiet) {
			g_setupWindow->raise();
			g_setupWindow->activateWindow();
		}
		return;
	}
	if (g_setupCheckInFlight)
		return;
	g_setupCheckInFlight = true;

	// nothing else ever opens this title, so no /focus-window pre-check like ShowSettings needs.
	RunAsync([quiet]() {
		bool cefReady = EnsureCefReadyBlocking();
		QMetaObject::invokeMethod(
			g_callbacks,
			[cefReady, quiet]() {
				g_setupCheckInFlight = false;
				if (cefReady)
					CreateSetupWindow(quiet);
			},
			Qt::QueuedConnection);
	});
}

} // namespace rk
