// blocking http calls to the replaykit helper
#include "prelude.hpp"
#include "core/helper_client.hpp"

#include <iphlpapi.h>

#include "core/async.hpp"
#include "core/state.hpp"
#include "core/state_files.hpp"

namespace rk {

namespace {

// 0 while no running helper is known, so no request reaches whatever else listens at a port the helper used to have
std::atomic<int> g_helperPort{0};
// the pid the port file named, which every request checks still listens there
std::atomic<unsigned long> g_helperPid{0};
// where the pages were last loaded from: obs loads the controls dock at the main port before any helper is found
std::atomic<int> g_pagePort{kHelperPort};
std::atomic<bool> g_helperMissingLogged{false};
std::function<void(int fromPort, int toPort)> g_portMoved;

std::string Origin(int port)
{
	return std::string("http://") + kHelperHost + ":" + std::to_string(port);
}

// exactly a port and a pid, so a file cut short while the helper wrote it never reads as a port
bool ParseEndpoint(const QByteArray &text, int &port, DWORD &pid)
{
	const QList<QByteArray> parts = text.simplified().split(' ');
	if (parts.size() != 2)
		return false;
	bool portOk = false, pidOk = false;
	port = parts[0].toInt(&portOk);
	pid = parts[1].toULong(&pidOk);
	return portOk && pidOk && port > 0 && port <= 65535 && pid != 0;
}

} // namespace

DWORD PortListenerPid(int port, DWORD &error)
{
	ULONG size = 0;
	DWORD status = GetExtendedTcpTable(nullptr, &size, FALSE, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0);
	if (status != ERROR_INSUFFICIENT_BUFFER) {
		error = status;
		return 0;
	}
	// room for rows that appear between the two calls
	size += 64 * sizeof(MIB_TCPROW_OWNER_PID);
	std::vector<BYTE> buffer(size);
	status = GetExtendedTcpTable(buffer.data(), &size, FALSE, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0);
	if (status != NO_ERROR) {
		error = status;
		return 0;
	}
	const auto *table = reinterpret_cast<const MIB_TCPTABLE_OWNER_PID *>(buffer.data());
	for (DWORD i = 0; i < table->dwNumEntries; ++i) {
		if (ntohs(static_cast<u_short>(table->table[i].dwLocalPort)) == port) {
			error = 0;
			return table->table[i].dwOwningPid;
		}
	}
	error = ERROR_NOT_FOUND;
	return 0;
}

int HelperPort()
{
	return g_helperPort.load();
}

int PagePort()
{
	return g_pagePort.load();
}

void ForgetHelperPort()
{
	g_helperPort = 0;
	g_helperPid = 0;
}

void SetHelperPortMoved(std::function<void(int fromPort, int toPort)> moved)
{
	g_portMoved = std::move(moved);
}

// the helper falls back to another port when windows set the main one aside or another program holds it, and writes the port it bound with its pid; the port counts only while that pid listens there, so a stale file or a fallback port another program took since leads nowhere
void RefreshHelperPort()
{
	int port = 0;
	DWORD pid = 0;
	QFile file(TempRootPath() + QLatin1Char('/') + QString::fromLatin1(kTempHelperPortFile));
	if (file.open(QIODevice::ReadOnly)) {
		int read = 0;
		DWORD readPid = 0, error = 0;
		if (ParseEndpoint(file.read(64), read, readPid) && PortListenerPid(read, error) == readPid) {
			port = read;
			pid = readPid;
		}
	}
	g_helperPid = pid;
	const int was = g_helperPort.exchange(port);
	if (port == 0) {
		if (!g_helperMissingLogged.exchange(true))
			blog(LOG_INFO, "[replaykit] helper: no running helper found at the port it wrote");
		return;
	}
	g_helperMissingLogged = false;
	if (was != port)
		blog(LOG_INFO, "[replaykit] helper: the helper is at port %d", port);
	const int pagesAt = g_pagePort.exchange(port);
	if (pagesAt != port && g_callbacks)
		QMetaObject::invokeMethod(
			g_callbacks,
			[pagesAt, port]() {
				if (g_portMoved)
					g_portMoved(pagesAt, port);
			},
			Qt::QueuedConnection);
}

std::string HelperUrl(const char *path)
{
	return Origin(PagePort()) + path;
}

QString HelperUrl(const QString &path)
{
	return QString::fromStdString(Origin(PagePort())) + path;
}

// a page that is asked for while the helper is down (restarting after an update or a crash takes up to half a minute) lands on an error page that nothing loads again, so a browser that loads a helper page later in the session waits here first; the poll runs on a worker and then runs on the ui thread, with up false when limitMs went by without an answer
void WhenHelperAnswers(int limitMs, std::function<void(bool up, int waitedMs)> then)
{
	RunAsync([limitMs, then]() {
		const auto start = std::chrono::steady_clock::now();
		const auto until = start + std::chrono::milliseconds(limitMs);
		RefreshHelperPort();
		bool up = !HttpRequest("GET", "/version", nullptr, 800).empty();
		// a helper that is not listening refuses at once, so it is asked again soon
		while (!up && !WorkersStopping() && std::chrono::steady_clock::now() < until) {
			std::this_thread::sleep_for(std::chrono::milliseconds(250));
			RefreshHelperPort();
			up = !HttpRequest("GET", "/version", nullptr, 800).empty();
		}
		if (WorkersStopping())
			return;
		const int waitedMs = int(std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - start).count());
		QMetaObject::invokeMethod(g_callbacks, [then, up, waitedMs]() { then(up, waitedMs); }, Qt::QueuedConnection);
	});
}

