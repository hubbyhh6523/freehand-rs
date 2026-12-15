#!/usr/bin/env python3
"""Golden-output hashes for session/export/context endpoints (volatile
asset_ticket stripped). Usage: golden.py <binary> <home> [sid] [port]"""
import hashlib, http.client, json, os, re, subprocess, sys, time

binary, home = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
sid = sys.argv[3] if len(sys.argv) > 3 else "bench100k"
port = int(sys.argv[4]) if len(sys.argv) > 4 else 18742
env = {k: v for k, v in os.environ.items() if "proxy" not in k.lower()}
env.update(FREEHAND_HOME=home, FREEHAND_WEB_TOKEN="bench-token")
proc = subprocess.Popen(
    [binary, "web", "--no-open", "--port", str(port)],
    cwd=os.path.join(home, "proj"), env=env,
    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def get(path):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=180)
    c.request("GET", path, headers={
        "Authorization": "Bearer bench-token",
        "Origin": f"http://127.0.0.1:{port}"})
    r = c.getresponse(); b = r.read(); c.close()
    return r.status, b


try:
    for _ in range(400):
        try:
            if get("/api/ping")[0] == 200:
                break
        except OSError:
            time.sleep(0.05)
    out = {}
    for name, path in [
            ("session", f"/api/sessions/{sid}"),
            ("export_md", f"/api/sessions/{sid}/export?format=md"),
            ("export_html", f"/api/sessions/{sid}/export?format=html"),
            ("context", f"/api/sessions/{sid}/context")]:
        s, b = get(path)
        b2 = re.sub(rb'"asset_ticket":"[^"]*"', b'"asset_ticket":"X"', b)
        # export_html footer carries a minute-resolution export timestamp
        b2 = re.sub(rb"on \d{4}-\d{2}-\d{2} \d{2}:\d{2} ", b"on TS ", b2)
        out[name] = {"status": s, "bytes": len(b),
                     "sha256": hashlib.sha256(b2).hexdigest()}
    print(json.dumps(out, indent=1))
finally:
    proc.terminate(); proc.wait(timeout=10)
