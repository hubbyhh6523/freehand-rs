#!/usr/bin/env python3
"""Endpoint isolation: which part of restore costs what (warm process)."""
import json, os, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from bench_restore import get, start, vmhwm_kb

binary = os.path.abspath(sys.argv[1]); home = os.path.abspath(sys.argv[2])
port = 18742
proc, boot = start(binary, home, port)
print(f"boot_to_ping_ms {boot:.0f} pid {proc.pid}")
proj = os.path.join(home, "proj")
for path in ["/api/ping", f"/api/state?cwd={proj}", "/api/settings",
             "/api/sessions/bench100k", "/api/sessions/bench100k",
             "/api/sessions/bench100k/context",
             "/api/sessions/bench100k/export?format=md"]:
    status, body, ms = get(port, path)
    print(f"{path}\t{status}\t{ms:.0f}ms\t{len(body)}B\trss_peak={vmhwm_kb(proc.pid)}kB")
    if path == "/api/sessions/bench100k":
        t0 = time.perf_counter(); json.loads(body)
        print(f"client_python_json_parse\t{(time.perf_counter()-t0)*1000:.0f}ms")
proc.terminate(); proc.wait(timeout=10)
