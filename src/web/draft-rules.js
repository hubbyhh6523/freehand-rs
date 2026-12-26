// Pure draft rules shared by the browser and Node tests. No DOM or storage access.
(function(root) {
  "use strict";

  // Preserve dictionary key order (including numeric keys), and the shape of parsed storage.
  const copyStored = (value) => Array.isArray(value) ? Object.assign(value.slice(), value)
    : value !== null && typeof value === "object" ? { ...value } : value;

  const draftKey = (session, cwd) => session || `new:${cwd || ""}`;

  function mergeTextDrafts(stored, drafts, touched) {
    const merged = copyStored(stored);
    for (const key of touched) {
      if (key in drafts) merged[key] = drafts[key]; else delete merged[key];
    }
    return merged;
  }

  // Updating an existing key does not move it to the end. This is key order, not recency.
  function trimTextDrafts(drafts) {
    const keys = Object.keys(drafts), trimmed = copyStored(drafts);
    for (const key of keys.slice(0, Math.max(0, keys.length - 40))) delete trimmed[key];
    return trimmed;
  }

  // Lists and attachment records change in place, including previews added after a read.
  const copyAttachments = (all) => Object.fromEntries(
    Object.entries(all).map(([key, list]) => [key, list.map((item) => ({ ...item }))]));

  function attachmentPatch(before, now) {
    const same = (a = [], b = []) => a.length === b.length
      && a.every((item, i) => Object.keys({ ...item, ...b[i] }).every((k) => item[k] === b[i][k]));
    const changed = Object.keys({ ...before, ...now }).filter((key) => !same(before[key], now[key]));
    return Object.fromEntries(changed.map((key) => [key, now[key]?.length ? now[key] : null]));
  }

  function applyAttachmentPatch(stored, patch) {
    const merged = copyStored(stored);
    for (const [key, list] of Object.entries(patch)) {
      if (list?.length) merged[key] = list; else delete merged[key];
    }
    return merged;
  }

  const rules = { draftKey, mergeTextDrafts, trimTextDrafts, copyAttachments, attachmentPatch, applyAttachmentPatch };
  if (typeof module === "object" && module.exports) module.exports = rules;
  else root.FreehandDraftRules = rules;
})(typeof globalThis !== "undefined" ? globalThis : this);
