  // the caps gate Create Link, so fetch them before the first paint and repaint once they land; re-fetched on re-show because signing in or out between sessions changes what Streamable will accept.
  refreshUploadLimits().then(() => queueVirtualRender(true));
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") refreshUploadLimits().then(() => queueVirtualRender(true));
  });
  if (HOME_MODE && typeof ResizeObserver === "function") {
    let homeWidth = scrollAreaEl.clientWidth;
    new ResizeObserver(() => {
      if (scrollAreaEl.clientWidth === homeWidth) return;
      homeWidth = scrollAreaEl.clientWidth;
      // a row holds as many cards as the width has room for, so a new width draws the shelves again, thru the guards of the fullscreen and the theater
      if (homeRenderedOnce) renderLoadedClips(loadedClips);
    }).observe(scrollAreaEl);
  }
  if (HOME_MODE && window.RKHomeDashboard) {
    RKHomeDashboard.mount(document.getElementById("hm-root"));
    // the shell page holds back the first reveal of this view until the summary, the first clips and the favorites are in; a favorites list that never answers must not hold it for good
    setTimeout(resolveFirstRender, 3000);
    window.__rkReady = Promise.all([RKHomeDashboard.ready, firstRender]);
  }
  if (!HOME_MODE) {
    const sections = {
      favorites: ["favorites-heading", "favorites-grid"],
      linked: ["linked-heading", "linked-grid"],
      drafts: ["drafts-heading", "drafts-grid"],
      screenshots: ["screenshots-area"],
      gifs: ["gifs-area"],
      clips: ["rest-heading", "top-spacer", "grid", "bottom-spacer", "empty"],
    };
    const key = "rk-library-section-order";
    let order = Object.keys(sections);
    try {
      const saved = JSON.parse(localStorage.getItem(key) || "[]");
      if (Array.isArray(saved)) order = [...new Set([...saved.filter(id => Object.hasOwn(sections,id)), ...order])];
    } catch (error) { console.warn(RK_M("clips.librarySectionOrderCouldNotBe"), error); }
    function arrange() {
      for (const id of order)
        for (const node of sections[id]) scrollAreaEl.appendChild(document.getElementById(node));
    }
    function move(id, index) {
      order.splice(order.indexOf(id), 1);
      order.splice(index, 0, id);
      arrange();
      queueVirtualRender(true);
      try { localStorage.setItem(key, JSON.stringify(order)); }
      catch (error) { console.warn(RK_M("clips.librarySectionOrderCouldNotBe2"), error); }
    }
    const headingOf = id => {
      const first = document.getElementById(sections[id][0]);
      return first.matches(".section-heading") ? first : first.querySelector(".section-heading");
    };
    // the sections on screen now, in their order; a section with nothing to show (no linked clips, no gifs) keeps its place in the order but is not one of them
    const shownSections = () => order.filter(id => headingOf(id).offsetParent !== null);
    // puts a section at a place among the shown ones: before the shown section at that index of the others, or after the last of them
    function place(id, to) {
      const others = shownSections().filter(item => item !== id);
      const rest = order.filter(item => item !== id);
      const index = to < others.length ? rest.indexOf(others[to]) : others.length ? rest.indexOf(others[others.length - 1]) + 1 : rest.length;
      if (rest[index] === id || order.indexOf(id) === index) return false;
      move(id, index);
      return true;
    }
    // a section is carried by its handle the way a track is in the editor: the sections fold to their headings, the carried heading follows the pointer and the others glide aside to show where it will land. the drag is read from the pointer, not from what lies under it, so a tooltip or a menu over a heading never blocks a drop
    const SORT_LIFT_PX = 4;
    let sorting = null;
    function liftSection(drag) {
      const heading = headingOf(drag.id);
      const before = heading.getBoundingClientRect().top;
      // where on the heading it was taken hold of, so it stays under the pointer by that spot even when the folded list cannot scroll to keep it in place
      drag.grab = drag.y - before;
      if (window.RKTooltip) RKTooltip.hide();
      drag.tip = drag.handle.dataset.tooltip;
      delete drag.handle.dataset.tooltip;
      stopActivePreviewForScroll();
      document.body.classList.add("is-section-sorting");
      // the folded list keeps the carried heading where it was on the screen: by scrolling, and when the folded list is too short to scroll that far, with room held open above it
      scrollAreaEl.scrollTop += heading.getBoundingClientRect().top - before;
      const short = before - heading.getBoundingClientRect().top;
      if (short > 1) {
        drag.pad = document.createElement("div");
        drag.pad.className = "section-sort-pad";
        drag.pad.style.height = short + "px";
        scrollAreaEl.prepend(drag.pad);
      }
      const areaTop = scrollAreaEl.getBoundingClientRect().top - scrollAreaEl.scrollTop;
      drag.rows = shownSections().map(id => {
        const el = headingOf(id), rect = el.getBoundingClientRect();
        return { id, el, top: rect.top - areaTop, h: rect.height };
      });
      drag.index = drag.rows.findIndex(row => row.id === drag.id);
      if (drag.index < 0) {
        document.body.classList.remove("is-section-sorting");
        if (drag.pad) drag.pad.remove();
        if (drag.tip) drag.handle.dataset.tooltip = drag.tip;
        settleSection(true);
        return false;
      }
      const self = drag.rows[drag.index], next = drag.rows[drag.index + 1], prev = drag.rows[drag.index - 1];
      drag.slot = next ? next.top - self.top : prev ? self.top - prev.top : self.h;
      drag.target = drag.index;
      heading.classList.add("is-floating");
      drag.live = true;
      return true;
    }
    function steerSection(drag, clientY) {
      const self = drag.rows[drag.index];
      const first = drag.rows[0], last = drag.rows[drag.rows.length - 1];
      const pointer = clientY - scrollAreaEl.getBoundingClientRect().top + scrollAreaEl.scrollTop;
      // it can be carried half a heading past the first and the last, which is how it asks for the top or the bottom
      const top = Math.min(Math.max(pointer - drag.grab, first.top - self.h / 2), last.top + last.h - self.h / 2);
      const dy = top - self.top;
      self.el.style.transform = "translateY(" + dy + "px)";
      const centre = self.top + dy + self.h / 2;
      const others = drag.rows.filter(row => row !== self);
      let target = others.findIndex(row => centre < row.top + row.h / 2);
      if (target < 0) target = others.length;
      drag.target = target;
      others.forEach((row, i) => {
        const shift = i >= target && i < drag.index ? drag.slot : i >= drag.index && i < target ? -drag.slot : 0;
        row.el.style.transform = shift ? "translateY(" + shift + "px)" : "";
      });
    }
    function settleSection(cancelled) {
      const drag = sorting;
      sorting = null;
      if (!drag) return;
      if (drag.handle.hasPointerCapture && drag.handle.hasPointerCapture(drag.pointer)) drag.handle.releasePointerCapture(drag.pointer);
      if (!drag.live) return;
      const heading = headingOf(drag.id);
      const landed = heading.getBoundingClientRect().top;
      for (const row of drag.rows) row.el.style.transform = "";
      heading.classList.remove("is-floating");
      if (drag.pad) drag.pad.remove();
      if (!cancelled && drag.target !== drag.index) place(drag.id, drag.target);
      document.body.classList.remove("is-section-sorting");
      // the unfolded list keeps the heading where it was let go of
      scrollAreaEl.scrollTop += heading.getBoundingClientRect().top - landed;
      if (drag.tip) drag.handle.dataset.tooltip = drag.tip;
      queueVirtualRender(true);
      heading.classList.remove("is-landed");
      void heading.offsetWidth;
      heading.classList.add("is-landed");
      heading.addEventListener("animationend", () => heading.classList.remove("is-landed"), { once: true });
    }
    window.addEventListener("blur", () => settleSection(true));
    for (const [id] of Object.entries(sections)) {
      const heading = headingOf(id);
      const handle = document.createElement("button");
      handle.type = "button";
      handle.className = "icon-mini-btn section-drag";
      handle.setAttribute("aria-label", RK_M("clips.reorderName", { name: heading.querySelector("span").textContent }));
      handle.dataset.tooltip = RK_M("clips.dragToReorderOrUseUp");
      heading.prepend(handle);
      handle.addEventListener("pointerdown", event => {
        if (event.button !== 0 || sorting) return;
        event.preventDefault();
        if (window.RKTooltip) RKTooltip.hide();
        sorting = { id, handle, pointer: event.pointerId, y: event.clientY, live: false };
        try { handle.setPointerCapture(event.pointerId); } catch { sorting = null; }
      });
      handle.addEventListener("pointermove", event => {
        if (!sorting || sorting.handle !== handle || sorting.pointer !== event.pointerId) return;
        if (!sorting.live) {
          if (Math.abs(event.clientY - sorting.y) < SORT_LIFT_PX) return;
          if (!liftSection(sorting)) return;
        }
        steerSection(sorting, event.clientY);
      });
      handle.addEventListener("pointerup", event => { if (sorting && sorting.handle === handle) settleSection(false); });
      handle.addEventListener("pointercancel", () => { if (sorting && sorting.handle === handle) settleSection(true); });
      handle.addEventListener("lostpointercapture", () => { if (sorting && sorting.handle === handle) settleSection(false); });
      handle.addEventListener("keydown", event => {
        if (sorting && event.key === "Escape") { event.preventDefault(); settleSection(true); return; }
        if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
        event.preventDefault();
        // up and down step past the sections that are not on screen, so every press visibly moves the section
        const shown = shownSections(), at = shown.indexOf(id);
        const to = event.key === "ArrowUp" ? at - 1 : at + 1;
        if (at < 0 || to < 0 || to >= shown.length) return;
        if (place(id, to)) handle.focus();
      });
    }
    arrange();
  }
  startClipsLoading();
  poll();
