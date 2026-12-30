// Trace view models and DOM chrome.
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
    let thoughtCount = 0, hasObservedThought = false, toolCount = 0, failedCount = 0, stoppedCount = 0, judgeCount = 0;
    for (const item of items) {
      if (item.kind === "thought") {
        thoughtCount++;
        if (!item.identified) hasObservedThought = true;
      } else if (item.kind === "judge") {
        judgeCount++;
      } else if (item.kind === "tool") {
        toolCount++;
        if (item.failed) failedCount++;
        if (item.stopped) stoppedCount++;
      }
    }
    let elapsedMs = null;
    const timedItems = items.filter(item => item.kind !== "judge");
    if (!live && timedItems.length && timedItems.every(validSpan)) {
      const start = Math.min(...timedItems.map(item => item.startedAtMs));
      const end = Math.max(...timedItems.map(item => item.endedAtMs));
      elapsedMs = end - start;
    }
    return { shouldWrapCard: judgeCount > 0 || thoughtCount + toolCount >= 2, live, thoughtCount, hasObservedThought,
      toolCount, judgeCount, failedCount, stoppedCount, elapsedMs };
  }

  function renderSummary(summary, model, el) {
    const { live, thoughtCount, hasObservedThought, toolCount, judgeCount, failedCount, stoppedCount, elapsedMs } = model;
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
    if (judgeCount) summary.append(el("span", "trace-judge-count", ` · Judge ${judgeCount}`));
    if (failedCount) summary.append(el("span", "trace-failed", ` · ${failedCount} failed`));
    if (stoppedCount) summary.append(el("span", "trace-stopped", ` · ${stoppedCount} stopped`));
    if (elapsed) summary.append(el("span", "trace-elapsed", elapsed));
    summary.title = [hasObservedThought ? "Thinking counts observed fragments; providers may split or omit them." : "",
      elapsed ? "Elapsed is the span of recorded server wall-clock timestamps; clock changes can affect it." : ""].filter(Boolean).join(" ");
  }

  function renderThought(row, { done, startedAtMs, endedAtMs, text }, el, icon) {
    row.dataset.traceState = done ? "completed" : "running";
    const wasOpen = Boolean(row.querySelector("details")?.open);
    row.textContent = "";
    const hasText = typeof text === "string" && Boolean(text.trim());
    const details = hasText ? el("details", "trace-thought-details") : null;
    const header = details ? el("summary", "trace-thought-header") : el("div", "trace-thought-header");
    const thoughtIcon = icon("activity");
    thoughtIcon.classList.add("trace-thought-icon");
    thoughtIcon.setAttribute("aria-hidden", "true");
    header.append(thoughtIcon, el("span", "trace-thought-label", "Thinking"),
      el("span", "trace-thought-state", done ? " · completed" : " · running"));
    if (validSpan({ startedAtMs, endedAtMs })) {
      const took = el("span", "trace-thought-duration", ` · ${duration((endedAtMs - startedAtMs) / 1000)}`);
      took.title = "Duration estimated from server wall-clock timestamps; clock changes can affect it.";
      header.append(took);
    }
    if (details) {
      details.open = wasOpen;
      details.append(header, el("pre", "trace-thought-content", text));
      row.append(details);
    } else row.append(header);
  }

  // Render only projected metadata, using text nodes for all backend-provided values.
  function renderJudge(data, el) {
    const row = el("div", "trace-judge");
    row.dataset.traceKind = "judge";
    const details = el("details", "trace-judge-details");
    const summary = el("summary", "trace-judge-summary");
    const label = value => value == null ? "—" : typeof value === "object" ? JSON.stringify(value) : String(value);
    const verdict = data.verdict ?? (Array.isArray(data.calls)
      ? data.calls.filter(call => call.verdict != null).map(call => ({ call_id: call.call_id, verdict: call.verdict }))
      : null);
    summary.textContent = `Judge ${label(data.decision)} · ${label(data.backend)} · verdict: ${label(verdict?.length === 0 ? null : verdict)} · ${label(data.mode)} · applied: ${label(data.applied)} · outcome: ${label(data.outcome)}`;
    const body = el("div", "trace-judge-content");
    for (const key of ["probability", "verdict"]) {
      if (data[key] != null) body.append(el("div", "", `${key}: ${label(data[key])}`));
    }
    for (const key of ["calls", "answers"]) {
      if (data[key] != null && Object.keys(data[key]).length) body.append(el("div", "", `${key}: ${label(data[key])}`));
    }
    if (!body.children.length) body.append(el("div", "", "No probability or verdict reported"));
    details.append(summary, body);
    row.append(details);
    return row;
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

  const view = { duration, usageParts, summaryModel, renderSummary, renderThought, renderJudge, renderUsage, createCard };
  if (typeof module === "object" && module.exports) module.exports = view;
  if (typeof window !== "undefined" || typeof module !== "object" || !module.exports) root.TraceView = view;
})(typeof window !== "undefined" ? window : typeof globalThis !== "undefined" ? globalThis : this);
