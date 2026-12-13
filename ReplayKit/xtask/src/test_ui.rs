// opt-in headless Chrome/Edge UI regression test (`cargo xtask test-ui`):
// serves expanded UI pages with mocked helper endpoints on an ephemeral loopback port,
// verifies zero uncaught JS exceptions across pages, interactive RKCombo dropdown behavior,
// and zero footer text overflow/overlap at 560x260 on installer/updater/uninstaller prompts.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use replaykit_shared::schema_data;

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

const kitRoot = process.argv[2];
const browserPath = process.argv[3];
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
const SCHEMA = JSON.parse(process.env.RK_TEST_UI_SCHEMA || "{}");
const APP_VERSION = SCHEMA.version || "0.0.0";
const RK_SETTING_DEFAULTS = SCHEMA.settingDefaults || {};
const RK_SETTING_LIMITS = SCHEMA.settingLimits || {};
const RK_EDITOR_LIMITS = SCHEMA.editorLimits || {};

function expandGlyphs(markup) {
  return markup.replace(/\{\{glyph(-quoted)?:((?:[a-z0-9-]+\/)?[a-z0-9-]+)\}\}/g, (_, quoted, name) => {
    const file = name.includes("/")
      ? path.join(iconsDir, ...name.split("/")) + ".svg"
      : path.join(iconsDir, "glyph", name + ".svg");
    if (!fs.existsSync(file)) throw new Error("Missing SVG glyph: " + name);
    const svg = fs.readFileSync(file, "utf8");
    const s = svg.indexOf(">");
    const e = svg.lastIndexOf("</svg>");
    if (s < 0 || e <= s) throw new Error("Invalid SVG glyph: " + name);
    const inner = svg.slice(s + 1, e);
    return quoted ? inner.replace(/"/g, '\\"') : inner;
  });
}

function injectDataLimits(html) {
  return html.replace(/data-limit="([A-Za-z0-9_]+)"/g, (full, key) => {
    const range = RK_SETTING_LIMITS[key];
    if (!range || range.min === undefined || range.max === undefined) {
      throw new Error("Unknown data-limit key: " + key);
    }
    return `${full} min="${range.min}" max="${range.max}"`;
  });
}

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

function renderPage(filePath, fragment = false) {
  let html = fs.readFileSync(filePath, "utf8");
  html = expandHtmlIncludes(html);
  html = expandGlyphs(html);
  html = injectDataLimits(html);
  html = html.replace(/__RK_CLIP_APP_VERSION__/g, "test");
  html = html.replace(/\{\{BRAND_ICON\}\}/g, "/obs-icon.svg");
  html = html.replace(/\{\{HERO_ART\}\}/g, "");
  html = html.replace(/\{\{SETUP_STATE\}\}/g, JSON.stringify({ installed: false, cable: false, screenshare: false }));
  html = html.replace(/\{\{UNINSTALL_STATE\}\}/g, JSON.stringify({ mode: "uninstall" }));
  const editorHead = "<script>window.RK_EDITOR_LIMITS = " + JSON.stringify(RK_EDITOR_LIMITS) + ";</script>";
  if (fragment) {
    if (html.includes("<head>")) html = html.replace("<head>", "<head>\n" + editorHead);
    return html;
  }
  const bootstrap = [
    "<script>",
    "window.RK_ICONS = " + JSON.stringify(RK_ICONS) + ";",
    "window.RK_FONTS = " + JSON.stringify(RK_FONTS) + ";",
    "window.RK_LANGUAGES = " + JSON.stringify(RK_LANGUAGES) + ";",
    "window.RK_SETTING_DEFAULTS = " + JSON.stringify(RK_SETTING_DEFAULTS) + ";",
    "window.RK_SETTING_LIMITS = " + JSON.stringify(RK_SETTING_LIMITS) + ";",
    "window.RK_EDITOR_LIMITS = " + JSON.stringify(RK_EDITOR_LIMITS) + ";",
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

function createServer(state) {
  return http.createServer((req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    const pathname = url.pathname;
    if (state && Array.isArray(state.requests)) {
      state.requests.push(pathname);
    }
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
      res.end("window.RK_HELPER_ORIGIN = location.origin;");
      return;
    }
    if (pathname === "/clip-app.js") {
      const raw = fs.readFileSync(path.join(uiPagesDir, "clip-app.js"), "utf8");
      res.writeHead(200, { "Content-Type": "application/javascript; charset=utf-8" });
      res.end(expandGlyphs(expandJsIncludes(raw)));
      return;
    }
    const viewAliases = {
      "/editor-view": ["editor.html", true],
      "/shell-view": ["shell.html", false],
      "/popup-view": ["popup.html", false],
      "/clips-view": ["clips.html", false],
      "/settings-view": ["settings.html", false],
      "/setup-view": ["setup.html", false],
      "/home-view": ["home.html", false],
      "/storage-view": ["storage.html", false],
      "/notifications-view": ["notifications.html", false],
      "/hotkey-menu": ["hotkey-menu.html", false],
      "/account-menu": ["account-menu.html", false],
      "/quick-actions-view": ["quick-actions.html", false],
      "/notification-reader-view": ["notification-reader.html", false],
      "/done-popup-view": ["done-popup.html", false],
    };
    if (Object.hasOwn(viewAliases, pathname)) {
      const [file, frag] = viewAliases[pathname];
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
      res.end(renderPage(path.join(uiPagesDir, file), frag));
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
              { value: "off", label: "Off" },
              { value: "input_overlay", label: "Input Overlay" },
              { value: "bongo_cat", label: "Bongo Cat" },
            ],
            bongoModes: [{ value: "standard", label: "Standard" }],
            codecs: [{ value: "h264", label: "H.264" }],
            encoders: [{ value: "obs_x264", label: "x264" }],
          },
          obsConnected: true,
          version: APP_VERSION,
        });
      case "/controls-state":
        return sendJson({ ok: true, obsConnected: true, sharePreviewEnabled: false, sharePreviewAvailable: true, replayBufferActive: true, recordActive: false });
      case "/clips":
        return sendJson({
          ok: true,
          clips: [
            {
              name: "smoke-clip.mp4",
              size: 1024,
              mtime: 1700000000000,
              duration: 5.0,
              codec: "h264",
              game: "",
              favorite: false,
            },
          ],
          version: "v1",
          total: 1,
          games: [],
        });
      case "/home/summary":
        return sendJson({ ok: true, totalClips: 0, totalBytes: 0, recentCount: 0, obsConnected: true });
      case "/storage/summary":
        return sendJson({ ok: true, state: "ok", usedBytes: 0, limitBytes: 0, usedText: "0 B", limitText: "No limit", clipCount: 0, skipFavorites: true, compressionType: "fast" });
      case "/storage/compress-status":
        return sendJson({ ok: true, started: false, running: false, id: 0 });
      case "/storage/candidates":
      case "/storage/compress-candidates":
        return sendJson({ ok: true, mode: "fast", clips: [], hasMore: false, unchecked: 0 });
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
        return sendJson({
          ok: true,
          screenshots: state && state.mockScreenshots
            ? [{ name: 'smoke<b class="xss-probe">shot</b> & "1".png', size: 1024, mtime: 1700000000000, version: "v1", game: "" }]
            : [],
        });
      case "/screenshots/thumb":
      case "/screenshots/file":
        res.writeHead(200, { "Content-Type": "image/png" });
        res.end(Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=", "base64"));
        return;
      case "/gifs":
        return sendJson({ ok: true, gifs: [] });
      case "/deleted":
        return sendJson({ ok: true, items: [], days: 7 });
      case "/setup/status":
        return sendJson({ ok: true, valid: true, state: "ok" });
      case "/update/check":
        return sendJson({ ok: true, updateAvailable: false, currentVersion: APP_VERSION, latestVersion: APP_VERSION });
      case "/editor-presets":
        return sendJson({ ok: true, subtitle: [], video: [] });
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
  const serverState = { requests: [], mockScreenshots: false };
  const server = createServer(serverState);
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
      "/controls.html",
      "/controls_app.html",
      "/shell.html",
      "/popup.html",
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

    // 1b. Editor fragment boot smoke test inside clips.html
    {
      const errs = await loadPage("/clips.html", 1280, 800);
      if (errs.length) {
        failures.push(`/clips.html (editor boot): ${errs.join("; ")}`);
      } else {
        const edRes = await cdp.evalJs(`(async () => {
          if (typeof window.__rkEditor !== "function") return { ok: false, reason: "__rkEditor missing" };
          window.__rkEditor("smoke-clip.mp4");
          const deadline = Date.now() + 4000;
          while (!window.__replaykitEditorReady && Date.now() < deadline) {
            await new Promise((r) => setTimeout(r, 50));
          }
          const ok = !!window.__replaykitEditorReady && !!window.__rkEditorApi && !!window.RKEditorFx && !!window.RKEditorLanes && !!window.RKEditorTools && !!window.RK_EDITOR_LIMITS;
          try { window.__rkEditor(""); } catch (_) {}
          return {
            ok,
            ready: !!window.__replaykitEditorReady,
            hasApi: !!window.__rkEditorApi,
            hasFx: !!window.RKEditorFx,
            hasLanes: !!window.RKEditorLanes,
            hasTools: !!window.RKEditorTools,
            hasLimits: !!window.RK_EDITOR_LIMITS,
          };
        })()`);
        if (!edRes || !edRes.ok) {
          failures.push(`/editor-view boot failed: ${JSON.stringify(edRes)}`);
        }
        if (pageExceptions.length) {
          failures.push(`/editor-view uncaught JS exception(s):\n  ${pageExceptions.join("\n  ")}`);
        }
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
      if (p === "/update_prompt.html" && process.env.RK_TEST_UI_SKIP_M5 !== "1") {
        const btnInfo = await cdp.evalJs(`(() => {
          const btn = document.getElementById("retryBtn");
          if (!btn) return { ok: false, reason: "retryBtn missing" };
          btn.hidden = false;
          const rootStyle = getComputedStyle(document.documentElement);
          const btnStyle = getComputedStyle(btn);
          const rect = btn.getBoundingClientRect();
          return {
            ok: true,
            height: btnStyle.height,
            buttonHoverVar: rootStyle.getPropertyValue("--button-hover").trim(),
            fieldVar: rootStyle.getPropertyValue("--field").trim(),
            cx: rect.left + rect.width / 2,
            cy: rect.top + rect.height / 2,
          };
        })()`);
        if (!btnInfo || !btnInfo.ok) {
          failures.push(`/update_prompt.html .retry check failed: ${JSON.stringify(btnInfo)}`);
        } else {
          await cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: btnInfo.cx, y: btnInfo.cy });
          await new Promise((r) => setTimeout(r, 200));
          const hoverBg = await cdp.evalJs(`getComputedStyle(document.getElementById("retryBtn")).backgroundColor`);
          const hoverVarUpper = (btnInfo.buttonHoverVar || "").toUpperCase();
          const fieldVarUpper = (btnInfo.fieldVar || "").toUpperCase();
          if (
            btnInfo.height !== "30px" ||
            hoverVarUpper !== "#464B59" ||
            hoverVarUpper === fieldVarUpper ||
            hoverBg !== "rgb(70, 75, 89)"
          ) {
            failures.push(
              `/update_prompt.html .retry style/hover regression: height=${btnInfo.height}, --button-hover=${btnInfo.buttonHoverVar}, --field=${btnInfo.fieldVar}, hoverBg=${hoverBg}`
            );
          }
        }
      }
    }

    // 4. M5 UI regression checks (markdown, shell-nav hotkey guard, screenshots escaping, storage embedded preload)
    if (process.env.RK_TEST_UI_SKIP_M5 !== "1") {
      // 4a. _markdown.html inline code & URL rendering safety
      {
        const errs = await loadPage("/notification-reader.html", 1280, 800);
        if (errs.length) {
          failures.push(`/notification-reader.html (markdown test): ${errs.join("; ")}`);
        } else {
          const mdRes = await cdp.evalJs(`(() => {
            if (!window.RKMarkdown || typeof window.RKMarkdown.render !== "function") {
              return { ok: false, reason: "RKMarkdown missing" };
            }
            const html1 = window.RKMarkdown.render("**bold** and \`**code**\` and \`https://example.com/in-code\`");
            const div1 = document.createElement("div");
            div1.innerHTML = html1;
            const bText = div1.querySelector("b") ? div1.querySelector("b").textContent : "";
            const codeBold = div1.querySelector("code b");
            const codes = Array.from(div1.querySelectorAll("code")).map((el) => el.textContent);
            const codeLink = div1.querySelector("code a");

            const html2 = window.RKMarkdown.render('[docs](https://example.com/docs) "https://example.org/quoted"');
            const div2 = document.createElement("div");
            div2.innerHTML = html2;
            const nestedLinks = div2.querySelectorAll("a a").length;
            const hrefs = Array.from(div2.querySelectorAll("a")).map((a) => a.getAttribute("href") || "");
            const badHref = hrefs.some((h) => h.includes("&quot;") || h.includes('"'));

            return {
              ok: bText === "bold" && !codeBold && !codeLink && codes.includes("**code**") && nestedLinks === 0 && !badHref && hrefs.length === 2,
              bText,
              hasCodeBold: !!codeBold,
              hasCodeLink: !!codeLink,
              codes,
              nestedLinks,
              hrefs,
            };
          })()`);
          if (!mdRes || !mdRes.ok) {
            failures.push(`_markdown.html regression failed: ${JSON.stringify(mdRes)}`);
          }
        }
      }

      // 4b. _shell-nav.html Alt+Arrow suppression when .hotkey-input.is-listening or .key.is-listening is active
      {
        const errs = await loadPage("/home.html?embedded=1", 1280, 800);
        if (errs.length) {
          failures.push(`/home.html?embedded=1 (shell-nav test): ${errs.join("; ")}`);
        } else {
          serverState.requests.length = 0;
          const navRes = await cdp.evalJs(`(() => {
            const probe = (cls, key) => {
              const el = document.createElement("div");
              el.className = cls;
              el.tabIndex = 0;
              document.body.appendChild(el);
              el.focus();
              const ev = new KeyboardEvent("keydown", { key, altKey: true, bubbles: true, cancelable: true });
              window.dispatchEvent(ev);
              el.remove();
              return ev.defaultPrevented;
            };
            const preventedHotkeyInput = probe("hotkey-input is-listening", "ArrowLeft");
            const preventedKeyListening = probe("key is-listening", "ArrowRight");
            document.body.focus();
            const baselineEv = new KeyboardEvent("keydown", { key: "ArrowLeft", altKey: true, bubbles: true, cancelable: true });
            window.dispatchEvent(baselineEv);
            return {
              preventedHotkeyInput,
              preventedKeyListening,
              baselinePrevented: baselineEv.defaultPrevented,
            };
          })()`);
          await new Promise((r) => setTimeout(r, 80));
          const navCalls = serverState.requests.filter((p) => p === "/shell/nav").length;
          if (!navRes || navRes.preventedHotkeyInput || navRes.preventedKeyListening || !navRes.baselinePrevented || navCalls !== 1) {
            failures.push(`_shell-nav.html Alt+Arrow guard failed: ${JSON.stringify(navRes)}, navCalls=${navCalls}`);
          }
        }
      }

      // 4c. _screenshots.html escaping & no undefined delete title
      {
        serverState.mockScreenshots = true;
        try {
          const errs = await loadPage("/clips.html", 1280, 800);
          if (errs.length) {
            failures.push(`/clips.html (screenshots escaping test): ${errs.join("; ")}`);
          } else {
            const ssRes = await cdp.evalJs(`(async () => {
              if (!window.RKScreenshots) return { ok: false, reason: "RKScreenshots missing" };
              const deletePayload = 'Delete <b class="xss-probe">shot</b> "A&B"';
              const copyPayload = 'Copy <i class="xss-probe">img</i> & "ok"';
              window.RK_MESSAGES["clips.deleteScreenshot"] = deletePayload;
              window.RKScreenshots.KINDS.screenshot.copyLabel = copyPayload;
              const grid = document.getElementById("screenshots-grid");
              if (!grid) return { ok: false, reason: "screenshots-grid missing" };
              grid.replaceChildren();
              const gallery = window.RKScreenshots.create({
                kind: "screenshot",
                helper: location.origin,
                formatSize: (n) => n + " B",
                formatAge: () => "now",
                icons: { EDIT: "", TRASH_DUAL: "", MORE: "", CLIPBOARD: "", FOLDER_OPEN: "", TRASH_DELETE: "" },
                resize: () => {},
                flip: (_, fn) => fn(),
                openMenu: () => {},
                closeMenus: () => {},
                relabel: () => {},
                armDelete: () => {},
                resetDeletes: () => {},
                isShiftDelete: () => false,
                hovers: () => {},
                toast: () => {},
                filter: () => true,
                collapsed: () => false,
                notify: () => {},
                changed: () => {},
              });
              gallery.show("screenshots");
              const deadline = Date.now() + 3000;
              let card = null;
              while (Date.now() < deadline) {
                const candidate = Array.from(grid.querySelectorAll(".screenshot-card")).find(
                  (c) => c.querySelector(".action-link-btn .btn-label")?.textContent === copyPayload
                );
                if (candidate) { card = candidate; break; }
                await new Promise((r) => setTimeout(r, 40));
              }
              if (!card) card = grid.querySelector(".screenshot-card");
              if (!card) return { ok: false, reason: "screenshot-card not rendered" };
              const xssCount = card.querySelectorAll(".xss-probe").length;
              const hasUndefined = card.innerHTML.includes("undefined");
              const delBtn = card.querySelector(".title-actions > .delete-btn");
              const delMenu = card.querySelector(".delete-menu-item");
              const copyLabelEl = card.querySelector(".action-link-btn .btn-label");
              const nameEl = card.querySelector(".name");
              const delAria = delBtn ? delBtn.getAttribute("aria-label") : null;
              const delTip = delBtn ? delBtn.dataset.tooltip : null;
              const delDataLabel = delBtn ? delBtn.dataset.deleteLabel : undefined;
              const menuAria = delMenu ? delMenu.getAttribute("aria-label") : null;
              const copyText = copyLabelEl ? copyLabelEl.textContent : null;
              const nameText = nameEl ? nameEl.textContent : null;
              return {
                ok:
                  xssCount === 0 &&
                  !hasUndefined &&
                  delAria === deletePayload &&
                  delTip === deletePayload &&
                  delDataLabel !== "undefined" &&
                  menuAria === deletePayload &&
                  copyText === copyPayload &&
                  nameText === 'smoke<b class="xss-probe">shot</b> & "1"',
                xssCount,
                hasUndefined,
                delAria,
                delTip,
                delDataLabel,
                menuAria,
                copyText,
                nameText,
              };
            })()`);
            if (!ssRes || !ssRes.ok) {
              failures.push(`_screenshots.html escaping/label regression failed: ${JSON.stringify(ssRes)}`);
            }
          }
        } finally {
          serverState.mockScreenshots = false;
        }
      }

      // 4d. storage.html?embedded=1 hidden-preload skips immediate /storage auto-poll at load
      {
        serverState.requests.length = 0;
        const errs = await loadPage("/storage.html?embedded=1", 1280, 800);
        if (errs.length) {
          failures.push(`/storage.html?embedded=1 (preload test): ${errs.join("; ")}`);
        } else {
          const preloadPolls = serverState.requests.filter((p) => p === "/storage" || p.startsWith("/storage/"));
          await cdp.evalJs(`window.__replaykitShowStorage && window.__replaykitShowStorage()`);
          await new Promise((r) => setTimeout(r, 200));
          const shownPolls = serverState.requests.filter((p) => p === "/storage" || p.startsWith("/storage/"));
          if (preloadPolls.length !== 0 || !shownPolls.includes("/storage/summary")) {
            failures.push(
              `storage.html?embedded=1 preload poll regression: preloadPolls=${JSON.stringify(preloadPolls)}, shownPolls=${JSON.stringify(shownPolls)}`
            );
          }
        }
      }
    }

    if (failures.length) {
      console.error("UI regression tests failed:\n- " + failures.join("\n- "));
      process.exitCode = 1;
    } else {
      console.log(`UI tests passed: ${smokePages.length} pages booted cleanly, 2 RKCombo checks, 3 prompt 560x260 footer checks, and M5 regression assertions.`);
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

struct TempRunnerFile(PathBuf);

impl Drop for TempRunnerFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn run(layout: &BuildLayout) -> Result<(), String> {
    let node = find_node().ok_or_else(|| "node.exe is required for `cargo xtask test-ui`.".to_string())?;
    let browser = find_browser().ok_or_else(|| {
        "Chrome or Microsoft Edge is required for `cargo xtask test-ui`.".to_string()
    })?;

    let version = fs::read_to_string(layout.kit_root.join("version.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("version").and_then(serde_json::Value::as_str).map(String::from))
        .unwrap_or_else(|| "0.0.0".to_string());
    let schema_payload = serde_json::json!({
        "version": version,
        "settingDefaults": schema_data::setting_defaults_json("native"),
        "settingLimits": schema_data::setting_limits_json(),
        "editorLimits": schema_data::editor_limits_json(),
    })
    .to_string();

    let runner_path =
        std::env::temp_dir().join(format!("replaykit_test_ui_{}.cjs", std::process::id()));
    fs::write(&runner_path, RUNNER_JS)
        .map_err(|e| format!("Could not write temporary test-ui runner script: {e}"))?;
    let _runner_guard = TempRunnerFile(runner_path.clone());

    let status = Command::new(&node)
        .arg(&runner_path)
        .arg(&layout.kit_root)
        .arg(&browser)
        .env("RK_TEST_UI_SCHEMA", schema_payload)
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
