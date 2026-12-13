// the live program picture for page previews: the program scene without the replaykit overlays at preview size, encoded to jpeg off the graphics thread and written into the file mapping the helper streams from
#pragma once

namespace rk {

// the helper asks for frames while a page shows them and repeats the ask every second or two; frames stop by themselves once the asks stop, so a helper that dies cannot leave obs encoding
void ProgramPreviewKeepAlive();
void ProgramPreviewStop();
void ProgramPreviewShutdown();
void ReleaseProgramPreviewGraphics();

}
