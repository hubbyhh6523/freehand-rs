// Session-local density controls for grouped trace cards. No event or trace payload handling.
(function(root) {
  "use strict";

  const MODES = new Set(["auto", "collapsed-completed", "expanded"]);

  function resolveDisclosure({ mode = "auto", live = false, manualOpen, defaultOpen = false }) {
    if (typeof manualOpen === "boolean") return manualOpen;
    if (mode === "expanded") return true;
    if (mode === "collapsed-completed" && !live) return false;
    return defaultOpen;
  }

  function create(log, controls) {
    if (!log) return null;
    const expand = controls?.querySelector('[data-trace-density="expanded"]');
    const collapse = controls?.querySelector('[data-trace-density="collapsed-completed"]');
    const manual = new WeakMap();
    let mode = "auto";
    const programmatic = new WeakSet();

    const cards = () => [...log.querySelectorAll(".trace-card")];
    const live = card => card.querySelector(".work.live") !== null;
    const apply = card => {
      const value = resolveDisclosure({ mode, live: live(card), manualOpen: manual.get(card), defaultOpen: card.open });
      if (card.open !== value) {
        programmatic.add(card);
        card.open = value;
      }
    };
    const sync = () => {
      const list = cards();
      if (controls) controls.hidden = list.length < 2;
      for (const card of list) apply(card);
    };
    const setMode = next => {
      if (!MODES.has(next)) return;
      mode = next;
      for (const card of cards()) {
        manual.delete(card);
        apply(card);
      }
      sync();
    };
    const reset = () => {
      mode = "auto";
      for (const card of cards()) manual.delete(card);
      sync();
    };

    expand?.addEventListener("click", () => setMode("expanded"));
    collapse?.addEventListener("click", () => setMode("collapsed-completed"));
    log.addEventListener("toggle", event => {
      const card = event.target;
      if (!card?.classList?.contains("trace-card") || card.closest("#log") !== log) return;
      if (programmatic.delete(card)) return;
      manual.set(card, card.open);
    }, true);

    const observer = new MutationObserver(() => sync());
    observer.observe(log, { childList: true, subtree: true });
    sync();
    return { sync, reset, setMode, get mode() { return mode; }, destroy() { observer.disconnect(); } };
  }

  const view = { MODES, resolveDisclosure, create };
  if (typeof module === "object" && module.exports) module.exports = view;
  if (typeof window !== "undefined" || typeof module !== "object" || !module.exports) root.TraceDisclosure = view;
})(typeof window !== "undefined" ? window : typeof globalThis !== "undefined" ? globalThis : this);
