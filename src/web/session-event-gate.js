// Ignore duplicate/out-of-order SSE deltas and events from another session boot.
(function(root) {
  "use strict";
  function create({ session, boot, after = null }) {
    let cursor = Number.isSafeInteger(after) && after >= 0 ? after : null;
    let currentBoot = boot || null;
    return {
      accept(event) {
        if (!event || typeof event !== "object") return false;
        if (event.session && event.session !== session) return false;
        if (event.boot && currentBoot && event.boot !== currentBoot) return false;
        if (event.boot && !currentBoot) currentBoot = event.boot;
        // hello describes a snapshot cursor but is sent before replay. It must
        // never consume that cursor or the first replayed deltas would be lost.
        if (event.type === "hello") return true;
        if (!Number.isSafeInteger(event.seq)) return true;
        if (cursor !== null && event.seq <= cursor) return false;
        cursor = event.seq;
        return true;
      },
      get cursor() { return cursor; },
      get boot() { return currentBoot; },
    };
  }
  const api = { create };
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.FreehandSessionEventGate = api;
})(typeof globalThis !== "undefined" ? globalThis : this);
