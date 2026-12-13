// the live program picture for page previews: the program scene drawn again at preview size without the replaykit overlays (the page draws the overlay itself, so the picture must not hold it), read back a frame late so the gpu never waits, encoded to jpeg by a worker and written into the file mapping the helper streams from
#include "prelude.hpp"
#include "core/program_preview.hpp"
#include "core/graphics_device.hpp"
#include "core/shared_values.hpp"

#include <graphics/matrix4.h>
#include <graphics/vec4.h>

#include <QBuffer>
#include <QImage>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstring>
#include <mutex>
#include <thread>
#include <vector>

namespace rk {

namespace {

using Clock = std::chrono::steady_clock;

// how long frames keep coming after the last ask of the helper
constexpr auto kKeepAlive = std::chrono::seconds(5);

struct Header {
	volatile LONG sequence;
	uint32_t length;
	uint32_t width;
	uint32_t height;
};
static_assert(sizeof(Header) == kProgramPreviewHeaderBytes, "the header must match shared/src/values.rs");

// start, stop and the keep alive run on the pipe thread and the ui thread, so they take this lock
std::mutex g_control;
bool g_running = false;
bool g_shuttingDown = false;
std::thread g_worker;
HANDLE g_mapping = nullptr;
uint8_t *g_view = nullptr;
uint32_t g_width = 0;
uint32_t g_height = 0;

// the graphics thread owns these: the drawing and two staging surfaces, so a frame is read back the frame after it was drawn
gs_texrender_t *g_render = nullptr;
gs_stagesurf_t *g_stages[2] = {nullptr, nullptr};
bool g_staged[2] = {false, false};
int g_next = 0;
uint32_t g_baseWidth = 0;
uint32_t g_baseHeight = 0;

// the handoff from the graphics thread to the worker: one frame at a time, and no frame is drawn while the worker is still on the last one
std::mutex g_frameLock;
std::condition_variable g_frameReady;
std::vector<uint8_t> g_frame;
uint32_t g_stride = 0;
bool g_hasFrame = false;
bool g_quit = false;
std::atomic<bool> g_busy{false};
std::atomic<int64_t> g_askedAt{0};

int64_t Now()
{
	return std::chrono::duration_cast<std::chrono::milliseconds>(Clock::now().time_since_epoch()).count();
}

bool IsOverlay(obs_source_t *source)
{
	const char *kind = obs_source_get_unversioned_id(source);
	return kind && (std::strcmp(kind, kInputOverlaySourceKind) == 0 || std::strcmp(kind, kBongoSourceKind) == 0 || std::strcmp(kind, kLegacyBongoSourceKind) == 0);
}

// draws a scene item the way the scene places it, minus crop and scale filtering, and goes into groups so an overlay inside one is left out too
bool DrawItem(obs_scene_t *, obs_sceneitem_t *item, void *)
{
	if (!obs_sceneitem_visible(item))
		return true;
	obs_source_t *source = obs_sceneitem_get_source(item);
	if (!source || IsOverlay(source))
		return true;
	matrix4 transform;
	obs_sceneitem_get_draw_transform(item, &transform);
	gs_matrix_push();
	gs_matrix_mul(&transform);
	if (obs_sceneitem_is_group(item))
		obs_scene_enum_items(obs_sceneitem_group_get_scene(item), DrawItem, nullptr);
	else
		obs_source_video_render(source);
	gs_matrix_pop();
	return true;
}

void DrawProgram()
{
	obs_source_t *output = obs_get_output_source(0);
	if (!output)
		return;
	obs_source_t *shown = obs_source_get_type(output) == OBS_SOURCE_TYPE_TRANSITION ? obs_transition_get_active_source(output) : obs_source_get_ref(output);
	obs_source_release(output);
	if (!shown)
		return;
	vec4 clear;
	vec4_zero(&clear);
	gs_clear(GS_CLEAR_COLOR, &clear, 0.0f, 0);
	gs_ortho(0.0f, float(g_baseWidth), 0.0f, float(g_baseHeight), -100.0f, 100.0f);
	gs_blend_state_push();
	gs_blend_function_separate(GS_BLEND_SRCALPHA, GS_BLEND_INVSRCALPHA, GS_BLEND_ONE, GS_BLEND_INVSRCALPHA);
	if (obs_scene_t *scene = obs_scene_from_source(shown))
		obs_scene_enum_items(scene, DrawItem, nullptr);
	else
		obs_source_video_render(shown);
	gs_blend_state_pop();
	obs_source_release(shown);
}

void HandOff(gs_stagesurf_t *stage)
{
	uint8_t *data = nullptr;
	uint32_t linesize = 0;
	if (!gs_stagesurface_map(stage, &data, &linesize))
		return;
	{
		std::lock_guard<std::mutex> lock(g_frameLock);
		g_frame.assign(data, data + size_t(linesize) * g_height);
		g_stride = linesize;
		g_hasFrame = true;
		g_busy.store(true);
	}
	gs_stagesurface_unmap(stage);
	g_frameReady.notify_one();
}

void OnRendered(void *)
{
	if (g_busy.load() || GraphicsStatus().Lost())
		return;
	if (!g_render)
		g_render = gs_texrender_create(GS_BGRA, GS_ZS_NONE);
	if (!g_render)
		return;
	gs_texrender_reset(g_render);
	if (!gs_texrender_begin(g_render, g_width, g_height))
		return;
	DrawProgram();
	gs_texrender_end(g_render);

	gs_texture_t *tex = gs_texrender_get_texture(g_render);
	if (!tex)
		return;
	gs_stagesurf_t *&stage = g_stages[g_next];
	if (!stage)
		stage = gs_stagesurface_create(g_width, g_height, GS_BGRA);
	if (!stage)
		return;
	gs_stage_texture(stage, tex);
	g_staged[g_next] = true;
	const int other = g_next ^ 1;
	if (g_staged[other])
		HandOff(g_stages[other]);
	g_next = other;
}

void WriteFrame(const QByteArray &jpeg)
{
	if (!g_view || size_t(jpeg.size()) > kProgramPreviewMappingBytes - kProgramPreviewHeaderBytes)
		return;
	auto *header = reinterpret_cast<Header *>(g_view);
	InterlockedIncrement(&header->sequence);
	std::memcpy(g_view + kProgramPreviewHeaderBytes, jpeg.constData(), size_t(jpeg.size()));
	header->length = uint32_t(jpeg.size());
	header->width = g_width;
	header->height = g_height;
	InterlockedIncrement(&header->sequence);
}

bool AskedLately()
{
	return Now() - g_askedAt.load() <= std::chrono::duration_cast<std::chrono::milliseconds>(kKeepAlive).count();
}

// the caller holds g_control and the worker is done or is the caller; once the callback is removed the graphics thread no longer touches the drawing, so it is freed here
void Teardown()
{
	obs_remove_main_rendered_callback(OnRendered, nullptr);
	obs_enter_graphics();
	ReleaseProgramPreviewGraphics();
	obs_leave_graphics();
	UnmapViewOfFile(g_view);
	CloseHandle(g_mapping);
	g_view = nullptr;
	g_mapping = nullptr;
	g_running = false;
	blog(LOG_INFO, "[replaykit] program preview off");
}

// the worker ends the preview itself once the helper stops asking; an explicit stop that holds the lock is joining this thread, so the worker then leaves it to that stop
bool StoppedWhenIdle()
{
	if (AskedLately())
		return false;
	std::unique_lock<std::mutex> control(g_control, std::try_to_lock);
	if (!control.owns_lock() || AskedLately())
		return false;
	Teardown();
	return true;
}

void RunWorker()
{
	std::vector<uint8_t> pixels;
	uint32_t stride = 0;
	for (;;) {
		{
			std::unique_lock<std::mutex> lock(g_frameLock);
			g_frameReady.wait_for(lock, std::chrono::seconds(1), []() { return g_hasFrame || g_quit; });
			if (g_quit)
				return;
			if (!g_hasFrame) {
				lock.unlock();
				if (StoppedWhenIdle())
					return;
				continue;
			}
			pixels.swap(g_frame);
			stride = g_stride;
			g_hasFrame = false;
		}
		// bgra in memory is what qt calls rgb32 on a little endian machine, and the alpha of the program is not drawn
		const QImage image(pixels.data(), int(g_width), int(g_height), int(stride), QImage::Format_RGB32);
		QByteArray jpeg;
		QBuffer buffer(&jpeg);
		buffer.open(QIODevice::WriteOnly);
		if (image.save(&buffer, "JPG", kProgramPreviewJpegQuality))
			WriteFrame(jpeg);
		g_busy.store(false);
		if (StoppedWhenIdle())
			return;
	}
}

bool Start()
{
	obs_video_info ovi = {};
	if (!obs_get_video_info(&ovi) || !ovi.base_width || !ovi.base_height)
		return false;
	const uint32_t width = std::min<uint32_t>(ovi.base_width, uint32_t(kProgramPreviewWidth)) & ~1u;
	const uint32_t height = std::max<uint32_t>(2, uint32_t(uint64_t(ovi.base_height) * width / ovi.base_width) & ~1u);

	g_mapping = CreateFileMappingW(INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE, 0, kProgramPreviewMappingBytes, kProgramPreviewMapping);
	if (!g_mapping)
		return false;
	g_view = static_cast<uint8_t *>(MapViewOfFile(g_mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0));
	if (!g_view) {
		CloseHandle(g_mapping);
		g_mapping = nullptr;
		return false;
	}
	g_width = width;
	g_height = height;
	g_baseWidth = ovi.base_width;
	g_baseHeight = ovi.base_height;
	{
		std::lock_guard<std::mutex> lock(g_frameLock);
		g_quit = false;
		g_hasFrame = false;
	}
	g_busy.store(false);
	if (g_worker.joinable())
		g_worker.join();
	g_worker = std::thread(RunWorker);

	obs_add_main_rendered_callback(OnRendered, nullptr);
	blog(LOG_INFO, "[replaykit] program preview on at %ux%u", width, height);
	return true;
}

void StopLocked()
{
	if (g_running) {
		obs_remove_main_rendered_callback(OnRendered, nullptr);
		{
			std::lock_guard<std::mutex> frameLock(g_frameLock);
			g_quit = true;
		}
		g_frameReady.notify_one();
	}
	if (g_worker.joinable())
		g_worker.join();
	if (g_running)
		Teardown();
}

}

void ProgramPreviewKeepAlive()
{
	g_askedAt.store(Now());
	std::lock_guard<std::mutex> lock(g_control);
	if (g_shuttingDown)
		return;
	if (!g_running)
		g_running = Start();
}

void ProgramPreviewStop()
{
	g_askedAt.store(0);
	std::lock_guard<std::mutex> lock(g_control);
	StopLocked();
}

void ProgramPreviewShutdown()
{
	g_askedAt.store(0);
	std::lock_guard<std::mutex> lock(g_control);
	g_shuttingDown = true;
	StopLocked();
}

void ReleaseProgramPreviewGraphics()
{
	if (g_render) {
		gs_texrender_destroy(g_render);
		g_render = nullptr;
	}
	for (int i = 0; i < 2; ++i) {
		if (g_stages[i]) {
			gs_stagesurface_destroy(g_stages[i]);
			g_stages[i] = nullptr;
		}
		g_staged[i] = false;
	}
	g_next = 0;
}

}
