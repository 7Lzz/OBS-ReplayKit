// opt-in headless Chrome/Edge UI regression test (`cargo xtask test-ui`):
// serves expanded UI pages with mocked helper endpoints on an ephemeral loopback port,
// verifies zero uncaught JS exceptions across pages, interactive RKCombo dropdown behavior,
// and zero footer text overflow/overlap at 560x260 on installer/updater/uninstaller prompts.

use std::path::PathBuf;
use std::process::Command;

use crate::layout::BuildLayout;

fn find_node() -> Option<PathBuf> {
    let out = Command::new("where").arg("node.exe").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

fn find_browser() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

const RUNNER_JS: &str = r##"
const fs = require("fs");
const http = require("http");
const os = require("os");
const path = require("path");
const { spawn } = require("child_process");

const kitRoot = process.argv[1];
const browserPath = process.argv[2];
const uiPagesDir = path.join(kitRoot, "ui", "pages");
const uiPartialsDir = path.join(kitRoot, "ui", "partials");
const uiAssetsDir = path.join(kitRoot, "ui", "assets");
const setupDir = path.join(kitRoot, "apps", "setup");
const iconsDir = path.join(kitRoot, "resources", "icons");
const enMessagesPath = path.join(kitRoot, "resources", "locale", "messages", "en-US.json");

function loadIcons() {
  const map = {};
  if (!fs.existsSync(iconsDir)) return map;
  for (const folder of fs.readdirSync(iconsDir)) {
    const dir = path.join(iconsDir, folder);
    if (!fs.statSync(dir).isDirectory()) continue;
    for (const file of fs.readdirSync(dir)) {
      if (!file.endsWith(".svg")) continue;
      const key = folder + "/" + file.slice(0, -4);
      map[key] = fs.readFileSync(path.join(dir, file), "utf8").trim();
    }
  }
  return map;
}

const RK_ICONS = loadIcons();
const RAW_EN = JSON.parse(fs.readFileSync(enMessagesPath, "utf8"));
const EN_MESSAGES = {};
for (const [k, v] of Object.entries(RAW_EN)) {
  if (v && typeof v === "object" && v.text !== undefined) {
    EN_MESSAGES[k] = v.text;
  } else if (typeof v === "string") {
    EN_MESSAGES[k] = v;
  }
}
const RK_FONTS = ["Inter", "Segoe UI", "Arial", "Consolas"];
const RK_LANGUAGES = [
  { code: "en-US", name: "English", englishName: "English" },
  { code: "ja-JP", name: "日本語", englishName: "Japanese" },
  { code: "es-ES", name: "Español", englishName: "Spanish" },
];
const RK_SETTING_DEFAULTS = {
  recordingPreset: "balanced",
  compressionMode: "auto",
  codecPreference: "auto",
  replaySeconds: 90,
  clipDir: "",
  clipKeybind: { key: "OBS_KEY_F8" },
  recordingKeybind: { key: "OBS_KEY_F9" },
  openClipsKeybind: { key: "OBS_KEY_F7" },
  overlayStyle: "input_overlay",
  bongoMode: "standard",
  overlayFlipH: false,
  overlayOpacity: 100,
  overlayScale: 100,
  overlayRotation: 0,
  overlayHueShift: 0,
  overlayColorMultiply: "#ffffff",
  overlayColorAdd: "#000000",
  overlayPosition: {},
  micDeviceId: "default",
  micVolume: 100,
  micNoiseSuppression: true,
  micInputSensitivity: -50,
  theme: "default",
  themeCustom: null,
  appIcon: "default",
  appIconCustomPath: "",
  appIconRecordingDot: true,
  language: "en-US",
  uiFont: "Segoe UI",
  storageLimitGb: 0,
  storageCompressionType: "fast",
  deletedHistoryDays: 7,
  browserSleepSeconds: 300,
  gifFrameDelay: 3,
  editorSeekStep: 5,
  editorZoomScaling: "smooth",
  cardDateFormat: "date",
  clipAntialiasing: "none",
  clipSoundVolume: 80,
  recordingSoundVolume: 80,
  shareMode: "auto",
  screenshareCaptureMode: "hybrid_auto",
  motionBlurEnabled: false,
  motionBlurStrength: 50,
  clipNotificationEnabled: true,
  recordingNotificationEnabled: true,
  closeToTray: true,
  disableObsCloseWarning: false,
  allowSleepWhileActive: false,
  obsStartupEnabled: false,
  debugLoggingEnabled: false,
  developmentMode: false,
  sdkMode: false,
  logInterfaceEvents: false,
  captureDisplay: "primary",
  recordingBuffer: "disk",
  gameRecognitionEnabled: true,
  share_cover_layout: {
    icon: { x: 0.5, y: 0.42, scale: 1, rotation: 0 },
    text: { x: 0.5, y: 0.65, scale: 1, rotation: 0 },
  },
};
const RK_SETTING_LIMITS = {
  bongoSpeed: { min: 1, max: 10 },
  replaySeconds: { min: 15, max: 300 },
  downscaleHeight: { min: 360, max: 2160 },
  fps: { min: 10, max: 240 },
  micVolume: { min: 0, max: 200 },
  micInputSensitivity: { min: -96, max: 0 },
  desktopAudioVolume: { min: 0, max: 200 },
  discordAudioVolume: { min: 0, max: 200 },
  overlayOpacity: { min: 0, max: 100 },
  overlayScale: { min: 10, max: 300 },
  overlayRotation: { min: -180, max: 180 },
  overlayHueShift: { min: -180, max: 180 },
  clipSoundVolume: { min: 0, max: 100 },
  recordingSoundVolume: { min: 0, max: 100 },
  motionBlurStrength: { min: 0, max: 100 },
  screenshareSwitchDelaySeconds: { min: 0, max: 30 },
  share_cover_sound_volume: { min: 0, max: 100 },
};

function expandHtmlIncludes(html) {
  let out = html;
  for (let pass = 0; pass < 4; pass++) {
    let changed = false;
    out = out.replace(/<!--#include ([a-z][a-z0-9-]{0,40})-->/g, (_, name) => {
      const target = path.join(uiPartialsDir, "_" + name + ".html");
      if (!fs.existsSync(target)) return "";
      changed = true;
      return fs.readFileSync(target, "utf8");
    });
    if (!changed) break;
  }
  return out;
}

