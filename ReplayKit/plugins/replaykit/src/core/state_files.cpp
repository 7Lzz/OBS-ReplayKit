// where the saved state and the temp files of replaykit are on the disk, by the same rules as shared/src/state_layout.rs and shared/src/values.rs
#include "prelude.hpp"
#include "core/state_files.hpp"

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QStandardPaths>

#include "core/shared_values.hpp"

namespace rk {

QString ReplayKitRootPath()
{
	return qEnvironmentVariable("APPDATA") + QStringLiteral("/obs-studio/") + QString::fromLatin1(kReplayKitFolder);
}

QString StateFilePath(const QString &name)
{
	const QString root = ReplayKitRootPath();
	const QString folder = root + QLatin1Char('/') + QString::fromLatin1(kStateFolder);
	const QString current = folder + QLatin1Char('/') + name;
	if (QFileInfo::exists(current))
		return current;
	// the places older installs kept this file in, from the table of shared/src/values.rs; the installer and the helper move each file over once, so these only matter until then
	for (const StateOldPlaces &entry : kStateOldPlaces) {
		if (name != QLatin1String(entry.file))
			continue;
		for (const char *place : entry.places) {
			if (!place)
				break;
			const QString legacy = root + QLatin1Char('/') + QString::fromLatin1(place) + name;
			if (QFileInfo::exists(legacy))
				return legacy;
		}
		break;
	}
	QDir().mkpath(folder);
	return current;
}

QJsonObject ReadSettingsFileJson()
{
	QFile file(StateFilePath(QString::fromLatin1(kSettingsFile)));
	if (!file.open(QIODevice::ReadOnly) || file.size() > kSettingsFileMaxBytes)
		return {};
	return QJsonDocument::fromJson(file.readAll()).object();
}

QString TempRootPath()
{
	return QStandardPaths::writableLocation(QStandardPaths::TempLocation) + QLatin1Char('/') + QString::fromLatin1(kTempFolder);
}

QString TempScratchPath()
{
	return TempRootPath() + QLatin1Char('/') + QString::fromLatin1(kTempScratchFolder);
}

} // namespace rk
