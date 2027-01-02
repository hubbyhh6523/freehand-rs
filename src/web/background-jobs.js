// Jobs are a separate projection: never mix them into conversation or session interrupt state.
(() => {
  const JOB_KEYS = new Set(["job_id", "session_id", "kind", "label", "state", "started_at", "ended_at", "stop_capability", "revision"]);
  const validJob = (job) => job && typeof job.job_id === "string" && job.job_id.length > 0
    && Object.keys(job).every(key => JOB_KEYS.has(key))
    && typeof job.session_id === "string" && typeof job.kind === "string"
    && typeof job.label === "string" && typeof job.state === "string"
    && typeof job.started_at === "number" && Number.isFinite(job.started_at)
    && (job.ended_at === undefined || (typeof job.ended_at === "number" && Number.isFinite(job.ended_at)))
    && typeof job.stop_capability === "boolean" && Number.isSafeInteger(job.revision);
  const snapshot = (projection) => {
    if (!projection || !Number.isSafeInteger(projection.revision) || !Array.isArray(projection.items)
        || !projection.items.every(validJob)) return null;
    const items = new Map();
    for (const item of projection.items) {
      if (items.has(item.job_id)) return null;
      items.set(item.job_id, item);
    }
    return { revision: projection.revision, items };
  };
  const delta = (current, event) => {
    if (!current || !event || !Number.isSafeInteger(event.revision) || event.revision !== current.revision + 1
        || !Array.isArray(event.upsert) || !Array.isArray(event.remove)) return null;
    const removed = new Set(event.remove);
    if ([...removed].some(id => typeof id !== "string") || removed.size !== event.remove.length
        || event.upsert.some(job => !validJob(job) || removed.has(job.job_id))) return null;
    const items = new Map(current.items);
    for (const id of removed) items.delete(id);
    for (const item of event.upsert) items.set(item.job_id, item);
    return { revision: event.revision, items };
  };
  const api = Object.freeze({ validJob, snapshot, delta });
  if (typeof window !== "undefined") window.FreehandBackgroundJobs = api;
  if (typeof module !== "undefined" && module.exports) module.exports = api;
})();