function expandJsIncludes(code) {
  return code.replace(/^[ \t]*\/\/#include ([a-z][a-z0-9-]{0,40})[ \t]*\r?$/gm, (_, name) => {
    const target = path.join(uiPartialsDir, "_" + name + ".js");
    return fs.existsSync(target) ? fs.readFileSync(target, "utf8") : "";
  });
}

const I18N_PARTIAL = fs.readFileSync(path.join(uiPartialsDir, "_i18n.html"), "utf8");

function renderPage(filePath) {
  let html = fs.readFileSync(filePath, "utf8");
  html = expandHtmlIncludes(html);
  html = html.replace(/__RK_CLIP_APP_VERSION__/g, "test");
  html = html.replace(/\{\{BRAND_ICON\}\}/g, "/obs-icon.svg");
  html = html.replace(/\{\{HERO_ART\}\}/g, "");
  html = html.replace(/\{\{SETUP_STATE\}\}/g, JSON.stringify({ installed: false, cable: false, screenshare: false }));
  html = html.replace(/\{\{UNINSTALL_STATE\}\}/g, JSON.stringify({ mode: "uninstall" }));
  const bootstrap = [
    "<script>",
    "window.RK_ICONS = " + JSON.stringify(RK_ICONS) + ";",
    "window.RK_FONTS = " + JSON.stringify(RK_FONTS) + ";",
    "window.RK_LANGUAGES = " + JSON.stringify(RK_LANGUAGES) + ";",
    "window.RK_SETTING_DEFAULTS = " + JSON.stringify(RK_SETTING_DEFAULTS) + ";",
    "window.RK_SETTING_LIMITS = " + JSON.stringify(RK_SETTING_LIMITS) + ";",
    "window.RK_MESSAGES = " + JSON.stringify(EN_MESSAGES) + ";",
    "window.RK_LANG = 'en-US';",
    "</script>",
    I18N_PARTIAL,
  ].join("\n");
  if (html.includes("<head>")) {
    html = html.replace("<head>", "<head>\n" + bootstrap);
  } else if (html.includes("</head>")) {
    html = html.replace("</head>", bootstrap + "\n</head>");
  } else {
    html = bootstrap + "\n" + html;
  }
  return html;
}

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".webp": "image/webp",
  ".json": "application/json; charset=utf-8",
};

