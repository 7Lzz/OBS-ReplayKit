// where the saved state and the temp files of replaykit are on the disk, by the same rules as shared/src/state_layout.rs and shared/src/values.rs
#pragma once

#include <QJsonObject>
#include <QString>

namespace rk {

// the replaykit folder in the obs config of the user (kReplayKitFolder)
QString ReplayKitRootPath();
// the path to read and write a state file right now: the state folder, or an older place only while the file is still there and has not been moved yet
QString StateFilePath(const QString &name);
// reads replaykit_settings.json from disk with the shared size cap; returns an empty object when missing, oversize, or malformed
QJsonObject ReadSettingsFileJson();
// the folder of replaykit under the temp folder of windows, and the scratch folder inside it
QString TempRootPath();
QString TempScratchPath();

} // namespace rk
