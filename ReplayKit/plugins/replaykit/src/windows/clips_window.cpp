// opens, toggles and focuses the clips window; the clean layout shows its clips view instead
#include "prelude.hpp"
#include "windows/clips_window.hpp"

#include <QLineEdit>

#include "app/always_on_top.hpp"
#include "chrome/title_keybind_badge.hpp"
#include "core/app_icon.hpp"
#include "core/async.hpp"
#include "core/cef_host.hpp"
#include "core/helper_client.hpp"
#include "core/state.hpp"
#include "core/window_state.hpp"
#include "notify/notify_button.hpp"
#include "ui/anchored_panel.hpp"
#include "shell/shell_types.hpp"
#include "shell/shell_views.hpp"

namespace rk {

namespace {

// ui-thread only flag guarding against a second click opening a redundant window while the first ones background check is still talking to the helper
bool g_clipsCheckInFlight = false;

// cef treats a close event of the parent qwidget as a request to close the browser even when qt leaves the parent allocated, so the event is ignored after the window is hidden and the browser stays usable when a hotkey reopens clips right afterward
class ClipsWindow : public QWidget {
private:
	void PublishState(bool shown)
	{
		if (!g_clipsBrowser || !CefOpen())
			return;
		const bool keepEditor = isMinimized() && property("replaykitEditorActive").toBool();
		RunBrowserScript(g_clipsBrowser, shown ? "window.dispatchEvent(new CustomEvent('replaykit-window',{detail:{shown:true,windowUp:true}}));" : keepEditor ? "window.dispatchEvent(new CustomEvent('replaykit-window',{detail:{shown:false,windowUp:true}}));" : "window.dispatchEvent(new CustomEvent('replaykit-window',{detail:{shown:false,windowUp:false}}));");
	}

protected:
	void showEvent(QShowEvent *event) override
	{
		QWidget::showEvent(event);
		PublishState(true);
	}
	void hideEvent(QHideEvent *event) override
	{
		QWidget::hideEvent(event);
		PublishState(false);
	}
	void closeEvent(QCloseEvent *event) override
	{
		SaveClipsWindowGeometry(this);
		hide();
		AnchoredPanel::HideOwnedBy(this);
		event->ignore();
	}
	// minimize is treated exactly like close -- hide the window instead of leaving a taskbar stub, and drop the WindowMinimized bit so the next ShowClips/ToggleClips brings it back at its normal (or maximized) size rather than still-minimized; deferred one tick since clearing the state mid WindowStateChange fights the window managers own minimize animation.
	void changeEvent(QEvent *event) override
	{
		QWidget::changeEvent(event);
		if (event->type() == QEvent::WindowStateChange && isMinimized()) {
			if (property("replaykitEditorActive").toBool()) {
				AnchoredPanel::HideOwnedBy(this);
				PublishState(false);
				return;
			}
			QTimer::singleShot(0, this, [this]() {
				hide();
				AnchoredPanel::HideOwnedBy(this);
				setWindowState(windowState() & ~Qt::WindowMinimized);
			});
		} else if (event->type() == QEvent::WindowStateChange) {
			PublishState(isVisible());
		}
	}
	void moveEvent(QMoveEvent *event) override
	{
		QWidget::moveEvent(event);
		ScheduleClipsGeometrySave();
	}
	void resizeEvent(QResizeEvent *event) override
	{
		QWidget::resizeEvent(event);
		ScheduleClipsGeometrySave();
	}
};

// clear a leftover WindowMinimized bit before showing so a Clips window that was minimized then hidden comes back at its real size instead of a taskbar stub; keeps WindowMaximized intact.
void UnminimizeClips()
{
	if (g_clipsWindow)
		g_clipsWindow->setWindowState(g_clipsWindow->windowState() & ~Qt::WindowMinimized);
}

// ui-thread only -- builds the actual window once we know theres no existing clips window to reuse and cef is already confirmed started via EnsureCefReadyBlocking
void CreateClipsWindow()
{
	if (!CefOpen()) {
		blog(LOG_WARNING, "[replaykit] obs-browser is unavailable or shutting down; cannot open clips");
		return;
	}

	QWidget *win = new ClipsWindow();
	// closing clips only hides it: keeping its cef host alive avoids a deferred delete racing a hotkey that reopens it right after the close, which could leave a blank window or reach qt through a stale widget pointer
	win->setAttribute(Qt::WA_DeleteOnClose, false);
	win->setWindowTitle(kClipsWindowTitle);
	win->resize(1280, 800);
	win->setMinimumSize(kClipsWindowMinWidth, kClipsWindowMinHeight);

	QVBoxLayout *layout = new QVBoxLayout(win);
	layout->setContentsMargins(0, 0, 0, 0);
	// nullptr cookie manager shares the same cef storage as every other obs-browser dock, keeping streamable sign-in and favorites consistent with the docked clips ui
	QCefWidget *browser = g_cef->create_widget(win, HelperUrl("/clips-view"), nullptr);
	if (!browser) {
		blog(LOG_WARNING, "[replaykit] obs-browser returned null creating the clips window");
		delete win;
		return;
	}
	layout->addWidget(browser);
	g_clipsBrowser = browser;
	g_clipsWindow = win;
	auto *status = new QLineEdit(win);
	status->hide();
	QObject::connect(browser, SIGNAL(titleChanged(QString)), status, SLOT(setText(QString)));
	QObject::connect(status, &QLineEdit::textChanged, win, [win](const QString &title) { win->setProperty("replaykitEditorActive", title == QLatin1String("rk-status:clips:editor")); });

	// restore the remembered position/size before the first show so it doesnt flash at the default spot.
	RestoreWindowGeometry("clipsWindow", win);

	ForceTaskbarButton(win);
	win->show();
	AlwaysOnTopFollow(win);
	// retag BEFORE taking focus -- RefreshAppIcon rebuilds taskbar buttons across our windows (ITaskbarList DeleteTab/AddTab) and that drops the foreground state, so activating first left clips open but unfocused and pushed settings behind
	RefreshAppIcon(); // give the fresh window the current app icon + taskbar retag
	win->raise();
	win->activateWindow();
	AttachNotifyButton(win);
	AttachTitleKeybindBadge(win);
}

// true when the foreground window is clips or a window it owns (the confirm dialog, the bell panel); cef keeps focus on a child hwnd, and windows still reports the top-level clips window as the foreground one
bool ClipsWindowIsForeground()
{
	if (!g_clipsWindow)
		return false;
	HWND foreground = GetForegroundWindow();
	return foreground && GetAncestor(foreground, GA_ROOTOWNER) == (HWND)g_clipsWindow->winId();
}

// brings the already open clips window in front of whatever has focus. the keybind counts as input for this process, so the qt calls normally win the foreground; attaching to the input queue of the current foreground thread covers the times windows still refuses
void BringClipsForward()
{
	if (!g_clipsWindow)
		return;
	UnminimizeClips();
	g_clipsWindow->raise();
	g_clipsWindow->activateWindow();
	HWND clips = (HWND)g_clipsWindow->winId();
	if (GetForegroundWindow() != clips) {
		HWND foreground = GetForegroundWindow();
		DWORD foregroundThread = foreground ? GetWindowThreadProcessId(foreground, nullptr) : 0;
		DWORD thisThread = GetCurrentThreadId();
		bool attached = foregroundThread && foregroundThread != thisThread && AttachThreadInput(thisThread, foregroundThread, TRUE);
		BringWindowToTop(clips);
		SetForegroundWindow(clips);
		if (attached)
			AttachThreadInput(thisThread, foregroundThread, FALSE);
	}
	blog(LOG_INFO, "[replaykit] clips keybind: window was open without focus, brought forward (%s)",
	     GetForegroundWindow() == clips ? "focused" : "windows kept the foreground elsewhere");
}

} // namespace

void ShowClips()
{
	if (g_menuShownTimer.isValid() && g_menuShownTimer.elapsed() < kMenuClickDebounceMs)
		return;
	if (g_shellOn) {
		ShellOpenView(ShellView::Clips, false);
		return;
	}
	if (g_clipsWindow) {
		if (!g_clipsWindow->isVisible() && g_clipsBrowser)
			RunBrowserScript(g_clipsBrowser, "window.__replaykitResetClips && window.__replaykitResetClips();");
		UnminimizeClips();
		g_clipsWindow->show();
		g_clipsWindow->raise();
		g_clipsWindow->activateWindow();
		return;
	}
	if (g_clipsCheckInFlight)
		return;
	g_clipsCheckInFlight = true;

	// checks /focus-window first since the docks own button or a leftover window may already have one open, then runs both blocking http calls off the ui thread and posts back thru queued invokeMethod since qwidget/qcefwidget arent thread-safe
	RunAsync([]() {
		const QByteArray path = "/focus-window?title=" + QUrl::toPercentEncoding(QString::fromLatin1(kClipsWindowTitle));
		bool focused = HttpFocusWindowSucceeded(path.constData(), 800);
		bool cefReady = focused || EnsureCefReadyBlocking();
		QMetaObject::invokeMethod(
			g_callbacks,
			[focused, cefReady]() {
				g_clipsCheckInFlight = false;
				if (!focused && cefReady)
					CreateClipsWindow();
			},
			Qt::QueuedConnection);
	});
}

void ToggleClips()
{
	if (g_shellOn) {
		ShellToggleClips();
		return;
	}
	if (g_clipsWindow) {
		if (g_clipsWindow->isVisible()) {
			// the keybind only closes a clips window that has focus; one that is open but behind something else is brought forward instead
			if (!ClipsWindowIsForeground()) {
				BringClipsForward();
				return;
			}
			SaveClipsWindowGeometry();
			if (g_clipsWindow->property("replaykitEditorActive").toBool())
				g_clipsWindow->showMinimized();
			else
				g_clipsWindow->hide();
			AnchoredPanel::HideOwnedBy(g_clipsWindow);
			return;
		}
		if (g_clipsBrowser)
			RunBrowserScript(g_clipsBrowser, "window.__replaykitResetClips && window.__replaykitResetClips();");
		UnminimizeClips();
		g_clipsWindow->show();
		g_clipsWindow->raise();
		g_clipsWindow->activateWindow();
		return;
	}
	ShowClips();
}

void ClipsWindowClipSaving(const std::string &args)
{
	if (g_clipsBrowser)
		RunBrowserScript(g_clipsBrowser, "window.__rkClipSaving && window.__rkClipSaving.apply(null, " + args + ");");
}

} // namespace rk