// worker-thread only, it can hold for up to timeoutMs; /focus-window answers 200 whether or not it found a window, so the json body decides
bool HttpFocusWindowSucceeded(const char *path, int timeoutMs)
{
	return HttpRequest("GET", path, nullptr, timeoutMs).find("\"focused\":true") != std::string::npos;
}

// blocking request to the replaykit helper over plain winsock, to avoid linking qt6network; reads until the helper closes the connection, and callers substring-search the small, known-shape response (JsonBoolField) instead of pulling in a real json parser for two fields
std::string HttpRequest(const char *method, const char *path, const char *jsonBody, int timeoutMs)
{
	std::string response;
	// the helper must still be the listener of its port, since a helper that just ended leaves the port to whatever binds it next and answers to the obs requests it made would go there; otherwise the port file is read again, which is also how a helper that just started is found, and still none means there is nothing to ask
	int port = HelperPort();
	DWORD lookupError = 0;
	if (!port || PortListenerPid(port, lookupError) != g_helperPid.load()) {
		RefreshHelperPort();
		port = HelperPort();
	}
	if (!port)
		return response;
	WSADATA wsaData;
	if (WSAStartup(MAKEWORD(2, 2), &wsaData) != 0)
		return response;

	SOCKET sock = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
	if (sock != INVALID_SOCKET) {
		const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds((std::max)(1, timeoutMs));
		auto remaining = [&]() -> DWORD {
			auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(deadline - std::chrono::steady_clock::now()).count();
			return ms > 0 ? (DWORD)ms : 0;
		};

		sockaddr_in addr = {};
		addr.sin_family = AF_INET;
		addr.sin_port = htons((u_short)port);
		inet_pton(AF_INET, kHelperHost, &addr.sin_addr);

		u_long nonblocking = 1;
		bool connected = false;
		if (ioctlsocket(sock, FIONBIO, &nonblocking) == 0) {
			int result = connect(sock, (sockaddr *)&addr, sizeof(addr));
			if (result == 0) connected = true;
			else if (WSAGetLastError() == WSAEWOULDBLOCK) {
				fd_set writable, failed;
				FD_ZERO(&writable);
				FD_ZERO(&failed);
				FD_SET(sock, &writable);
				FD_SET(sock, &failed);
				DWORD ms = remaining();
				timeval wait = { (long)(ms / 1000), (long)(ms % 1000) * 1000 };
				if (ms && select(0, nullptr, &writable, &failed, &wait) > 0 && FD_ISSET(sock, &writable)) {
					int error = 0, size = sizeof(error);
					connected = getsockopt(sock, SOL_SOCKET, SO_ERROR, (char *)&error, &size) == 0 && error == 0;
				}
			}
		}
		nonblocking = 0;
		if (connected && ioctlsocket(sock, FIONBIO, &nonblocking) == 0) {
			std::string body = jsonBody ? jsonBody : "";
			// the helper only accepts same-origin requests on trusted routes -- pretend to be the dock.
			std::string req = std::string(method) + " " + path + " HTTP/1.1\r\n" + "Host: " + kHelperHost + ":" + std::to_string(port) + "\r\n" + "Origin: " + Origin(port) + "\r\n";
			if (!body.empty()) {
				req += "Content-Type: application/json\r\n";
				req += "Content-Length: " + std::to_string(body.size()) + "\r\n";
			}
			req += "Connection: close\r\n\r\n" + body;
			size_t sent = 0;
			while (sent < req.size()) {
				DWORD ms = remaining();
				if (!ms || setsockopt(sock, SOL_SOCKET, SO_SNDTIMEO, (const char *)&ms, sizeof(ms)) != 0) break;
				int n = send(sock, req.data() + sent, (int)std::min<size_t>(req.size() - sent, 64 * 1024), 0);
				if (n <= 0) break;
				sent += n;
			}
			if (sent == req.size()) {
				char buf[2048];
				constexpr size_t responseLimit = 16 * 1024 * 1024;
				while (true) {
					DWORD ms = remaining();
					if (!ms || setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, (const char *)&ms, sizeof(ms)) != 0) {
						response.clear();
						break;
					}
					int n = recv(sock, buf, sizeof(buf), 0);
					if (n == 0) break;
					if (n < 0 || response.size() + (size_t)n > responseLimit) {
						response.clear();
						break;
					}
					response.append(buf, n);
				}
			}
		}
		closesocket(sock);
	}
	WSACleanup();
	return response;
}

} // namespace rk
