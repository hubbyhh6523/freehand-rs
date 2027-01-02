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

  // A quiet interval is not evidence of a stuck session while a tool is still
  // running, or while the controller is retrying/stopping. Times are seconds.
  function quietSeconds(activity, now) {
    if (!activity || typeof activity !== "object" || !validTime(now)
        || !validTime(activity.last_progress_at) || activity.last_progress_at === 0
        || !["thinking", "writing", "command", "tool", "retrying", "compacting"].includes(activity.phase)
        || (Array.isArray(activity.active_tools) && activity.active_tools.length > 0)
        || activity.retry) return null;
    return Math.max(0, now - activity.last_progress_at);
  }

  function quietWarning(activity, now, threshold = 60) {
    const quiet = quietSeconds(activity, now);
    return quiet !== null && quiet >= threshold ? Math.floor(quiet) : null;
  }

  root.FreehandSessionStatusView = { sessionStatus, contextUsage, activeTools, elapsed, quietSeconds, quietWarning };
  if (typeof module !== "undefined" && module.exports) module.exports = root.FreehandSessionStatusView;
})(typeof globalThis !== "undefined" ? globalThis : this);