function createServer() {
  return http.createServer((req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    const pathname = url.pathname;
    const sendJson = (obj, code = 200) => {
      const body = JSON.stringify(obj);
      res.writeHead(code, { "Content-Type": "application/json; charset=utf-8", "Cache-Control": "no-store" });
      res.end(body);
    };

    if (pathname === "/events") {
      res.writeHead(200, { "Content-Type": "text/event-stream; charset=utf-8", "Cache-Control": "no-store" });
      res.write(": connected\n\n");
      req.on("close", () => res.end());
      return;
    }
    if (pathname === "/rk-theme.css" || pathname === "/appearance/theme.css") {
      res.writeHead(200, { "Content-Type": "text/css; charset=utf-8" });
      res.end(":root { --window:#1D1F26; --panel:#272A33; --field:#3C404D; --text:#ffffff; --muted:#969696; --selected:#284CB8; --line:#3C404D; }");
      return;
    }
    if (pathname === "/obs-icon.svg") {
      res.writeHead(200, { "Content-Type": "image/svg+xml" });
      res.end('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="10" fill="#284CB8"/></svg>');
      return;
    }
    if (pathname === "/helper-endpoint.js") {
      res.writeHead(200, { "Content-Type": "application/javascript; charset=utf-8" });
      res.end("window.RK_HELPER = location.origin;");
      return;
    }
    if (pathname === "/clip-app.js") {
      const raw = fs.readFileSync(path.join(uiPagesDir, "clip-app.js"), "utf8");
      res.writeHead(200, { "Content-Type": "application/javascript; charset=utf-8" });
      res.end(expandJsIncludes(raw));
      return;
    }
    if (pathname.startsWith("/locale/messages/")) {
      return sendJson(EN_MESSAGES);
    }
    if (pathname.startsWith("/icons/")) {
      const rel = pathname.slice("/icons/".length).replace(/^\/+/, "");
      const full = path.join(iconsDir, rel);
      if (fs.existsSync(full) && fs.statSync(full).isFile()) {
        res.writeHead(200, { "Content-Type": MIME[path.extname(full)] || "application/octet-stream" });
        res.end(fs.readFileSync(full));
        return;
      }
    }

    // Serve prompt HTML files
    if (pathname === "/setup_installer.html" || pathname === "/uninstall_prompt.html") {
      const full = path.join(setupDir, pathname.slice(1));
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
      res.end(renderPage(full));
      return;
    }
    if (pathname.endsWith(".html")) {
      const candidate = path.join(uiPagesDir, pathname.slice(1));
      if (fs.existsSync(candidate) && fs.statSync(candidate).isFile()) {
        res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
        res.end(renderPage(candidate));
        return;
      }
    }

    // Static UI assets
    const assetCandidate = path.join(uiAssetsDir, pathname.replace(/^\/+/, ""));
    if (fs.existsSync(assetCandidate) && fs.statSync(assetCandidate).isFile()) {
      res.writeHead(200, { "Content-Type": MIME[path.extname(assetCandidate)] || "application/octet-stream" });
      res.end(fs.readFileSync(assetCandidate));
      return;
    }

    // Mocked helper JSON endpoints
    switch (pathname) {
      case "/status":
        return sendJson({ ok: true, jobs: [], streamableSignedIn: false, clipSave: { active: false }, clipFolders: { active: false } });
      case "/settings":
        return sendJson({
          ok: true,
          settings: Object.assign({}, RK_SETTING_DEFAULTS),
          options: {
            recordingPresets: [
              { value: "performance", label: "Performance", blurb: "720p 30fps" },
              { value: "balanced", label: "Balanced", blurb: "1080p 60fps" },
              { value: "quality", label: "Quality", blurb: "Higher quality" },
            ],
            captureDisplays: [{ value: "primary", label: "Primary Display" }],
            recordingBuffers: [{ value: "disk", label: "Disk" }, { value: "memory", label: "Memory" }],
            overlays: [
              { value: "none", label: "None" },
              { value: "input_overlay", label: "Input Overlay" },
              { value: "bongo_cat", label: "Bongo Cat" },
            ],
            bongoModes: [{ value: "standard", label: "Standard" }],
            codecs: [{ value: "auto", label: "Auto" }],
            encoders: [{ value: "auto", label: "Auto" }],
          },
          obsConnected: true,
          version: "1.5.1",
        });
      case "/controls-state":
        return sendJson({ ok: true, obsConnected: true, sharePreviewEnabled: false, sharePreviewAvailable: true, replayBufferActive: true, recordActive: false });
      case "/clips":
        return sendJson({ ok: true, clips: [], version: "v1", total: 0, games: [] });
      case "/home/summary":
        return sendJson({ ok: true, totalClips: 0, totalBytes: 0, recentCount: 0, obsConnected: true });
      case "/storage/summary":
        return sendJson({ ok: true, state: "ok", usedBytes: 0, limitBytes: 0, usedText: "0 B", limitText: "No limit", clipCount: 0, skipFavorites: true, compressionType: "fast" });
      case "/storage/compress-status":
        return sendJson({ ok: true, started: false, running: false, id: 0 });
      case "/storage/candidates":
        return sendJson({ ok: true, clips: [], hasMore: false });
      case "/notifications":
        return sendJson({ ok: true, items: [], unread: 0 });
      case "/me":
        return sendJson({ ok: true, signedIn: false, retentionDays: 2, picture: "" });
      case "/appearance/themes":
        return sendJson({ ok: true, themes: [{ id: "default", label: "Default", seed: { bg: "#1D1F26", panel: "#272A33", field: "#3C404D", text: "#ffffff", accent: "#284CB8", border: "#3C404D", danger: "#e33b57", bar: "#1D1F26", dark: true } }] });
      case "/appearance/icons":
        return sendJson({ ok: true, icons: [{ id: "default", label: "Default", url: "/obs-icon.svg", deletable: false }] });
      case "/mic/devices":
        return sendJson({ ok: true, devices: [{ value: "default", label: "Default" }] });
      case "/screenshots":
        return sendJson({ ok: true, screenshots: [] });
      case "/gifs":
        return sendJson({ ok: true, gifs: [] });
      case "/deleted":
        return sendJson({ ok: true, items: [], days: 7 });
      case "/setup/status":
        return sendJson({ ok: true, valid: true, state: "ok" });
      case "/update/check":
        return sendJson({ ok: true, updateAvailable: false, currentVersion: "1.5.1", latestVersion: "1.5.1" });
      case "/settings/search":
        return sendJson({ ok: true, q: "" });
      case "/page-error":
        return sendJson({ ok: true });
      default:
        return sendJson({ ok: true });
    }
  });
}

