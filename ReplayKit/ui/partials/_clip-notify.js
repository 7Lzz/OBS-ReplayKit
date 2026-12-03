  function formatSize(bytes) {
    if (bytes < 1024) return bytes + " B";
    if (bytes < 1024 * 1024) return RK_I18N.number(bytes / 1024, 1) + " KB";
    if (bytes < 1024 * 1024 * 1024) return RK_I18N.number(bytes / 1024 / 1024, 1) + " MB";
    return RK_I18N.number(bytes / 1024 / 1024 / 1024, 2) + " GB";
  }

  function formatTimeAgo(unixSec) {
    const diff = Math.max(0, Math.floor(Date.now() / 1000 - unixSec));
    if (diff < 5) return RK_M("common.justNow");
    if (diff < 60) return RK_M("clips.countSecondsAgo", { count: diff });
    if (diff < 120) return RK_M("clips.aMinuteAgo");
    if (diff < 3600) return RK_M("clips.countMinutesAgo", { count: Math.floor(diff / 60) });
    if (diff < 7200) return RK_M("clips.anHourAgo");
    if (diff < 86400) return RK_M("clips.countHoursAgo", { count: Math.floor(diff / 3600) });
    if (diff < 172800) return RK_M("clips.aDayAgo");
    return RK_M("clips.countDaysAgo", { count: Math.floor(diff / 86400) });
  }

  // the date line of a card in the format picked in the Appearance tab, the time ago by default
  function formatClipDate(unixSec) {
    const format = replayKitSettings.cardDateFormat;
    if (format === "relative" || !(unixSec > 0)) return formatTimeAgo(unixSec);
    const date = new Date(unixSec * 1000);
    if (format === "short") return date.toLocaleDateString(RK_I18N.lang());
    if (format === "datetime") return date.toLocaleString(RK_I18N.lang(), { month: "short", day: "numeric", year: "numeric", hour: "numeric", minute: "2-digit" });
    return date.toLocaleDateString(RK_I18N.lang(), { month: "short", day: "numeric", year: "numeric" });
  }

  function refreshCardDates() {
    document.querySelectorAll(".age").forEach(el => {
      const m = parseInt(el.dataset.mtime, 10);
      if (m) el.textContent = formatClipDate(m);
    });
  }

  // honors the per-clip retention sent by the helper. anonymous uploads are 1 days; signed-in uploads carry their own retention_days field.
  function formatExpiry(uploadedAt, retentionDays) {
    const retSec = (retentionDays && retentionDays > 0 ? retentionDays : 1) * 86400;
    const remaining = retSec - (Math.floor(Date.now() / 1000) - uploadedAt);
    if (remaining <= 0) return null;
    const h = Math.floor(remaining / 3600);
    if (h >= 24) return RK_M("clips.daysDHoursH", { days: Math.floor(h / 24), hours: h % 24 });
    if (h >= 1) return RK_M("clips.hoursHMinutesM", { hours: h, minutes: Math.floor((remaining % 3600) / 60) });
    return RK_M("common.minutesM", { minutes: Math.max(1, Math.floor(remaining / 60)) });
  }

  let toastTimer = 0;
  const TOAST_ERROR_MS = 4000;

  function setPopupOpen(veil, open) {
    if (veil.classList.contains("modal-motion")) veil.inert = !open;
    veil.classList.toggle("is-open", open);
  }

  // let pending feedback paint before starting work, even if cef throttles frames
  function afterPopupPaint() {
    if (document.hidden) return Promise.resolve();
    return new Promise((resolve) => {
      let frame = 0;
      const done = () => {
        clearTimeout(timer);
        cancelAnimationFrame(frame);
        resolve();
      };
      const timer = setTimeout(done, 100);
      frame = requestAnimationFrame(() => { frame = requestAnimationFrame(done); });
    });
  }

  // in fullscreen only the fullscreen element is drawn, so the toast goes inside it for as long as it lasts (the screenshot button of the fullscreen player says it saved there), and back to the page after
  const toastHome = toastEl ? toastEl.parentNode : null;
  function placeToast() {
    if (!toastEl || !toastHome) return;
    const full = document.fullscreenElement || document.webkitFullscreenElement;
    const host = full && full.nodeType === 1 && full.tagName !== "VIDEO" ? full : toastHome;
    if (toastEl.parentNode !== host) host.appendChild(toastEl);
  }
  document.addEventListener("fullscreenchange", placeToast);
  document.addEventListener("webkitfullscreenchange", placeToast);
  function showToast(html, kind, title) {
    if (kind !== "info") { showErrorPopup(html, title); return; }
    if (toastTimer) { clearTimeout(toastTimer); toastTimer = 0; }
    toastEl.innerHTML = html;
    toastEl.classList.add("is-shown");
    toastEl.classList.toggle("is-info", kind === "info");
  }
  function hideToast() {
    if (toastTimer) { clearTimeout(toastTimer); toastTimer = 0; }
    toastEl.classList.remove("is-shown");
  }
  function scheduleToastHide(delay) {
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      toastTimer = 0;
      toastEl.classList.remove("is-shown");
    }, delay);
  }
  // for a click that only asks the helper to do something, so a refusal or a helper that did not answer shows instead of nothing happening
  async function postAction(url) {
    let res, data;
    try {
      res = await fetch(url, { method: "POST", cache: "no-store" });
      data = await res.json().catch(() => ({}));
    } catch (_) {
      showToast(escapeHtml(RK_M("clips.replaykitCouldNotBeReached")), "bad");
      return false;
    }
    if (res.ok && data.ok !== false) return true;
    showToast(escapeHtml(data.message || ("HTTP " + res.status)), "bad");
    return false;
  }

  // an error is told in a popup that waits to be read, the way the confirm sheets of obs do; what merely happened (saved, deleted, copied) stays a toast that goes by itself
  const POPUP_TAGS = new Set(["B", "I", "CODE", "BR"]);
  const POPUP_DROPPED = new Set(["SCRIPT", "STYLE", "TEMPLATE", "NOSCRIPT"]);
  const POPUP_QUEUE_MAX = 5;
  const popupQueue = [];
  let popupShown = null;
  let popupReturnFocus = null;

  // a message as a fragment of text and the few tags the messages use, so an error that carries markup of its own never changes the page
  function popupFragment(html) {
    const tpl = document.createElement("template");
    tpl.innerHTML = String(html == null ? "" : html);
    const out = document.createDocumentFragment();
    const walk = (from, to) => {
      from.childNodes.forEach((node) => {
        if (node.nodeType === 3) {
          to.appendChild(document.createTextNode(node.nodeValue));
        } else if (node.nodeType === 1 && POPUP_TAGS.has(node.tagName)) {
          const copy = document.createElement(node.tagName.toLowerCase());
          if (node.tagName !== "BR") walk(node, copy);
          to.appendChild(copy);
        } else if (node.nodeType === 1 && !POPUP_DROPPED.has(node.tagName)) {
          walk(node, to);
        }
      });
    };
    walk(tpl.content, out);
    return out;
  }

  // "Upload failed: reason" is a title and a body; a message that does not start that way gets the plain title. a helper that cannot be reached shows up as a failed fetch, which says nothing to the reader
  function popupParts(html, title) {
    let body = String(html == null ? "" : html);
    if (!title) {
      const m = /^([^:<>&]{3,48}): ([\s\S]+)$/.exec(body);
      if (m) { title = m[1]; body = m[2]; } else title = RK_M("clips.somethingWentWrong");
    }
    body = body.replace(/Failed to fetch|NetworkError when attempting to fetch resource\.?|Load failed/gi, RK_M("clips.replaykitSHelperDidNotAnswer"));
    return { title, body };
  }

  function sameProblem(a, b) {
    return (a.key && a.key === b.key) || (a.title === b.title && a.body === b.body);
  }

  function fillPopup(item) {
    popupTitle.textContent = item.title;
    popupBody.replaceChildren(popupFragment(item.body));
    popupBody.hidden = !popupBody.textContent.trim();
  }

  function openPopup(item) {
    popupShown = item;
    popupReturnFocus = document.activeElement;
    fillPopup(item);
    setPopupOpen(popupVeil, true);
    popupOk.focus();
  }

  // one popup at a time: the next waits until this one is read, and the same message again is not stacked. a message with a key replaces the popup of that key in place
  function showErrorPopup(html, title, key) {
    const parts = popupParts(html, title);
    const item = { key: key || "", title: parts.title, body: parts.body };
    if (!popupShown) { openPopup(item); return; }
    if (item.key && popupShown.key === item.key) { popupShown = item; fillPopup(item); return; }
    if (sameProblem(popupShown, item) || popupQueue.some((queued) => sameProblem(queued, item))) return;
    if (popupQueue.length < POPUP_QUEUE_MAX) popupQueue.push(item);
  }

  // closes the popup that is up, or with a key only the popup of that key, which is how a popup goes by itself once what it told about is over
  function closeErrorPopup(key) {
    if (key) {
      for (let i = popupQueue.length - 1; i >= 0; i--) if (popupQueue[i].key === key) popupQueue.splice(i, 1);
      if (!popupShown || popupShown.key !== key) return;
    }
    if (!popupShown) return;
    popupShown = null;
    setPopupOpen(popupVeil, false);
    const back = popupReturnFocus;
    popupReturnFocus = null;
    if (back && back.isConnected && typeof back.focus === "function") { try { back.focus({ preventScroll: true }); } catch {} }
    if (popupQueue.length) setTimeout(() => { if (!popupShown && popupQueue.length) openPopup(popupQueue.shift()); }, 160);
  }

  // a popup that was left up when the window was closed does not wait for the next session, and a helper that is still down is told again after three more polls
  function resetErrorPopup() {
    popupQueue.length = 0;
    closeErrorPopup();
    helperFailures = 0;
  }

  popupOk.addEventListener("click", () => closeErrorPopup());
  popupVeil.addEventListener("click", (e) => { if (e.target === popupVeil) closeErrorPopup(); });
  // while it is up every key belongs to the popup, so nothing behind it (the editor, the grid) reacts to a key that was meant for it
  window.addEventListener("keydown", (e) => {
    if (!popupShown) return;
    if (e.key === "Escape" || e.key === "Enter") { e.preventDefault(); e.stopImmediatePropagation(); closeErrorPopup(); return; }
    if (e.key === "Tab") e.preventDefault();
    e.stopImmediatePropagation();
  }, true);

  function thumbUrlFor(clip) {
    return HELPER + "/thumb/" + encodeURIComponent(clip.name)
      + "?v=" + encodeURIComponent(String(clip.size) + "-" + String(clip.mtime));
  }

  function clipPreviewUrlFor(clip) {
    return HELPER + "/file/" + encodeURIComponent(clip.name)
      + "?v=" + encodeURIComponent(String(clip.size || 0) + "-" + String(clip.mtime || 0));
  }

