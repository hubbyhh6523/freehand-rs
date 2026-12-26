import json, sys, time, statistics
sys.path.insert(0, '/freehand-rs/bench')
import bench_restore as br

sid = 'bench100k'
path = f'/api/sessions/{sid}'
targets = {
    'before': ('/tmp/freehand-before', '/tmp/freehand-opt-A', 18741),
    'after':  ('/tmp/freehand-after',  '/tmp/freehand-opt-B', 18742),
}
N = 20
cold = {k: {'total': [], 'boot': [], 'get': []} for k in targets}
peaks = {k: [] for k in targets}
body_len = hist_len = None

for i in range(N):
    order = ['before', 'after'] if i % 2 == 0 else ['after', 'before']
    for name in order:
        binary, home, port = targets[name]
        proc, boot_ms = br.start(binary, home, port)
        t0 = time.perf_counter()
        status, body, get_ms = br.get(port, path)
        total = boot_ms + get_ms
        assert status == 200, (name, status, body[:200])
        data = json.loads(body)
        body_len, hist_len = len(body), len(data['history'])
        peak = br.vmhwm_kb(proc.pid)
        proc.terminate(); proc.wait(timeout=10)
        cold[name]['total'].append(total)
        cold[name]['boot'].append(boot_ms)
        cold[name]['get'].append(get_ms)
        peaks[name].append(peak)
        print(f"cold {i+1}/{N} {name}: total={total:.0f}ms boot={boot_ms:.0f} get={get_ms:.0f} rss_peak={peak}kB", flush=True)

# warm: both servers alive, alternate requests
procs = {}
for name, (binary, home, port) in targets.items():
    procs[name], _ = br.start(binary, home, port)
    st, _, _ = br.get(port, path)
    assert st == 200
warm = {k: [] for k in targets}
for i in range(N):
    order = ['before', 'after'] if i % 2 == 0 else ['after', 'before']
    for name in order:
        port = targets[name][2]
        st, body, ms = br.get(port, path)
        assert st == 200
        assert len(body) == body_len
        warm[name].append(ms)
        print(f"warm {i+1}/{N} {name}: get={ms:.0f}ms", flush=True)
warm_peak = {name: br.vmhwm_kb(procs[name].pid) for name in procs}
for p in procs.values():
    p.terminate(); p.wait(timeout=10)

print(json.dumps({
    'runs': N, 'response_bytes': body_len, 'history_entries': hist_len,
    'cold_total': {k: br.stats(v['total']) for k, v in cold.items()},
    'cold_boot_to_ping': {k: br.stats(v['boot']) for k, v in cold.items()},
    'cold_first_get': {k: br.stats(v['get']) for k, v in cold.items()},
    'warm_get': {k: br.stats(v) for k, v in warm.items()},
    'cold_rss_peak_kb_max': {k: max(x for x in v if x) for k, v in peaks.items()},
    'warm_rss_peak_kb': warm_peak,
}, indent=1))
