#!/usr/bin/env python3
"""Linux process/IPC regression; uses existing binaries, never invokes Cargo.

Run: python3 scripts/test_monitor_restart.py
FREEHAND_BIN and FREEHAND_REPORT_BIN may override the debug binaries.
The timeout trigger is sent directly over the documented IPC, not by an agent.
"""
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get('FREEHAND_BIN', ROOT / 'target/debug/freehand')).resolve()
REPORT = Path(os.environ.get('FREEHAND_REPORT_BIN', ROOT / 'target/debug/freehand-gap-report')).resolve()


def wait_for(fn, seconds, description):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if fn():
            return
        time.sleep(.05)
    raise AssertionError('timed out waiting for ' + description)


def alive(pid):
    try:
        return Path(f'/proc/{pid}/stat').read_text().split(') ')[1][0] != 'Z'
    except FileNotFoundError:
        return False


def stop(pid, marker):
    if not pid or not alive(pid):
        return
    cmd = Path(f'/proc/{pid}/cmdline').read_bytes().replace(b'\0', b' ')
    assert os.fsencode(marker) in cmd, 'refusing to signal unrelated process'
    os.kill(pid, signal.SIGKILL)
    wait_for(lambda: not alive(pid), 5, 'monitor exit')


def ready(path):
    try:
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(.2)
            client.connect(str(path))
        return True
    except OSError:
        return False


def request(path, payload):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(3)
        sock.connect(str(path))
        sock.sendall(json.dumps(payload).encode() + b'\n')
        with sock.makefile('rb') as stream:
            return json.loads(stream.readline())


def report(log):
    run = subprocess.run([str(REPORT), '--health'], input=log.read_bytes(),
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
    return json.loads(run.stdout)


def metric(r, key, healthy, unknown, denominator, rate):
    v = r[key]
    assert (v['healthy'], v['failed'], v['unknown'], v['censored'],
            v['valid_denominator'], v['health_rate']) == (healthy, 0, unknown, 0, denominator, rate), (key, v)


def main():
    assert sys.platform == 'linux' and hasattr(time, 'CLOCK_BOOTTIME'), 'Linux CLOCK_BOOTTIME required'
    assert BIN.is_file() and REPORT.is_file(), 'existing binaries required; no build is performed'
    with tempfile.TemporaryDirectory(prefix='fh-monitor-restart-') as tmp:
        root = Path(tmp)
        logs = root / 'logs'
        logs.mkdir(mode=0o700)
        sock = root / 'monitor.sock'
        log = logs / 'health-events.jsonl'
        identity = {'id': None, 'probes': 0}

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path != '/health' or identity['id'] is None:
                    self.send_error(503)
                    return
                body = json.dumps({'instance_id': identity['id']}).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                identity['probes'] += 1

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        pids = []
        try:
            def start():
                result = subprocess.run([str(BIN), 'health-monitor', 'start', '--socket', str(sock),
                                         '--log-dir', str(logs)], capture_output=True, text=True, check=True)
                pid = json.loads(result.stdout)['pid']
                pids.append(pid)
                wait_for(lambda: alive(pid) and ready(sock), 5, 'monitor start')
                return pid

            first = start()
            reg = request(sock, {'op': 'register', 'endpoint': f'http://127.0.0.1:{server.server_port}/health'})
            assert reg['ok'] and reg['status'] == 'registered', reg
            identity['id'] = reg['instance_id']
            baseline = request(sock, {'op': 'baseline', 'instance_id': identity['id']})
            assert baseline['ok'] and baseline['status'] == 'baseline_confirmed', baseline
            trigger = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
            observe = {'op': 'observe', 'instance_id': identity['id'],
                       'triggered_at_unix_nanos': time.time_ns(), 'triggered_at_boot_nanos': trigger}
            ack = request(sock, observe)
            assert ack['ok'] and ack['status'] == 'scheduled', ack
            initial = report(log)
            assert initial['recorded_timeouts'] == 1 and initial['eligible_instances'] == 1, initial
            print('Timeout acknowledged and present in durable log; waiting for 1s sample.', flush=True)
            wait_for(lambda: report(log)['at_1s']['healthy'] == 1, 6, '1s sample')
            before = report(log)
            metric(before, 'at_1s', 1, 0, 1, 1.0)
            metric(before, 'at_10s', 0, 1, 0, None)
            # Bind a separate call while online; lose only its timeout delivery.
            reg2 = request(sock, {'op': 'register', 'endpoint': f'http://127.0.0.1:{server.server_port}/health'})
            assert reg2['ok'] and reg2['instance_id'] != identity['id'], reg2
            identity['id'] = reg2['instance_id']
            baseline2 = request(sock, {'op': 'baseline', 'instance_id': identity['id']})
            assert baseline2['ok'] and baseline2['status'] == 'baseline_confirmed', baseline2
            lost = {'op': 'observe', 'instance_id': identity['id'],
                    'triggered_at_unix_nanos': time.time_ns(),
                    'triggered_at_boot_nanos': time.clock_gettime_ns(time.CLOCK_BOOTTIME)}
            stop(first, str(sock))
            saved = log.read_bytes()
            try:
                request(sock, lost)
            except (OSError, TimeoutError):
                pass
            else:
                raise AssertionError('offline observe unexpectedly succeeded')
            assert log.read_bytes() == saved, 'offline delivery changed log'
            print('Monitor killed; offline request failed without creating a receipt.', flush=True)
            second = start()
            for stale in (observe, lost):
                old = request(sock, stale)
                assert not old['ok'] and old['error'] == 'unknown_instance', old
            remaining = (trigger + 11_000_000_000 - time.clock_gettime_ns(time.CLOCK_BOOTTIME)) / 1e9
            if remaining > 0:
                time.sleep(remaining)
            assert alive(second), 'restarted monitor exited'
            assert log.read_bytes() == saved, 'restart or missing request fabricated records'
            after = report(log)
            assert after['recorded_timeouts'] == 1 and after['eligible_instances'] == 1, after
            assert after['global_completeness_unknown'] is True and after['overall_coverage'] is None, after
            metric(after, 'at_1s', 1, 0, 1, 1.0)
            for key in ('at_10s', 'at_60s', 'joint'):
                metric(after, key, 0, 1, 0, None)
            assert identity['probes'] >= 2, identity
            print('REPORT ' + json.dumps(after, sort_keys=True))
            print('PASS: persisted 1s result survived; missing windows and offline delivery remain unknown.')
        finally:
            for pid in pids:
                stop(pid, str(sock))
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


if __name__ == '__main__':
    main()