async function launchCdp(userDataDir) {
  const proc = spawn(browserPath, [
    "--headless=new",
    "--disable-gpu",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-extensions",
    "--remote-debugging-port=0",
    "--user-data-dir=" + userDataDir,
    "about:blank",
  ], { stdio: ["ignore", "pipe", "pipe"] });

  const wsUrl = await new Promise((resolve, reject) => {
    let stderr = "";
    const timer = setTimeout(() => reject(new Error("Timed out waiting for browser DevTools URL:\n" + stderr)), 15000);
    proc.stderr.on("data", (chunk) => {
      stderr += chunk.toString("utf8");
      const m = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (m) { clearTimeout(timer); resolve(m[1]); }
    });
    proc.on("exit", (code) => {
      clearTimeout(timer);
      reject(new Error("Browser exited early with code " + code + ":\n" + stderr));
    });
  });

  // Fetch the first page target WebSocket
  const parsed = new URL(wsUrl);
  const targets = await new Promise((resolve, reject) => {
    http.get(`http://${parsed.host}/json/list`, (r) => {
      let body = "";
      r.on("data", (d) => body += d);
      r.on("end", () => { try { resolve(JSON.parse(body)); } catch (e) { reject(e); } });
    }).on("error", reject);
  });
  const pageTarget = targets.find((t) => t.type === "page" && t.webSocketDebuggerUrl);
  if (!pageTarget) throw new Error("No page target found in DevTools");

  const ws = new WebSocket(pageTarget.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", (e) => reject(new Error("WebSocket error: " + e.message)), { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  const listeners = new Map();
  ws.addEventListener("message", (ev) => {
    const msg = JSON.parse(ev.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
      else resolve(msg.result);
    } else if (msg.method && listeners.has(msg.method)) {
      for (const fn of listeners.get(msg.method)) fn(msg.params);
    }
  });

  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const on = (method, fn) => {
    if (!listeners.has(method)) listeners.set(method, []);
    listeners.get(method).push(fn);
  };
  const evalJs = async (expression) => {
    const r = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) {
      throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text || "Eval error");
    }
    return r.result ? r.result.value : undefined;
  };

  await send("Page.enable");
  await send("Runtime.enable");

  return { proc, ws, send, on, evalJs };
}

