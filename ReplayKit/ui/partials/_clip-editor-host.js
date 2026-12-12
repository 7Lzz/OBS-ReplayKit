  const trimVeil         = document.getElementById("trim-veil");
  const trimProcessingVeil   = document.getElementById("trim-processing-veil");
  const saveVeil         = document.getElementById("save-veil");
  // the save that is running, or null: the editor cannot be closed or changed while there is one
  let trimSaving = null;
  let editorLoad = null;
  let editorRequest = 0;
  const editorSessionId = crypto.randomUUID();
  let editorSessionRegistered = false, editorSessionRevision = 0;
  let editorSessionWrites = Promise.resolve();
  function editorSessionBody(action, names) {
    return { view:HOME_MODE ? "home" : "clips", id:editorSessionId, revision:++editorSessionRevision, action, names };
  }
  async function sendEditorSession(body, keepalive) {
    const res = await fetch(HELPER + "/editor/session", { method:"POST", cache:"no-store", keepalive:!!keepalive,
      headers:{ "Content-Type":"application/json" }, body:JSON.stringify(body) });
    const data = await res.json().catch(() => ({}));
    if (!res.ok || !data.ok) throw new Error(data.message || RK_M("clips.theEditorClipCouldNotBe"));
  }
  function protectEditorSources(names) {
    const body = editorSessionBody("add", names);
    editorSessionWrites = editorSessionWrites.catch(() => {}).then(async () => {
      if (!editorSessionRegistered) {
        await sendEditorSession({ view:body.view, id:editorSessionId, action:"register" });
        editorSessionRegistered = true;
      }
      await sendEditorSession(body);
    });
    return editorSessionWrites;
  }
  function releaseEditorSources() {
    const body = editorSessionBody("clear");
    editorSessionWrites = editorSessionWrites.catch(() => {}).then(() => editorSessionRegistered ? sendEditorSession(body, true) : undefined);
    editorSessionWrites.catch((err) => showToast(escapeHtml(err.message), "bad", RK_M("common.editor")));
  }
  window.addEventListener("pagehide", () => {
    if (editorSessionRegistered) navigator.sendBeacon(HELPER + "/editor/session", new Blob([JSON.stringify(editorSessionBody("clear"))], { type:"application/json" }));
  });
  // the signal every listener and timer of the editor hangs off, and the style and script tags the loader put in the head
  let editorScope = null;
  let editorNodes = [];
  let editorUsedAt = 0;
  const EDITOR_IDLE_MS = 30000;

  function editorApi() { return window.__replaykitEditorReady ? window.__rkEditorApi : null; }

  function loadEditor() {
    if (editorLoad) return editorLoad;
    editorLoad = fetch(HELPER + "/editor-view", { cache: "no-store" }).then(async (res) => {
      if (!res.ok) throw new Error(RK_M("clips.editorResourcesCouldNotBeLoaded"));
      const doc = new DOMParser().parseFromString(await res.text(), "text/html");
      const editor = doc.getElementById("trim-veil"), saving = doc.getElementById("save-veil");
      if (!editor || !saving || !doc.querySelector("script")) throw new Error(RK_M("clips.editorResourcesAreIncomplete"));
      if (doc.querySelector("script[src]")) throw new Error(RK_M("clips.unexpectedEditorResource"));
      editorScope = new AbortController();
      window.__rkEditorScope = { signal: editorScope.signal };
      trimVeil.replaceChildren(...Array.from(editor.childNodes));
      saveVeil.replaceChildren(...Array.from(saving.childNodes));
      // the icons of the editor come after the ones of the page were filled, so they are filled the same way here
      for (const el of [...trimVeil.querySelectorAll("svg[data-i]"), ...saveVeil.querySelectorAll("svg[data-i]")]) _fillIcon(el);
      for (const node of doc.querySelectorAll("style, script")) {
        const copy = document.createElement(node.localName);
        copy.textContent = node.textContent;
        document.head.appendChild(copy);
        editorNodes.push(copy);
      }
      if (!editorApi()) throw new Error(RK_M("clips.editorInitializationFailed"));
      applyClipHovers(trimVeil);
      applyClipHovers(saveVeil);
      editorUsedAt = Date.now();
    }).catch((err) => {
      // whatever got onto the page is taken off again, so the next edit starts from a clean page
      unloadEditor();
      throw err;
    });
    return editorLoad;
  }

  // the editor is taken off the page whole: its parts let go of their media, the signal takes every listener and timer it hung on the window, the document and the veils, and with its markup, its tags and its globals gone nothing reaches it any more, so the collector frees all of it; the next edit loads it again
  function unloadEditor() {
    if (window.closeColorDialog) window.closeColorDialog(false);
    const api = window.__rkEditorApi;
    try { if (api) api.release(); } catch {}
    if (editorScope) editorScope.abort();
    for (const media of [...trimVeil.querySelectorAll("video, audio"), ...saveVeil.querySelectorAll("video, audio")]) {
      if (!media.getAttribute("src")) continue;
      try { media.pause(); media.removeAttribute("src"); media.load(); } catch {}
    }
    for (const canvas of [...trimVeil.querySelectorAll("canvas"), ...saveVeil.querySelectorAll("canvas")]) { canvas.width = 0; canvas.height = 0; }
    trimVeil.replaceChildren();
    saveVeil.replaceChildren();
    editorNodes.forEach((node) => node.remove());
    editorNodes = [];
    editorScope = null;
    for (const name of ["__rkEditorApi", "__rkEditorScope", "__rkEditorBusy", "RKEditorFx", "RKEditorLanes", "RKEditorTools"]) delete window[name];
    window.__replaykitEditorReady = false;
    editorLoad = null;
  }

  function editorInUse() {
    return !!trimSaving || editorHeldAway || trimVeil.classList.contains("is-open") || trimProcessingVeil.classList.contains("is-open") || saveVeil.classList.contains("is-open");
  }

  // a closed editor that has gone unused for EDITOR_IDLE_MS is unloaded, while the page itself stays
  setInterval(() => {
    if (!editorApi()) return;
    if (editorInUse()) { editorUsedAt = Date.now(); return; }
    if (Date.now() - editorUsedAt >= EDITOR_IDLE_MS) unloadEditor();
  }, 5000);

  // what the quick action menu under the logo offers for this page: the editor while it is open, else the clip folder. the helper keeps the list for the plugin, and it is only sent again when it changed
  const QUICK_VIEW = HOME_MODE ? "home" : "clips";
  let quickSent = "";
  function publishQuickActions() {
    const api = editorApi();
    const editing = !!api && trimVeil.classList.contains("is-open");
    // the clips window of the classic layout follows the title to know whether the editor is open; the native window keeps its own title, so this one is a marker and not a text anyone reads
    if (!window.RKEmbedded) document.title = trimVeil.classList.contains("is-open") || trimProcessingVeil.classList.contains("is-open") ? "rk-status:clips:editor" : "rk-status:clips:page";
    const actions = editing ? api.quickActions() : [{ id:"open-folder", label:RK_M("common.openClipsFolder"), icon:"action/folder-open" }];
    const body = JSON.stringify({ actions });
    if (body === quickSent) return;
    quickSent = body;
    fetch(HELPER + "/quick-actions/state?view=" + QUICK_VIEW, { method:"POST", cache:"no-store", headers:{ "Content-Type":"application/json" }, body }).catch(() => { quickSent = ""; });
  }
  // the sdk opens the editor on a clip the list holds, the way the menu of its card does, and closes it again with an empty name; with show it picks and opens what show names in the editor already open on that clip instead
  window.__rkEditor = function (name, show) {
    if (!name) { closeEditor(); return; }
    if (show) {
      const api = editorApi();
      if (api) api.sdkShow(name, show.select, show.tab);
      return;
    }
    const clip = loadedClips.find((c) => c.name === name);
    if (clip) requestOpenEditor(clip);
  };
  window.__rkOpenSections = function (keys) {
    sdkOpenSections.clear();
    for (const key of Array.isArray(keys) ? keys : []) if (SECTION_KEYS.has(key)) sdkOpenSections.add(key);
    stopActivePreviewForScroll();
    mediaGalleries.forEach(gallery => gallery.paint());
    renderLoadedClips(loadedClips);
    queueVirtualRender(true);
  };
  window.__rkPublishQuickActions = publishQuickActions;
  window.__rkQuickAction = function (id) {
    const api = editorApi();
    if (api && trimVeil.classList.contains("is-open")) { api.quickAction(id); return; }
    if (id === "open-folder") postAction(HELPER + "/open-clip-folder");
    // the deleted history is an action of the plugin in every view, which brings the window to this page and then asks for it here
    else if (id === "deleted-history" && deletedGallery) deletedGallery.open();
  };
  // the editor opening or closing changes the list
  const editorStatusObserver = new MutationObserver(publishQuickActions);
  editorStatusObserver.observe(trimVeil, { attributes:true, attributeFilter:["class"] });
  editorStatusObserver.observe(trimProcessingVeil, { attributes:true, attributeFilter:["class"] });
  publishQuickActions();

  // the ways out of the editor that this page has, whether it is loaded or still on its way
  function closeEditor() {
    const api = editorApi();
    if (api) return api.close();
    cancelEditorLoading();
    return true;
  }

  function cancelEditorLoading() {
    ++editorRequest;
    if (!window.__replaykitEditorReady) {
      setPopupOpen(trimProcessingVeil, false);
      releaseEditorSources();
    }
  }

  // the editor loads behind a placeholder in its own shape: the one kept from the last time it showed, or the first time the one measured from its markup while that is laid out out of sight
  const trimProcessingBonesEl = document.getElementById("trim-processing-bones");
  function drawEditorSkeleton() {
    if (!window.RKSkeleton || !trimProcessingVeil.classList.contains("is-open")) return;
    const map = RKSkeleton.load("editor") ||
      (trimVeil.classList.contains("is-measuring") ? RKSkeleton.measure(trimVeil) : null);
    trimProcessingVeil.classList.toggle("has-bones", RKSkeleton.draw(trimProcessingBonesEl, map));
  }
  let editorShapeTimer = 0;
  // the editor always opens with its side panels shut, so a shape taken while one of them shows is not the editor a later load draws
  const EDITOR_SIDE_PANELS = ".ed-tools:not([hidden]), .editor-side > .editor-card:not([hidden])";
  function rememberEditorShape() {
    clearTimeout(editorShapeTimer);
    if (!window.RKSkeleton || !trimVeil.classList.contains("is-open")) return;
    editorShapeTimer = setTimeout(() => {
      if (!trimVeil.classList.contains("is-open") || trimVeil.querySelector(".modal-veil.is-open") || trimVeil.querySelector(EDITOR_SIDE_PANELS) || saveVeil.classList.contains("is-open") || document.fullscreenElement) return;
      RKSkeleton.save("editor", RKSkeleton.measure(trimVeil));
    }, 1500);
  }
  new MutationObserver(rememberEditorShape).observe(trimVeil, { attributes:true, attributeFilter:["class"] });
  window.addEventListener("resize", rememberEditorShape);
  // give the resize observer of the hidden editor a frame to fit the video before measuring it
  new ResizeObserver(() => requestAnimationFrame(drawEditorSkeleton)).observe(trimProcessingVeil);
  // with no kept shape yet the editor is measured while it loads, and its parts are made as it goes (the video takes its size from the clip, the tool rail comes in after that), so it is measured again at every step the loading screen names
  new MutationObserver(() => {
    if (trimVeil.classList.contains("is-measuring") && window.RKSkeleton && !RKSkeleton.load("editor")) drawEditorSkeleton();
  }).observe(document.getElementById("trim-processing-stage"), { childList:true, characterData:true, subtree:true });

  async function openEditor(clip) {
    if (editorInUse() && !closeEditor()) return;
    const request = ++editorRequest;
    setPopupOpen(trimProcessingVeil, true);
    drawEditorSkeleton();
    document.getElementById("trim-processing-stage").textContent = RK_M("clips.preparingTheEditor");
    try {
      await afterPopupPaint();
      if (request !== editorRequest) return;
      await protectEditorSources([clip.name]);
      if (request !== editorRequest) return;
      await loadEditor();
      if (request !== editorRequest) return;
      const blocked = clipBusyWith(clip.name);
      if (blocked) { closeEditor(); showToast(clipBusyMessage(blocked), "bad", RK_M("common.editor")); return; }
      editorApi().open(clip);
      if (!trimProcessingVeil.classList.contains("has-bones")) drawEditorSkeleton();
    } catch (err) {
      if (request !== editorRequest) return;
      closeEditor();
      showToast(escapeHtml(err.message || RK_M("clips.theEditorCouldNotBeLoaded")), "bad", RK_M("common.editor"));
    }
  }

  document.getElementById("trim-processing-cancel").addEventListener("click", () => {
    if (!window.__replaykitEditorReady) cancelEditorLoading();
  });
  trimProcessingVeil.addEventListener("mousedown", (e) => {
    if (!window.__replaykitEditorReady && e.target === trimProcessingVeil) cancelEditorLoading();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || window.__replaykitEditorReady || !trimProcessingVeil.classList.contains("is-open")) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    cancelEditorLoading();
  }, true);

  // keep client-owned work; accepted helper jobs continue without this page and restore their status when it opens again.
  window.__rkCanUnload = function () {
    if (trimSaving || editorHeldAway || clipStateSaveTimer || favoriteSaving || draftWritesPending) return false;
    if (trimVeil.classList.contains("is-open") || trimProcessingVeil.classList.contains("is-open") || document.querySelector(".modal-veil.is-open")) return false;
    if (compressAllRunning || bulkUploadRunning || bulkUploadQueued.size > 0 || bulkDeleting || duplicateRequests.size) return false;
    if (linkTransitionBusy.size > 0 || inFlightCancels.size > 0 || gifExports.size > 0) return false;
    if (document.querySelector(".name-edit-input")) return false;
    if (window.__rkEditorBusy && window.__rkEditorBusy()) return false;
    return true;
  };

  hydrateClipUiState();
  refreshDrafts();
  mediaGalleries.forEach(gallery => gallery.refresh());
  if (deletedGallery) deletedGallery.refresh();
