// blocking http calls to the replaykit helper
#pragma once

#include <QString>
#include <functional>
#include <string>

// kHelperHost, kHelperPort and kStateFolder, written from shared/ by xtask sync-shared
#include "core/shared_values.hpp"

namespace rk {

// the port of the running helper, proven by the pid that listens there, or 0 while none is known
int HelperPort();
// the port pages are loaded from: the last one a helper was found at, the main port before that
int PagePort();
// reads the port file the helper wrote and checks its pid listens there; callers do it before they wait on the helper, and a request does it while no helper is known
void RefreshHelperPort();
// drops the known port, for when this helper ended or a new one starts, so the next request looks again
void ForgetHelperPort();
// runs on the ui thread when a helper was found at another port than the pages were loaded from
void SetHelperPortMoved(std::function<void(int fromPort, int toPort)> moved);
// the pid that listens on the port on ipv4, 0 with error set when none does
unsigned long PortListenerPid(int port, unsigned long &error);

// the address of a helper route or page, path starting with a slash
std::string HelperUrl(const char *path);
QString HelperUrl(const QString &path);

bool HttpFocusWindowSucceeded(const char *path, int timeoutMs);
std::string HttpRequest(const char *method, const char *path, const char *jsonBody, int timeoutMs);
void WhenHelperAnswers(int limitMs, std::function<void(bool up, int waitedMs)> then);

} // namespace rk