async function main() {
  const server = createServer();
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  const origin = `http://127.0.0.1:${port}`;
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "rk-test-ui-"));

  let cdp = null;
  const failures = [];
  try {
    cdp = await launchCdp(userDataDir);
    let pageExceptions = [];
    cdp.on("Runtime.exceptionThrown", (params) => {
      const details = params.exceptionDetails || {};
      const desc = details.exception?.description || details.text || "Unknown JS exception";
      pageExceptions.push(desc);
    });

    async function loadPage(urlPath, width, height) {
      pageExceptions = [];
      await cdp.send("Emulation.setDeviceMetricsOverride", {
        width, height, deviceScaleFactor: 1, mobile: false,
      });
      let loadedResolve;
      const loaded = new Promise((r) => { loadedResolve = r; });
      const onceLoad = () => { if (loadedResolve) { const fn = loadedResolve; loadedResolve = null; fn(); } };
      cdp.on("Page.loadEventFired", onceLoad);
      await cdp.send("Page.navigate", { url: origin + urlPath });
      await Promise.race([loaded, new Promise((r) => setTimeout(r, 4000))]);
      await new Promise((r) => setTimeout(r, 250));
      return pageExceptions.slice();
    }

    // 1. Boot smoke test across UI pages
    const smokePages = [
      "/settings.html",
      "/setup.html",
      "/storage.html",
      "/clips.html",
      "/home.html",
      "/controls_app.html",
      "/notifications.html",
      "/hotkey-menu.html",
      "/account-menu.html",
      "/done-popup.html",
      "/notification-reader.html",
      "/quick-actions.html",
    ];
    for (const p of smokePages) {
      const errs = await loadPage(p, 1280, 800);
      if (errs.length) {
        failures.push(`${p}: uncaught JS exception(s):\n  ${errs.join("\n  ")}`);
      }
    }

    // 2. Interactive RKCombo test on settings.html and setup.html
    for (const comboTest of [
      { page: "/settings.html", selector: "#storageCompressionType" },
      { page: "/setup.html", selector: "#language" },
    ]) {
      const errs = await loadPage(comboTest.page, 1280, 800);
      if (errs.length) {
        failures.push(`${comboTest.page} (combo test): ${errs.join("; ")}`);
        continue;
      }
      const res = await cdp.evalJs(`(() => {
        const combo = document.querySelector(${JSON.stringify(comboTest.selector)});
        if (!combo) return { ok: false, reason: "combo element missing" };
        const ctl = window.RKCombo && RKCombo.get(combo);
        if (!ctl) return { ok: false, reason: "combo not bound via RKCombo" };
        const before = ctl.value;
        combo.querySelector(".combo-button").click();
        const opened = combo.classList.contains("is-open");
        const options = Array.from(combo.querySelectorAll(".combo-option:not(.is-disabled)"));
        if (!opened || options.length < 2) return { ok: false, reason: "opened=" + opened + " options=" + options.length };
        const target = options.find((o) => o.dataset.value !== before) || options[1];
        target.click();
        const closedAfter = !combo.classList.contains("is-open");
        const after = ctl.value;
        return { ok: opened && closedAfter && after === target.dataset.value, opened, closedAfter, before, after };
      })()`);
      if (!res || !res.ok) {
        failures.push(`${comboTest.page} ${comboTest.selector} RKCombo check failed: ${JSON.stringify(res)}`);
      }
    }

    // 3. 560x260 footer overflow/overlap regression check on update/setup/uninstall prompts
    const longStatus = "Downloading ReplayKit update package and verifying cryptographic checksums across a deliberately very long status message that must shrink and truncate cleanly without touching the brand";
    const promptPages = [
      "/update_prompt.html",
      "/setup_installer.html",
      "/uninstall_prompt.html",
    ];
    for (const p of promptPages) {
      const errs = await loadPage(p, 560, 260);
      if (errs.length) {
        failures.push(`${p} (560x260): uncaught JS exception(s): ${errs.join("; ")}`);
        continue;
      }
      const rectCheck = await cdp.evalJs(`(() => {
        const line = document.getElementById("statLine");
        const detail = document.getElementById("statDetail");
        if (line) line.textContent = ${JSON.stringify(longStatus)};
        if (detail) detail.textContent = "12.4 MB / 24.8 MB — 4.2 MB/s";
        if (typeof window.dispatchEvent === "function") window.dispatchEvent(new Event("resize"));
        const foot = document.querySelector(".foot").getBoundingClientRect();
        const brand = document.querySelector(".brand").getBoundingClientRect();
        const stat = document.querySelector(".stat").getBoundingClientRect();
        const lineRect = line.getBoundingClientRect();
        return {
          footLeft: foot.left, footRight: foot.right,
          brandLeft: brand.left, brandRight: brand.right,
          statLeft: stat.left, statRight: stat.right,
          lineLeft: lineRect.left, lineRight: lineRect.right,
          overlapBrand: lineRect.left < brand.right - 0.5 || stat.left < brand.right - 0.5,
          overflowRight: lineRect.right > foot.right + 1 || stat.right > foot.right + 1,
          pushedLeft: brand.left < -0.5,
        };
      })()`);
      if (!rectCheck || rectCheck.overlapBrand || rectCheck.overflowRight || rectCheck.pushedLeft) {
        failures.push(`${p} (560x260) footer layout regression: ${JSON.stringify(rectCheck)}`);
      }
    }

    if (failures.length) {
      console.error("UI regression tests failed:\n- " + failures.join("\n- "));
      process.exitCode = 1;
    } else {
      console.log(`UI tests passed: ${smokePages.length} pages booted cleanly, 2 RKCombo checks, 3 prompt 560x260 footer checks.`);
    }
  } finally {
    if (cdp) {
      try { cdp.ws.close(); } catch (_) {}
      try { cdp.proc.kill(); } catch (_) {}
    }
    server.close();
    try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch (_) {}
  }
}

