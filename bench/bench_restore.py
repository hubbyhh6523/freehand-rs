#!/usr/bin/env python3
"""Measure large-session restore: process start -> history fully returned.

Modes (each run is one sample; --runs N, reports p50/p99/min/max):
  cold   start `freehand web`, wait for /api/ping, GET /api/sessions/<sid>
         until the full body (state+history) is received. Total wall time
         from spawn to last byte is the sample; sub-times recorded too.
  warm   process already running, controller already created; repeat the
         GET. This is history() + JSON serialization only.
  open   process running but controller not yet created is not repeatable
         in one process, so `cold` covers it (first GET creates it).

Also records peak RSS of the server process (/proc/<pid>/status VmHWM).
No proxy env is passed to the child; loopback only.
"""
import argparse, http.client, json, os, statistics, subprocess, sys, time

TOKEN = "benchtoken"

def get(port, path):
    t0 = time.perf_counter()
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    conn.request("GET", path, headers={
        "Authorization": f"Bearer {TOKEN}",
        "Origin": f"http://127.0.0.1:{port}"})
    resp = conn.getresponse()
    body = resp.read()
    dt = (time.perf_counter() - t0) * 1000
    conn.close()
    return resp.status, body, dt

def start(binary, home, port):
    env = {k: v for k, v in os.environ.items() if "proxy" not in k.lower()}
    env.update(FREEHAND_HOME=home, FREEHAND_WEB_TOKEN=TOKEN)
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        [binary, "web", "--no-open", "--port", str(port)],
        cwd=os.path.join(home, "proj"), env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while True:
        try:
            status, _, _ = get(port, "/api/ping")
            if status == 200:
                break
        except OSError:
            pass
        if proc.poll() is not None:
            raise RuntimeError(f"server exited {proc.returncode}")
        time.sleep(0.005)
    return proc, (time.perf_counter() - t0) * 1000

def vmhwm_kb(pid):
    try:
        for line in open(f"/proc/{pid}/status"):
            if line.startswith("VmHWM:"):
                return int(line.split()[1])
    except OSError:
        pass
    return None

def stats(samples):
    s = sorted(samples)
    return {"n": len(s), "p50_ms": round(statistics.median(s), 1),
            "p99_ms": round(s[min(len(s) - 1, int(0.99 * len(s)))], 1),
            "min_ms": round(s[0], 1), "max_ms": round(s[-1], 1),
            "samples_ms": [round(x, 1) for x in samples]}

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", required=True)
    ap.add_argument("--home", required=True)
    ap.add_argument("--sid", default="bench100k")
    ap.add_argument("--runs", type=int, default=20)
    ap.add_argument("--port", type=int, default=18741)
    a = ap.parse_args()
    home = os.path.abspath(a.home)
    a.binary = os.path.abspath(a.binary)
    path = f"/api/sessions/{a.sid}"

    cold, boot, first_get, peaks, body_len, hist_len = [], [], [], [], None, None
    for i in range(a.runs):
        proc, boot_ms = start(a.binary, home, a.port)
        t0 = time.perf_counter()
        status, body, get_ms = get(a.port, path)
        total = boot_ms + get_ms
        assert status == 200, (status, body[:200])
        data = json.loads(body)
        body_len, hist_len = len(body), len(data["history"])
        peaks.append(vmhwm_kb(proc.pid))
        proc.terminate(); proc.wait(timeout=10)
        cold.append(total); boot.append(boot_ms); first_get.append(get_ms)
        print(f"cold {i+1}/{a.runs}: total={total:.0f}ms boot={boot_ms:.0f} "
              f"get={get_ms:.0f} rss_peak={peaks[-1]}kB", file=sys.stderr)

    proc, _ = start(a.binary, home, a.port)
    get(a.port, path)  # create controller, warm caches
    warm = []
    for i in range(a.runs):
        status, body, get_ms = get(a.port, path)
        assert status == 200
        warm.append(get_ms)
        print(f"warm {i+1}/{a.runs}: get={get_ms:.0f}ms", file=sys.stderr)
    warm_peak = vmhwm_kb(proc.pid)
    proc.terminate(); proc.wait(timeout=10)

    print(json.dumps({
        "binary": a.binary, "sid": a.sid,
        "response_bytes": body_len, "history_entries": hist_len,
        "cold_total": stats(cold), "cold_boot_to_ping": stats(boot),
        "cold_first_get": stats(first_get), "warm_get": stats(warm),
        "cold_rss_peak_kb_max": max(p for p in peaks if p),
        "warm_rss_peak_kb": warm_peak}, indent=1))

if __name__ == "__main__":
    main()
