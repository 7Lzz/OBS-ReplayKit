  // "clip too big -> compress temp copy and upload" flow. when /upload returns toobig=true (helper rejected becuase the clip exceeds the current auth states size cap), we surface a confirmation modal. accepting posts /compress to the helper, which creates a temp compressed mp4, uploads that temp file, and records the streamable link against the original clip name.
  const compressVeil   = document.getElementById("compress-veil");
  const compressBody   = document.getElementById("compress-body");
  const compressGo     = document.getElementById("compress-go");
  const compressCancel = document.getElementById("compress-cancel");

  let pendingCompressFile = null;

  function openCompressModal(filename, sizeMb, capMb) {
    pendingCompressFile = filename;
    compressBody.innerHTML =
      "<p>" + RK_MH("clips.fileIsSizeMbWhichIs", { file: '<code translate="no">' + escapeHtml(filename) + "</code>", size: sizeMb, cap: capMb }) + "</p>" +
      "<p data-i18n='clips.createATemporaryCompressedCopyAnd'></p>";
    setPopupOpen(compressVeil, true);
  }
  function closeCompressModal() {
    setPopupOpen(compressVeil, false);
    pendingCompressFile = null;
  }

  compressCancel.addEventListener("click", closeCompressModal);
  compressVeil.addEventListener("mousedown", (e) => {
    if (e.target === compressVeil) closeCompressModal();
  });
  compressVeil.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { e.preventDefault(); closeCompressModal(); }
  });

  compressGo.addEventListener("click", async () => {
    if (!pendingCompressFile) { closeCompressModal(); return; }
    const file = pendingCompressFile;
    closeCompressModal();
    try {
      await afterPopupPaint();
      const res = await fetch(HELPER + "/compress?file=" + encodeURIComponent(file)
                              + "&t=" + Date.now(),
                              { method: "POST", cache: "no-store" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok || !data.ok) {
        throw new Error(data.message || ("HTTP " + res.status));
      }
      cancelledUploads.delete(file);
      markLocalState(file, "compressing");
      anyUploading = true;
      scheduleNextPoll(POLL_FAST_MS);
      rerenderCard(file);
      showToast(RK_M("clips.compressingTempCopyForName", { name: '<span translate="no">' + escapeHtml(file) + "</span>" }), "info");
      scheduleToastHide(3500);
    } catch (e) {
      showToast(RK_M("clips.couldnTStartCompressionError", { error: escapeHtml(e.message || e) }));
      scheduleToastHide(TOAST_ERROR_MS);
    }
  });

  // the mode picker starts a compression that replaces the clip only when the output is smaller.
  const compressModeVeil     = document.getElementById("compress-mode-veil");
  const compressModeModal    = document.getElementById("compress-mode-modal");
  const compressModeCancel   = document.getElementById("compress-mode-cancel");
  const compressModeClipName = document.getElementById("compress-mode-clip-name");
  const compressModeCards    = compressModeVeil.querySelectorAll(".compress-mode-card");

  // optional resolution reduction folded into compress-overwrite. state lives in localStorage -- its a clips-window setting, not a ReplayKit setting.
  const compressDsRow      = document.getElementById("compress-downsample-row");
  const compressDsToggle   = document.getElementById("compress-downsample-toggle");
  const compressDsDetail   = document.getElementById("compress-downsample-detail");
  const compressDsSelect   = RKCombo.bind(document.getElementById("compress-downsample-select"), writeCompressDsPrefs);
  const COMPRESS_DS_ON_KEY = "replaykit_compress_downsample_on";
  const COMPRESS_DS_H_KEY  = "replaykit_compress_downsample_height";
  // common share/export heights; the modal only offers the ones below the clips own height.
  const COMPRESS_DS_LADDER = [1440, 1080, 900, 720, 540, 480, 360];

  function readCompressDsPrefs() {
    let on = false, height = 0;
    try { on = localStorage.getItem(COMPRESS_DS_ON_KEY) === "1"; } catch (_) {}
    try { height = parseInt(localStorage.getItem(COMPRESS_DS_H_KEY) || "0", 10) || 0; } catch (_) {}
    return { on, height };
  }
  function writeCompressDsPrefs() {
    try { localStorage.setItem(COMPRESS_DS_ON_KEY, compressDsToggle.checked ? "1" : "0"); } catch (_) {}
    try { localStorage.setItem(COMPRESS_DS_H_KEY, compressDsSelect.value || "0"); } catch (_) {}
  }
  function syncCompressDsDetail() {
    compressDsDetail.hidden = !compressDsToggle.checked || compressDsRow.hidden;
    if (compressDsDetail.hidden) compressDsSelect.close();
  }
  // fills the dropdown from the clips own resolution. returns false (and the caller hides the whole section) when the resolution is unknown or already at/below the smallest rung.
  function buildCompressDsOptions(srcW, srcH) {
    const heights = COMPRESS_DS_LADDER.filter((h) => h < srcH);
    compressDsSelect.setOptions(heights.map((h) => {
      const w = srcW && srcH ? Math.round((srcW * h / srcH) / 2) * 2 : 0;
      return { value:String(h), label:w ? RK_M("clips.widthHeight", { width: w, height: h }) : RK_M("clips.heightP", { height: h }) };
    }));
    if (!heights.length) return false;
    return true;
  }
  function currentCompressScaleHeight() {
    if (compressDsRow.hidden || !compressDsToggle.checked) return 0;
    const h = parseInt(compressDsSelect.value || "0", 10);
    return h > 0 ? h : 0;
  }

  let pendingCompressOverwriteFile = null;

  // apply the compress-history rules to the modal: clip already at slow -> lock the modal entirely, show the "already at max compression" banner, no cards clickable. clip already at fast -> fast card disabled, smaller still availible (fast -> slow upgrade path). unmarked -> both cards availible (defualt). the rules are also enforced server-side; this is the ux layer so the user never has to click into an error to discover them.
  function applyCompressModeRules(existingMode) {
    compressModeModal.classList.remove("is-locked");
    compressModeCards.forEach(function (card) {
      card.classList.remove("is-disabled");
      card.removeAttribute("aria-disabled");
    });
    if (existingMode === "slow") {
      compressModeModal.classList.add("is-locked");
      compressModeCards.forEach(function (card) {
        card.classList.add("is-disabled");
        card.setAttribute("aria-disabled", "true");
      });
      return "locked";
    }
    if (existingMode === "fast") {
      compressModeCards.forEach(function (card) {
        if (card.dataset.mode === "fast") {
          card.classList.add("is-disabled");
          card.setAttribute("aria-disabled", "true");
        }
      });
      return "fast-disabled";
    }
    return "open";
  }

  function openCompressModePicker(filename) {
    pendingCompressOverwriteFile = filename;
    compressModeClipName.textContent = filename || "";
    compressModeClipName.title = filename || "";

    // look up the clips hidden compress marker (mirrored by the helper from the mp4s comment atom). cards / banner are tuned accordingly before the modal becomes visible.
    let existingMode = "";
    const clip = filename ? lastClipsByName.get(filename) : null;
    if (clip && (clip.cmp_mode === "fast" || clip.cmp_mode === "slow")) {
      existingMode = clip.cmp_mode;
    }
    const result = applyCompressModeRules(existingMode);

    // downsample section: build the ladder from this clips own resolution; hide the whole option if we dont know it (unindexed) or its already at/below the smallest rung.
    const srcW = clip && clip.width > 0 ? clip.width : 0;
    const srcH = clip && clip.height > 0 ? clip.height : 0;
    const dsAvailable = srcH > 0 && buildCompressDsOptions(srcW, srcH);
    compressDsRow.hidden = !dsAvailable;
    if (dsAvailable) {
      const prefs = readCompressDsPrefs();
      compressDsToggle.checked = prefs.on;
      const opts = Array.from(compressDsSelect.options).map((o) => o.value);
      if (prefs.height && opts.includes(String(prefs.height))) compressDsSelect.value = String(prefs.height);
      else compressDsSelect.value = opts.includes("1080") ? "1080" : opts[0];
    }
    syncCompressDsDetail();

    setPopupOpen(compressModeVeil, true);
    // focus the first enabled card so enter commits to a valid option and the user can navigate with arrow keys / tab. if everything is locked, focus cancel.
    if (result === "locked") {
      try { compressModeCancel.focus(); } catch (_) {}
      return;
    }
    const firstEnabled = compressModeVeil.querySelector(".compress-mode-card:not(.is-disabled)");
    if (firstEnabled) { try { firstEnabled.focus(); } catch (_) {} }
  }
  function closeCompressModePicker() {
    compressDsSelect.close();
    setPopupOpen(compressModeVeil, false);
    pendingCompressOverwriteFile = null;
  }

  function markOverwriteCompressionPending(name) {
    if (!name) return;
    cancelledUploads.delete(name);
    progressVisuals.delete(name);
    pendingCompressStarts.add(name);
    markLocalState(name, "compressing");
    anyUploading = true;
    rerenderCard(name);
  }

  function clearPendingCompression(name) {
    if (!name || !pendingCompressStarts.delete(name)) return;
    localState.delete(name);
    optimisticStates.delete(name);
    progressVisuals.delete(name);
    anyUploading = localState.size > 0;
    rerenderCard(name);
  }

  function markOverwriteCompressionStarted(name, requestId) {
    const wasPending = pendingCompressStarts.delete(name);
    cancelledUploads.delete(name);
    // keep the existing progressVisuals entry when transitioning from the predictive bar so there is no snap/flicker
    if (!wasPending) progressVisuals.delete(name);
    markLocalState(name, "compressing", requestId);
    anyUploading = true;
    scheduleNextPoll(POLL_UPLOAD_MS);
    rerenderCard(name);
  }

  // centralised so we dont drift between the modal cards and any other caller that might want to start an overwrite-compress. the server enforces the same compress-history rules as the modal; alreadycompressed comes back as 409 with a message we surface verbatim so the user sees the same wording either way.
  async function startCompressOverwrite(file, mode, scaleHeight, fromPendingClick) {
    if (!file) return;
    scaleHeight = scaleHeight > 0 ? scaleHeight : 0;
    if (fromPendingClick && (cancelledUploads.has(file) || !pendingCompressStarts.has(file))) {
      clearPendingCompression(file);
      return;
    }
    if (!pendingCompressStarts.has(file)) markOverwriteCompressionPending(file);
    const priorCancel = inFlightCancels.get(file);
    if (priorCancel) { try { await priorCancel; } catch {} }
    if (cancelledUploads.has(file)) {
      clearPendingCompression(file);
      return;
    }
    try {
      const res = await fetch(HELPER + "/compress-overwrite?file=" + encodeURIComponent(file)
                              + "&mode=" + encodeURIComponent(mode)
                              + (scaleHeight > 0 ? "&scaleHeight=" + scaleHeight : "")
                              + "&t=" + Date.now(),
                              { method: "POST", cache: "no-store" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok || !data.ok) {
        clearPendingCompression(file);
        if (cancelledUploads.has(file)) return;
        if (data && data.alreadyCompressed) {
          showToast(escapeHtml(data.message || RK_M("clips.alreadyCompressed")), "info");
          scheduleToastHide(4000);
          return;
        }
        throw new Error(data.message || ("HTTP " + res.status));
      }
      // if the user clicked cancel while /compress-overwrite was still probing, kill the newly created job instead of reviving the card
      if (cancelledUploads.has(file)) {
        pendingCompressStarts.delete(file);
        await cancelActiveUpload(file, data.requestId || "", true);
        return;
      }
      markOverwriteCompressionStarted(file, data.requestId);
      let label = mode === "fast" ? RK_M("clips.compressingFast") : RK_M("clips.compressingSmaller");
      if (scaleHeight > 0) label = RK_M("clips.labelHeightP", { label, height: scaleHeight });
      showToast(RK_M("clips.labelName", { label, name: '<span translate="no">' + escapeHtml(file) + "</span>" }), "info");
      scheduleToastHide(3000);
    } catch (err) {
      clearPendingCompression(file);
      if (cancelledUploads.has(file)) return;
      showToast(RK_M("clips.couldnTStartCompressError", { error: escapeHtml(err.message || err) }));
      scheduleToastHide(TOAST_ERROR_MS);
    }
  }

  compressModeCards.forEach((card) => {
    card.addEventListener("click", async () => {
      // defensive: css pointer-events:none already blocks the click for .is-disabled cards, but if a future tweak loosens that css we still want the rule enforced here. disabled cards simply do nothing instead of opening a confusing error.
      if (card.classList.contains("is-disabled")) return;
      const file = pendingCompressOverwriteFile;
      const mode = card.dataset.mode || "smaller";
      const scaleHeight = currentCompressScaleHeight();
      closeCompressModePicker();
      // show the progress bar on the card immediately before the modal close paint and backend probe finish
      markOverwriteCompressionPending(file);
      await afterPopupPaint();
      startCompressOverwrite(file, mode, scaleHeight, true);
    });
  });
  compressDsToggle.addEventListener("change", () => { syncCompressDsDetail(); writeCompressDsPrefs(); });
  compressModeCancel.addEventListener("click", closeCompressModePicker);
  compressModeVeil.addEventListener("mousedown", (e) => {
    if (e.target === compressModeVeil) closeCompressModePicker();
  });
  compressModeVeil.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { e.preventDefault(); closeCompressModePicker(); }
  });

  // compress all: bulk fast-compress of every clip that isnt already marked. client-side queue with busy-retry so the servers concurrency limiter (steady-state + cpu-gated burst) does the actual scheduling without us having to mirror its state. fast mode only -- bulk compress on smaller would take hours on a typical folder; users who want max compression on a specific clip still have the per-card 3-dot menu.
  const clipFolderBtn = document.getElementById("clip-folder-btn");
  if (clipFolderBtn) clipFolderBtn.addEventListener("click", () => {
    postAction(HELPER + (activeFilter === "screenshots" ? "/open-screenshot-folder" : activeFilter === "gifs" ? "/open-gif-folder" : "/open-clip-folder"));
  });

  const compressAllBtn        = document.getElementById("compress-all-btn");
  const compressAllLabelEl    = document.getElementById("compress-all-label");
  const compressAllVeil       = document.getElementById("compress-all-veil");
  const compressAllBody       = document.getElementById("compress-all-body");
  const compressAllGo         = document.getElementById("compress-all-go");
  const compressAllCancel     = document.getElementById("compress-all-cancel");
  const bulkUploadBtn         = document.getElementById("bulk-upload");
  const bulkUploadStopBtn     = document.getElementById("bulk-upload-stop");
  const bulkCompressBtn       = document.getElementById("bulk-compress");
  const bulkDeleteBtn         = document.getElementById("bulk-delete");
  const bulkClearBtn          = document.getElementById("bulk-clear");

  // mutated by the queue runner. when true, the button label flips to "stop (x/y)" and clicking it stops scheduling new jobs. in-flight ffmpeg encodes continue -- we dont kill them mid-run becuase the servers atomic-replace is what makes that safe.
  let compressAllRunning = false;
  let compressAllAbort   = false;
  let pendingBulkCompressQueue = null;

  function compressAllCandidates() {
    // walk the full known clips list. skip anything already marked fast or slow (the rules say re-fast is a no-op, and slow is already maximally compressed), and anything currently mid-job so we dont pile on top of a manual operation.
    const list = [];
    for (const clip of allClips) {
      if (!clip || !clip.name) continue;
      if (clip.cmp_mode === "fast" || clip.cmp_mode === "slow") continue;
      const st = localState.get(clip.name);
      if (st === "compressing" || st === "uploading") continue;
      list.push(clip.name);
    }
    return list;
  }

  function selectedCompressCandidates() {
    return Array.from(selectedClipNames).filter((name) => {
      const clip = lastClipsByName.get(name) || loadedClips.find((item) => item && item.name === name);
      if (!clip || clip.cmp_mode === "fast" || clip.cmp_mode === "slow") return false;
      const state = localState.get(name);
      return state !== "compressing" && state !== "uploading";
    });
  }

  function selectedUploadCandidates() {
    return Array.from(selectedClipNames).filter((name) => {
      const clip = lastClipsByName.get(name) || loadedClips.find((item) => item && item.name === name);
      if (!clip || clip.streamable_url) return false;
      const state = localState.get(name);
      return state !== "compressing" && state !== "uploading";
    });
  }

  let bulkUploadRunning = false;
  let bulkUploadAbort = false;

  // single source of truth for BOTH the upload icon (#bulk-upload) and the "Stop uploads" text button. stop mode = scheduling (bulkUploadRunning) OR clips this batch handed to the helper are still uploading (bulkUploadInFlight). in stop mode both buttons stay live so either one cancels the whole batch; outside it the icon is the normal Upload trigger. verbose form for the icons floating tooltip (no width limit).
  function bulkStopLabel() {
    if (bulkUploadAbort) return RK_M("common.stopping");
    const up = bulkUploadInFlight.size;
    const queued = bulkUploadQueued.size;
    if (bulkUploadRunning || queued > 0) {
      return queued > 0
        ? RK_M("clips.stopUploadingUploadingQueuedQueued", { uploading: up, queued })
        : RK_M("clips.stopUploadsCount", { count: up });
    }
    return up === 1 ? RK_M("clips.cancel1Upload") : RK_M("clips.cancelCountUploads", { count: up });
  }
  // terse form for the #bulk-upload-stop text button, which shares the toolbar row with Clear + Sort.
  function bulkStopLabelShort() {
    if (bulkUploadAbort) return RK_M("common.stopping");
    const up = bulkUploadInFlight.size;
    const queued = bulkUploadQueued.size;
    if (queued > 0) return RK_M("clips.stopCountQueued", { count: queued });
    if (bulkUploadRunning) return RK_M("clips.stopUploads");
    return up === 1 ? RK_M("clips.cancel1Upload") : RK_M("clips.cancelCountUploads", { count: up });
  }
  function syncBulkUploadButtons() {
    const stopMode = bulkUploadRunning || bulkUploadInFlight.size > 0;
    if (bulkUploadStopBtn) {
      bulkUploadStopBtn.hidden = !stopMode;
      if (stopMode) {
        bulkUploadStopBtn.disabled = bulkUploadAbort;
        bulkUploadStopBtn.textContent = bulkStopLabelShort();
      }
    }
    if (!bulkUploadBtn) return;
    bulkUploadBtn.classList.toggle("is-running", stopMode);
    let tip, aria;
    if (stopMode) {
      bulkUploadBtn.disabled = bulkUploadAbort;
      tip = bulkStopLabel();
      aria = tip;
    } else {
      const uploadable = selectedUploadCandidates().length;
      bulkUploadBtn.disabled = selectedClipNames.size > 0 && uploadable === 0;
      tip = uploadable ? RK_M("clips.upload") : RK_M("clips.noSelectedClipsNeedUploading");
      aria = uploadable ? RK_M("clips.uploadSelectedClips") : tip;
    }
    bulkUploadBtn.dataset.tooltip = tip;
    bulkUploadBtn.setAttribute("aria-label", aria);
  }

  // thin wrapper kept for the existing runSelectedUploads call sites -- defers to the shared sync.
  function updateBulkUploadButton() {
    syncBulkUploadButtons();
  }

  // abort scheduling + cancel every upload this batch already handed to the helper (quiet, one summary toast). shared by the icon (in stop mode) and the text button.
  function stopBulkUploads() {
    if (!bulkUploadRunning && bulkUploadInFlight.size === 0) return;
    bulkUploadAbort = true;
    syncBulkUploadButtons();
    const inflight = Array.from(bulkUploadInFlight);
    bulkUploadInFlight.clear();
    inflight.forEach((name) => {
      // pass the requestId so the helper matches the job directly rather than by clip name.
      const job = lastUploadJobsByName.get(name);
      const pend = pendingLinkCreations.get(name);
      cancelActiveUpload(name, (job && job.requestId) || (pend && pend.requestId) || "", true);
    });
    if (inflight.length) {
      showToast(inflight.length === 1 ? RK_M("clips.cancelled1Upload") : RK_M("clips.cancelledCountUploads", { count: inflight.length }), "info");
      scheduleToastHide(2500);
    }
    if (!bulkUploadRunning) bulkUploadAbort = false;
    syncBulkUploadButtons();
  }

  // drains the bulk upload selection through the helpers concurrency limiter one accepted job at a time. the helper only runs MAX_CONCURRENT_VIDEO_JOBS at once and returns busy=true past that, so rather than firing every /upload back to back and marking the rejected ones failed, we keep each clip on its card as "Queued" and retry it until a slot frees -- a clip only counts as failed on a real error. bulkUploadAbort (the button doubles as Stop) halts scheduling; clips already handed to the helper keep going and can be cancelled from their own card.
  async function runSelectedUploads(names) {
    if (bulkUploadRunning) return;
    const list = names.slice();
    const total = list.length;
    let started = 0;
    let done = 0;
    const failed = [];

    bulkUploadRunning = true;
    bulkUploadAbort = false;
    bulkUploadQueued.clear();
    // lock selection-clear for the run, same as deleteSelectedClips -- clearing hides the whole bulk bar and with it the Stop button.
    if (bulkClearBtn) bulkClearBtn.disabled = true;
    // show every clip as queued up front so the selection visibly becomes a pipeline instead of a stall.
    for (const name of list) {
      cancelledUploads.delete(name);
      bulkUploadQueued.add(name);
      if (!hasPendingLinkCreation(name)) pendingLinkCreations.set(name, { requestId: "", startedAt: Date.now() });
      markLocalState(name, "uploading");
      rerenderCard(name);
    }
    anyUploading = true;
    updateBulkUploadButton("running", done, total);

    let aborted = false;
    try {
      for (const name of list) {
        if (bulkUploadAbort) break;
        done++;
        // cancelled from its own card while waiting, or linked in the meantime -- nothing to hand off.
        if (!bulkUploadQueued.has(name)) { updateBulkUploadButton("running", done, total); continue; }
        const clip = lastClipsByName.get(name);
        if (clip && clip.streamable_url) {
          bulkUploadQueued.delete(name);
          pendingLinkCreations.delete(name);
          localState.delete(name);
          updateBulkUploadButton("running", done, total);
          continue;
        }

        const pending = pendingLinkCreations.get(name) || { requestId: "", startedAt: Date.now() };
        pendingLinkCreations.set(name, pending);
        let handedOff = false;
        let attempts = 0;
        while (!handedOff && !bulkUploadAbort && bulkUploadQueued.has(name)) {
          try {
            const upload = await triggerUpload(name, true);
            pending.requestId = String((upload && upload.requestId) || "");
            if (bulkUploadAbort || cancelledUploads.has(name) || !bulkUploadQueued.has(name)) {
              await cancelActiveUpload(name, pending.requestId, true);
              break;
            }
            started++;
            handedOff = true;
            bulkUploadInFlight.add(name);
          } catch (e) {
            if (e && e.busy) {
              // at the cap -- hold the card and back off before retrying this same clip.
              attempts++;
              await new Promise((r) => setTimeout(r, Math.min(4000, 700 + attempts * 300)));
            } else {
              pendingLinkCreations.delete(name);
              localState.delete(name);
              failed.push(name);
              handedOff = true;
            }
          }
        }
        bulkUploadQueued.delete(name);
        if (!handedOff) {
          // fell out on abort/cancel before the helper took it -- roll the card back to Create Link.
          pendingLinkCreations.delete(name);
          localState.delete(name);
        }
        rerenderCard(name);
        updateBulkUploadButton("running", done, total);
      }

      aborted = bulkUploadAbort;
      if (aborted) {
        // clips still only queued (never handed to the helper) go back to Create Link.
        for (const name of Array.from(bulkUploadQueued)) {
          pendingLinkCreations.delete(name);
          localState.delete(name);
          rerenderCard(name);
        }
        // and cancel anything that slipped through to the helper between the Stop click and the loop breaking (the click handler cleared the set, so this catches late additions).
        for (const name of Array.from(bulkUploadInFlight)) {
          const job = lastUploadJobsByName.get(name);
          const pend = pendingLinkCreations.get(name);
          cancelActiveUpload(name, (job && job.requestId) || (pend && pend.requestId) || "", true);
        }
        bulkUploadInFlight.clear();
      }
    } finally {
      bulkUploadQueued.clear();
      bulkUploadRunning = false;
      bulkUploadAbort = false;
      anyUploading = localState.size > 0;
      if (bulkClearBtn) bulkClearBtn.disabled = bulkDeleting;
      updateBulkUploadButton("idle");
      scheduleNextPoll(POLL_FAST_MS);
      refreshBulkSelectionUi();
    }
    if (started) {
      showToast(started === 1
        ? (aborted ? RK_M("clips.uploadQueued1SelectedClipBefore") : RK_M("clips.uploadQueued1SelectedClip"))
        : (aborted ? RK_M("clips.uploadQueuedCountSelectedClipsBefore", { count: started }) : RK_M("clips.uploadQueuedCountSelectedClips", { count: started })), "info");
      scheduleToastHide(3500);
    }
    if (failed.length) {
      showToast(failed.length === 1 ? RK_M("clips.retryTheClip") : RK_M("clips.retryTheClips"), "bad", failed.length === 1 ? RK_M("clips.n1SelectedClipWasNotQueued") : RK_M("clips.countSelectedClipsWereNotQueued", { count: failed.length }));
      scheduleToastHide(TOAST_ERROR_MS);
    }
  }

  function setCompressAllButton(state, info) {
    if (!compressAllBtn) return;
    compressAllBtn.classList.toggle("is-running", state === "running");
    compressAllBtn.classList.toggle("is-disabled", state === "disabled");
    if (state === "running" && info) {
      compressAllLabelEl.innerHTML = RK_M("clips.stopProgress", { progress: '<span class="progress">(' + info.done + " / " + info.total + ")</span>" });
      compressAllBtn.title = RK_M("clips.clickToStopSchedulingNewCompresses");
    } else if (state === "disabled") {
      compressAllLabelEl.textContent = RK_M("clips.compressAll2");
      compressAllBtn.title = RK_M("clips.everyClipIsAlreadyCompressed");
    } else {
      compressAllLabelEl.textContent = RK_M("clips.compressAll2");
      compressAllBtn.title = RK_M("clips.fastCompressEveryClipThatIsn");
    }
    if (!bulkCompressBtn) return;
    if (state === "running" && info) {
      bulkCompressBtn.classList.add("is-running");
      bulkCompressBtn.dataset.tooltip = RK_M("clips.stopCompressionQueueDoneTotal", { done: info.done, total: info.total });
      bulkCompressBtn.setAttribute("aria-label", bulkCompressBtn.dataset.tooltip);
      bulkCompressBtn.disabled = false;
    } else {
      const available = selectedCompressCandidates().length;
      bulkCompressBtn.classList.remove("is-running");
      bulkCompressBtn.dataset.tooltip = available ? RK_M("common.compress") : RK_M("clips.noSelectedClipsCanBeCompressed");
      bulkCompressBtn.setAttribute("aria-label", bulkCompressBtn.dataset.tooltip);
      bulkCompressBtn.disabled = selectedClipNames.size > 0 && available === 0;
    }
  }

  function refreshCompressAllButton() {
    if (!compressAllBtn) return;
    if (compressAllRunning) return;
    const remaining = compressAllCandidates().length;
    if (remaining === 0) {
      setCompressAllButton("disabled");
    } else {
      setCompressAllButton("idle");
    }
  }

  function openCompressAllModal() {
    pendingBulkCompressQueue = null;
    const candidates = compressAllCandidates();
    const total = allClips.length;
    const skipped = total - candidates.length;
    compressAllBody.innerHTML =
      "<p>" + (candidates.length === 1 ? RK_MH("clips.fastCompress1Clip") : RK_MH("clips.fastCompressCountClips", { count: candidates.length })) + "</p>"
      + (skipped > 0
          ? "<p>" + (skipped === 1 ? RK_MH("clips.n1ClipWillBeSkippedAlready") : RK_MH("clips.countClipsWillBeSkippedAlready", { count: skipped })) + "</p>"
          : "")
      + "<p>" + RK_M("clips.eachClipSOriginalFileWill") + "</p>";
    compressAllGo.textContent = RK_M("clips.compressAll");
    compressAllGo.disabled = (candidates.length === 0);
    setPopupOpen(compressAllVeil, true);
  }
  function closeCompressAllModal() {
    setPopupOpen(compressAllVeil, false);
    pendingBulkCompressQueue = null;
    compressAllGo.textContent = RK_M("clips.compressAll");
  }

  function openSelectedCompressModal() {
    const candidates = selectedCompressCandidates();
    if (!candidates.length) return;
    pendingBulkCompressQueue = candidates.slice();
    const skipped = selectedClipNames.size - candidates.length;
    compressAllBody.innerHTML =
      "<p>" + (candidates.length === 1 ? RK_MH("clips.fastCompress1SelectedClip") : RK_MH("clips.fastCompressCountSelectedClips", { count: candidates.length })) + "</p>"
      + (skipped > 0
          ? "<p>" + (skipped === 1 ? RK_MH("clips.n1SelectedClipWasSkippedBecause") : RK_MH("clips.countSelectedClipsWereSkippedBecause", { count: skipped })) + "</p>"
          : "")
      + "<p data-i18n='clips.eachSourceClipIsReplacedWith'></p>";
    compressAllGo.textContent = RK_M("clips.compressSelected");
    compressAllGo.disabled = false;
    setPopupOpen(compressAllVeil, true);
  }

  // worker that drains the queue. we fire one request, wait for the response, then immediately fire the next. the servers get-uploadjobstartdecision returns busy=true when at the cap, so we back off briefly and retry the same clip. cpu-low bursts above the steady-state cap happen server-side -- we dont need to mirror the logic here, just keep firing.
  async function runCompressAll(queue, operationLabel) {
    if (compressAllRunning) return;
    compressAllRunning = true;
    compressAllAbort = false;
    const total = queue.length;
    let done = 0;
    let scheduled = 0;
    setCompressAllButton("running", { done, total });
    if (queue.length > 0) markOverwriteCompressionPending(queue[0]);
    try {
      await afterPopupPaint();

      while (queue.length > 0 && !compressAllAbort) {
        const name = queue[0];
        let started = false;
        let attempts = 0;
        while (!started && !compressAllAbort) {
          try {
            const res = await fetch(HELPER + "/compress-overwrite?file="
                + encodeURIComponent(name) + "&mode=fast&t=" + Date.now(),
                { method: "POST", cache: "no-store" });
            const data = await res.json().catch(() => ({}));
            if (res.ok && data.ok) {
              started = true;
              if (compressAllAbort || cancelledUploads.has(name)) {
                pendingCompressStarts.delete(name);
                await cancelActiveUpload(name, data.requestId || "", true);
              } else {
                markOverwriteCompressionStarted(name, data.requestId);
                scheduled++;
              }
            } else if (data && data.alreadyCompressed) {
              // race: marker appeared between candidate scan and now. skip silently.
              clearPendingCompression(name);
              started = true;
            } else if (data && data.busy) {
              // server is at the (steady or burst) cap. short wait.
              clearPendingCompression(name);
              attempts++;
              const wait = Math.min(3000, 600 + attempts * 200);
              await new Promise(r => setTimeout(r, wait));
            } else {
              // genuine error -- skip this clip, dont get stuck.
              clearPendingCompression(name);
              started = true;
            }
          } catch (e) {
            clearPendingCompression(name);
            attempts++;
            const wait = Math.min(5000, 800 + attempts * 400);
            await new Promise(r => setTimeout(r, wait));
            if (attempts > 8) started = true; // bail to avoid infinite loop
          }
        }
        clearPendingCompression(name);
        queue.shift();
        done++;
        setCompressAllButton("running", { done, total });
      }
      if (queue.length > 0) clearPendingCompression(queue[0]);
    } finally {
      compressAllRunning = false;
      compressAllAbort = false;
      refreshCompressAllButton();
    }
    if (scheduled > 0) {
      showToast(scheduled === 1
        ? RK_M("clips.labelScheduled1ClipForCompression", { label: operationLabel || RK_M("clips.compressAll2") })
        : RK_M("clips.labelScheduledCountClipsForCompression", { label: operationLabel || RK_M("clips.compressAll2"), count: scheduled }), "info");
      scheduleToastHide(4000);
    }
  }

  function stopBulkCompress() {
    // button doubles as a stop when running. aborting stops scheduling new clips and cancels every in-flight compression through cancelActiveUpload so cards repaint and requestIds match cleanly.
    compressAllAbort = true;
    const inflight = [];
    localState.forEach((s, name) => {
      if (s === "compressing") inflight.push(name);
    });
    inflight.forEach((name) => {
      const job = lastUploadJobsByName.get(name);
      const opt = optimisticStates.get(name);
      cancelActiveUpload(name, (job && job.requestId) || (opt && opt.requestId) || "", true);
    });
    if (inflight.length) {
      showToast(RK_M("clips.uploadCancelled"), "info");
      scheduleToastHide(2500);
    }
  }

  if (compressAllBtn) compressAllBtn.addEventListener("click", () => {
    if (compressAllBtn.classList.contains("is-disabled")) return;
    if (compressAllRunning) {
      stopBulkCompress();
      return;
    }
    openCompressAllModal();
  });
  compressAllCancel.addEventListener("click", closeCompressAllModal);
  compressAllVeil.addEventListener("mousedown", (e) => {
    if (e.target === compressAllVeil) closeCompressAllModal();
  });
  compressAllVeil.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { e.preventDefault(); closeCompressAllModal(); }
  });
  compressAllGo.addEventListener("click", () => {
    const queue = pendingBulkCompressQueue ? pendingBulkCompressQueue.slice() : compressAllCandidates();
    const label = pendingBulkCompressQueue ? RK_M("clips.compressSelected") : RK_M("clips.compressAll2");
    closeCompressAllModal();
    if (queue.length === 0) return;
    runCompressAll(queue, label);
  });

  let bulkDeleteArmed = false;
  let bulkDeleteArmTimer = 0;
  function paintBulkDeleteButton() {
    if (!bulkDeleteBtn) return;
    const isPerm = trashOn && shiftHeld;
    const toTrash = trashOn && !shiftHeld;
    if (bulkDeleteArmed) {
      const tip = toTrash ? RK_M("clips.confirmMoveToTrashCount", { count: selectedClipNames.size }) : RK_M("clips.confirmDeleteCount", { count: selectedClipNames.size });
      if (bulkDeleteBtn.dataset.tooltip !== tip) {
        bulkDeleteBtn.dataset.tooltip = tip;
        bulkDeleteBtn.setAttribute("aria-label", tip);
      }
      return;
    }
    const tip = toTrash ? RK_M("clips.moveToTrash") : (isPerm ? RK_M("clips.permanentlyDelete") : RK_M("common.delete"));
    if (bulkDeleteBtn.dataset.tooltip !== tip) bulkDeleteBtn.dataset.tooltip = tip;
    const aria = toTrash ? RK_M("clips.moveSelectedClipsToTrash") : RK_M("clips.deleteSelectedClips");
    if (bulkDeleteBtn.getAttribute("aria-label") !== aria) bulkDeleteBtn.setAttribute("aria-label", aria);
  }
  function resetBulkDeleteButton() {
    bulkDeleteArmed = false;
    if (bulkDeleteArmTimer) { clearTimeout(bulkDeleteArmTimer); bulkDeleteArmTimer = 0; }
    if (!bulkDeleteBtn) return;
    bulkDeleteBtn.classList.remove("is-armed");
    paintBulkDeleteButton();
  }

  let bulkDeleting = false;
  async function deleteSelectedClips(permanent = false) {
    const names = Array.from(selectedClipNames);
    if (!names.length || bulkDeleting) return;
    const toTrashRun = trashOn && !permanent;
    bulkDeleting = true;
    if (bulkDeleteBtn) bulkDeleteBtn.disabled = true;
    if (bulkClearBtn) bulkClearBtn.disabled = true;
    const deleted = [];
    let trashed = 0;
    const failed = [];
    let firstFailure = "";
    const setCardDeleting = (name, on) => {
      document.querySelectorAll('.card[data-name="' + CSS.escape(name) + '"]')
        .forEach((c) => c.classList.toggle("is-deleting", on));
    };
    try {
      for (const n of names) setCardDeleting(n, true);
      for (let i = 0; i < names.length; i++) {
        const count = { done: i + 1, total: names.length };
        showToast(toTrashRun ? RK_M("clips.movingToTrashDoneTotal", count) : RK_M("clips.deletingDoneTotal", count), "info");
        if (i === 0) await afterPopupPaint();
        try {
          const res = await fetch(HELPER + "/delete?file=" + encodeURIComponent(names[i]) + (permanent ? "&permanent=1" : ""), {
            method: "POST", cache: "no-store",
          });
          const data = await res.json().catch(() => ({}));
          if (!res.ok || !data.ok) throw new Error(data.message || RK_M("clips.deleteFailed"));
          deleted.push(names[i]);
          if (data.kept) trashed++;
        } catch (err) {
          failed.push(names[i]);
          setCardDeleting(names[i], false);
          if (!firstFailure) firstFailure = (err && err.message) || "";
        }
      }
      if (deleted.length) {
        for (const n of deleted) {
          bulkUploadQueued.delete(n);
          bulkUploadInFlight.delete(n);
          pendingLinkCreations.delete(n);
        }
        dropDeletedClips(deleted);
        window.dispatchEvent(new Event("replaykit:deleted-changed"));
        scheduleNextPoll(50);
      }
    } finally {
      for (const n of names) setCardDeleting(n, false);
      bulkDeleting = false;
      if (bulkDeleteBtn) bulkDeleteBtn.disabled = false;
      if (bulkClearBtn) bulkClearBtn.disabled = bulkUploadRunning;
      resetBulkDeleteButton();
      refreshBulkSelectionUi();
    }
    if (!deleted.length) hideToast();
    if (deleted.length) {
      const toTrash = trashed === deleted.length;
      showToast(deleted.length === 1
        ? (toTrash ? RK_M("clips.moved1SelectedClipToThe") : RK_M("clips.deleted1SelectedClip"))
        : (toTrash ? RK_M("clips.movedCountSelectedClipsToThe", { count: deleted.length }) : RK_M("clips.deletedCountSelectedClips", { count: deleted.length })), "info");
      scheduleToastHide(3000);
    }
    if (failed.length) {
      showToast(escapeHtml(firstFailure), "bad", failed.length === 1 ? RK_M("clips.n1ClipWasNotDeleted") : RK_M("clips.countClipsWereNotDeleted", { count: failed.length }));
      scheduleToastHide(TOAST_ERROR_MS);
    }
  }

  if (bulkCompressBtn) {
    bulkCompressBtn.addEventListener("click", () => {
      if (compressAllRunning) {
        stopBulkCompress();
        return;
      }
      const queue = selectedCompressCandidates();
      if (!queue.length) return;
      openSelectedCompressModal();
    });
  }
  if (bulkUploadBtn) {
    bulkUploadBtn.addEventListener("click", () => {
      // in stop mode (scheduling, or the batch still uploading) the icon cancels the whole batch, same as the text button.
      if (bulkUploadRunning || bulkUploadInFlight.size > 0) {
        stopBulkUploads();
        return;
      }
      const queue = selectedUploadCandidates();
      if (!queue.length) return;
      runSelectedUploads(queue);
    });
  }
  if (bulkUploadStopBtn) {
    bulkUploadStopBtn.addEventListener("click", () => {
      if (bulkUploadStopBtn.hidden || bulkUploadStopBtn.disabled) return;
      stopBulkUploads();
    });
  }
  if (bulkDeleteBtn) {
    bulkDeleteBtn.addEventListener("click", (e) => {
      if (!selectedClipNames.size) return;
      if (!bulkDeleteArmed) {
        bulkDeleteArmed = true;
        bulkDeleteBtn.classList.add("is-armed");
        paintBulkDeleteButton();
        bulkDeleteArmTimer = setTimeout(resetBulkDeleteButton, 3000);
        return;
      }
      const permanent = trashOn && (e.shiftKey || shiftHeld);
      resetBulkDeleteButton();
      deleteSelectedClips(permanent);
    });
  }
  if (bulkClearBtn) bulkClearBtn.addEventListener("click", clearClipSelection);

  // tooltips come from the shared _tooltip partial; the page-specific rule is that a trigger goes quiet while its own menu is open, since the panel already says what it is -- the 3-dot tip used to sit on top of the menus first row and hide it
  if (window.RKTooltip) {
  RKTooltip.suppressWhen((btn) => (btn === sortButton && sortWrap && sortWrap.classList.contains("is-open")) || (btn.classList.contains("menu-btn") && !!btn.closest(".card.menu-open, .screenshot-card.menu-open")));
  }

  // keep the buttons enabled/disabled state in sync with the current clip list every render.
  const _origRender = render;
  render = function (clips) {
    const r = _origRender.apply(this, arguments);
    refreshCompressAllButton();
    refreshBulkSelectionUi();
    return r;
  };

