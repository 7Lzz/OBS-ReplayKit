// obs actions the tray menu, the dock pages and the shell trigger
#pragma once

#include <string>

namespace rk {

void HandleConfirmRequest(const std::string &kind);
void PromptInstallSharePreview();
void ToggleSharePreview(bool checked);
void RestartObs();
// called on every graphics loss and recovery; restarts obs through the helper when a loss is still there a few seconds later
void RestartObsIfGraphicsStayLost();
void OpenCrashLogsFolder();
void ConfirmedExit();
void ToggleRecording();
void ToggleReplayBuffer();
// puts the WASD Overlay and Mouse Overlay items of the current scene into a group named Group, the shape the helper scene file gives the input overlay; no obs request makes a group
void GroupInputOverlay();
// closes any open confirmation or error dialogs before the module unloads
void UnloadObsActions();

} // namespace rk
