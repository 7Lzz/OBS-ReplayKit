// places our controls dock, hides the native one and keeps the dock title renamed
#pragma once

#include <QTimer>

class QCefWidget;

namespace rk {

void ApplyControlsDockTweaks();
// the browser of our controls dock, nullptr until obs has built it
QCefWidget *ControlsDockBrowser();
// loads the dock from the port pages are loaded from when it shows another one
void PointControlsDockAtHelper();
void PatchBrowserDockTitleInUserIni();

extern QTimer *g_dockTweakTimer;

} // namespace rk