main().catch((err) => {
  console.error(err && err.stack ? err.stack : String(err));
  process.exit(1);
});
"##;

pub fn run(layout: &BuildLayout) -> Result<(), String> {
    let node = find_node().ok_or_else(|| "node.exe is required for `cargo xtask test-ui`.".to_string())?;
    let browser = find_browser().ok_or_else(|| {
        "Chrome or Microsoft Edge is required for `cargo xtask test-ui`.".to_string()
    })?;

    let status = Command::new(&node)
        .args(["-e", RUNNER_JS])
        .arg(&layout.kit_root)
        .arg(&browser)
        .status()
        .map_err(|e| format!("Could not launch node for test-ui: {e}"))?;

    if !status.success() {
        return Err("Headless UI regression tests failed.".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Stdio;

    #[test]
    fn runner_js_parses_when_node_is_installed() {
        let Some(node) = find_node() else {
            return;
        };
        let mut child = Command::new(node)
            .args([
                "-e",
                "const fs=require('fs'),vm=require('vm');new vm.Script(fs.readFileSync(0,'utf8'));",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn node");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(RUNNER_JS.as_bytes())
            .unwrap();
        let out = child.wait_with_output().expect("wait node");
        assert!(
            out.status.success(),
            "RUNNER_JS syntax error: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
