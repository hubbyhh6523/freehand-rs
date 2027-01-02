// Honest summaries for fields already available to the browser.
(function(root) {
  "use strict";
  const validCount = value => Number.isSafeInteger(value) && value >= 0;
  const validTime = value => typeof value === "number" && Number.isFinite(value) && value >= 0;

  function sessionStatus(state, retry) {
    if (!state || typeof state !== "object") return { kind: "unknown", queued: 0 };
    const queued = Array.isArray(state.queued_messages) ? state.queued_messages.length
      : Array.isArray(state.queued) ? state.queued.length : 0;
    if (state.elsewhere) return { kind: "elsewhere", queued };
    if (state.stopping && state.busy) return { kind: "stopping", queued };
    if (retry && state.busy) return { kind: "retry", queued };
    if (state.busy === true) return { kind: "busy", queued };
    if (state.busy === false) return { kind: "idle", queued };
    return { kind: "unknown", queued };
  }

  function contextUsage(state) {
    const tokens = state?.context_tokens, window = state?.context_window;
    if (!validCount(tokens) || tokens === 0 || !validCount(window) || window === 0) return null;
    return { tokens, window, percent: Math.floor(100 * tokens / window), over: tokens > window };
  }

  function activeTools(tools) {
    return [...(tools || [])].filter(tool => tool && !tool.finished
      && typeof tool.callId === "string" && tool.callId.trim()
      && ["bash", "spawn_subagent"].includes(tool.name));
  }

  function elapsed(startedAt, now) {
    if (!validTime(startedAt) || !validTime(now) || now < startedAt) return null;
    return now - startedAt;
  }

  root.FreehandSessionStatusView = { sessionStatus, contextUsage, activeTools, elapsed };
  if (typeof module !== "undefined" && module.exports) module.exports = root.FreehandSessionStatusView;
})(typeof globalThis !== "undefined" ? globalThis : this);
