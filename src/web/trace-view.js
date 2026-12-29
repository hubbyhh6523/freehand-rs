// Trace view models and public DOM chrome; no event or thought text handling.
(function(root) {
  "use strict";

  function duration(s) {
    s = Math.round(s);
    return s >= 3600 ? `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`
      : s >= 60 ? `${Math.floor(s / 60)}m ${s % 60}s` : `${s}s`;
  }

  // These totals are reported values, not the context-window estimate or cost ledger.
  function usageParts(usage) {
    if (!usage || typeof usage !== "object") return [];
    const { freshInput, output, cacheRead, cacheWrite, reasoning, complete } = usage;
    const valid = n => Number.isSafeInteger(n) && n >= 0;
    const parts = [];
    if (valid(freshInput)) parts.push(`↑ ${freshInput.toLocaleString()}`);
    if (valid(output)) parts.push(`↓ ${output.toLocaleString()}`);
    if ([freshInput, cacheRead, cacheWrite].every(valid)) {
      const total = freshInput + cacheRead + cacheWrite;
      if (Number.isSafeInteger(total) && total > 0 && (cacheRead > 0 || cacheWrite > 0)) {
        parts.push(`Cache ${Math.floor(100 * cacheRead / total)}%`);
      }
    }
    if (valid(reasoning)) parts.push(`Reasoning ${reasoning.toLocaleString()}`);
    if (parts.length && complete !== true) parts.push("partial");
    return parts;
  }

  const validTime = value => typeof value === "number" && Number.isFinite(value) && value >= 0;
  const validSpan = item => validTime(item.startedAtMs) && validTime(item.endedAtMs)
    && item.endedAtMs >= item.startedAtMs;

  function summaryModel({ live, items }) {
    let thoughtCount = 0, hasObservedThought = false, toolCount = 0, failedCount = 0, stoppedCount = 0;
    for (const item of items) {
      if (item.kind === "thought") {
        thoughtCount++;
        if (!item.identified) hasObservedThought = true;
      } else if (item.kind === "tool") {
        toolCount++;
        if (item.failed) failedCount++;
        if (item.stopped) stoppedCount++;
      }
    }
    let elapsedMs = null;
    if (!live && items.length && items.every(validSpan)) {
      const start = Math.min(...items.map(item => item.startedAtMs));
      const end = Math.max(...items.map(item => item.endedAtMs));
      elapsedMs = end - start;
    }
    return { shouldWrapCard: thoughtCount + toolCount >= 2, live, thoughtCount, hasObservedThought,
      toolCount, failedCount, stoppedCount, elapsedMs };
  }

  function renderSummary(summary, model, el) {
    const { live, thoughtCount, hasObservedThought, toolCount, failedCount, stoppedCount, elapsedMs } = model;
    const elapsed = elapsedMs !== null && elapsedMs !== undefined
      ? ` · ${duration(elapsedMs / 1000)} elapsed` : "";
    summary.textContent = "";
    if (live) {
      const dot = el("span", "trace-live-dot");
      dot.setAttribute("aria-hidden", "true");
      summary.append(dot);
      const label = el("span", "trace-live-label");
      label.setAttribute("role", "img");
      label.setAttribute("aria-label", "Running");
      label.setAttribute("style", "position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0,0,0,0);white-space:nowrap;border:0");
      summary.append(label);
    }
    summary.append(el("span", "trace-counts", `Thinking ${thoughtCount}${hasObservedThought ? " observed" : ""} · Tools ${toolCount}`));
    if (failedCount) summary.append(el("span", "trace-failed", ` · ${failedCount} failed`));
    if (stoppedCount) summary.append(el("span", "trace-stopped", ` · ${stoppedCount} stopped`));
    if (elapsed) summary.append(el("span", "trace-elapsed", elapsed));
    summary.title = [hasObservedThought ? "Thinking counts observed fragments; providers may split or omit them." : "",
      elapsed ? "Elapsed is the span of recorded server wall-clock timestamps; clock changes can affect it." : ""].filter(Boolean).join(" ");
  }

  function renderThought(row, { done, startedAtMs, endedAtMs }, el, icon) {
    row.dataset.traceState = done ? "completed" : "running";
    row.textContent = "";
    const thoughtIcon = icon("activity");
    thoughtIcon.classList.add("trace-thought-icon");
    thoughtIcon.setAttribute("aria-hidden", "true");
    row.append(thoughtIcon, el("span", "trace-thought-label", "Thinking"),
      el("span", "trace-thought-state", done ? " · completed" : " · running"));
    if (validSpan({ startedAtMs, endedAtMs })) {
      const took = el("span", "trace-thought-duration", ` · ${duration((endedAtMs - startedAtMs) / 1000)}`);
      took.title = "Duration estimated from server wall-clock timestamps; clock changes can affect it.";
      row.append(took);
    }
  }

  function renderUsage(parts, el) {
    if (!parts.length) return;
    const row = el("div", "turn-usage");
    row.setAttribute("aria-label", "Reported turn token usage");
    row.title = "Fresh input excludes reported cache reads and writes; output includes any reasoning tokens. Partial means some request usage was not reported.";
    for (const part of parts) row.append(el("span", part === "partial" ? "usage-partial" : "", part));
    return row;
  }

  function createCard(el) {
    const card = el("details", "trace-card");
    const summary = el("summary");
    const body = el("div", "trace-body");
    card.append(summary, body);
    return { card, body };
  }

  const view = { duration, usageParts, summaryModel, renderSummary, renderThought, renderUsage, createCard };
  if (typeof module === "object" && module.exports) module.exports = view;
  if (typeof window !== "undefined" || typeof module !== "object" || !module.exports) root.TraceView = view;
})(typeof window !== "undefined" ? window : typeof globalThis !== "undefined" ? globalThis : this);
