// Load generation, stream ownership and first-event readiness for web sessions.
// Pure orchestration state: no DOM, storage, network, timers or stream construction.
(function(root) {
  "use strict";

  function create() {
    let revision = 0;
    let activeLease = null;

    function settle(lease) {
      if (!lease || lease.settled) return;
      lease.settled = true;
      lease.resolveReady();
    }

    return {
      get revision() { return revision; },
      get stream() { return activeLease ? activeLease.stream : null; },

      invalidate() {
        revision += 1;
        return revision;
      },

      isCurrent(value) {
        return value === revision;
      },

      disconnect() {
        const old = activeLease;
        if (!old) return;
        old.stream.close();
        if (activeLease === old) activeLease = null;
        settle(old);
      },

      attach(value, stream) {
        if (value !== revision) {
          stream.close();
          return null;
        }
        // A valid active stream is never replaced by an unrelated callback. The
        // application disconnects the previous lease before attaching a new one.
        if (activeLease) {
          if (activeLease.stream === stream) return activeLease;
          stream.close();
          return null;
        }
        let resolveReady;
        const ready = new Promise((resolve) => { resolveReady = resolve; });
        const lease = {
          revision: value,
          stream,
          ready,
          settled: false,
          resolveReady,
          settle() { settle(lease); },
        };
        activeLease = lease;
        return lease;
      },

      owns(value, stream) {
        return !!activeLease && activeLease.revision === value && activeLease.stream === stream;
      },
    };
  }

  const lifecycle = { create };
  if (typeof module === "object" && module.exports) module.exports = lifecycle;
  else root.FreehandSessionLifecycle = lifecycle;
})(typeof globalThis !== "undefined" ? globalThis : this);
