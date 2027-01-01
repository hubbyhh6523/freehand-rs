#!/usr/bin/env python3
"""Linux real-agent/monitor delivery scenarios; uses existing binaries, never Cargo.

Run: python3 scripts/test_delivery_scenarios.py
FREEHAND_BIN and FREEHAND_REPORT_BIN may select compatible existing binaries.
All HTTP listeners are loopback; all IPC and logs live in private temporary dirs.
"""
import json
import os
from pathlib import Path
import shlex
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get('FREEHAND_BIN', ROOT / 'target/debug/freehand')).resolve()
REPORT = Path(os.environ.get('FREEHAND_REPORT_BIN', ROOT / 'target/debug/freehand-gap-report')).resolve()


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def wait_for(fn, seconds, description):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = fn()
        if result:
            return result
        time.sleep(.05)  # polling interval, never evidence of an outcome
    raise AssertionError('timed out waiting for ' + description)


def alive(pid):
    try:
        return Path(f'/proc/{pid}/stat').read_text().split(') ')[1][0] != 'Z'
    except (FileNotFoundError, ProcessLookupError):
        return False


def stop_monitor(pid, marker):
    if not pid or not alive(pid):
        return
    try:
        cmd = Path(f'/proc/{pid}/cmdline').read_bytes().replace(b'\0', b' ')
        check(os.fsencode(marker) in cmd, 'refusing to signal unrelated process')
        os.kill(pid, signal.SIGKILL)
    except (FileNotFoundError, ProcessLookupError):
        return
    wait_for(lambda: not alive(pid), 5, 'monitor exit')


def request(path, payload):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(3)
        sock.connect(str(path))
        sock.sendall(json.dumps(payload).encode() + b'\n')
        with sock.makefile('rb') as stream:
            return json.loads(stream.readline())


def ready(path):
    try:
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(.2)
            sock.connect(str(path))
        return True
    except OSError:
        return False


def lines(path):
    try:
        raw = path.read_bytes()
        if raw and not raw.endswith(b'\n'):
            return None
        return [json.loads(line) for line in raw.splitlines()]
    except (FileNotFoundError, json.JSONDecodeError):
        return None


def delivery(intent, health):
    try:
        result = subprocess.run([str(REPORT), '--delivery', '--health-log', str(health)],
                                input=intent.read_bytes(), capture_output=True, timeout=5)
    except FileNotFoundError:
        return None
    # A writer may be in the middle of an append; only a valid report is evidence.
    if result.returncode:
        return None
    return json.loads(result.stdout)


def run_scenario(mode):
    with tempfile.TemporaryDirectory(prefix='fh-delivery-') as temp:
        root = Path(temp)
        os.chmod(root, 0o700)
        home = root / 'home'
        logs = root / 'health'
        home.mkdir(mode=0o700)
        logs.mkdir(mode=0o700)
        (home / 'config.json').write_text(json.dumps({'workdir': str(root)}))
        monitor_sock = root / 'monitor.sock'
        agent_sock = monitor_sock if mode == 'lost' else root / 'agent.sock'
        intent = root / 'delivery-intents.jsonl'  # default socket parent, no override
        health = logs / 'health-events.jsonl'
        child_pid = root / 'child.pid'
        state = {'requests': 0, 'error': None, 'timeout': None, 'timeout_closed': threading.Event()}
        release = threading.Event()
        pids = []
        agent = proxy = mock = service = None
        proxy_thread = mock_thread = service_thread = None

        class Health(BaseHTTPRequestHandler):
            def do_GET(self):
                try:
                    check(self.path == '/health', 'unexpected probe path')
                    instance = (root / 'id').read_text().strip()
                    body = json.dumps({'instance_id': instance}).encode()
                    self.send_response(200)
                    self.send_header('Content-Length', str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                except (FileNotFoundError, AssertionError):
                    self.send_error(503)

            def log_message(self, *args):
                pass

        try:
            service = ThreadingHTTPServer(('127.0.0.1', 0), Health)
            service_thread = threading.Thread(target=service.serve_forever, daemon=True)
            service_thread.start()

            def start_monitor():
                result = subprocess.run([str(BIN), 'health-monitor', 'start', '--socket', str(monitor_sock),
                                         '--log-dir', str(logs)], capture_output=True, text=True,
                                        check=True, timeout=10)
                pid = json.loads(result.stdout)['pid']
                pids.append(pid)
                wait_for(lambda: alive(pid) and ready(monitor_sock), 5, 'monitor start')
                return pid

            first = start_monitor()
            if mode != 'lost':
                class Proxy(socketserver.BaseRequestHandler):
                    def handle(self):
                        try:
                            self.request.settimeout(5)
                            with self.request.makefile('rb') as stream:
                                raw = stream.readline(8193)
                            if not raw:  # readiness connection
                                return
                            check(raw.endswith(b'\n') and len(raw) <= 8192, 'invalid proxy request')
                            obj = json.loads(raw)
                            if obj['op'] == 'timeout':
                                state['timeout'] = obj
                                if mode == 'ack_lost':
                                    # Write to the actual monitor then immediately close, without reading.
                                    with socket.socket(socket.AF_UNIX) as upstream:
                                        upstream.settimeout(3)
                                        upstream.connect(str(monitor_sock))
                                        upstream.sendall(raw)
                                # Close the agent connection without returning an acknowledgement.
                                state['timeout_closed'].set()
                                return
                            with socket.socket(socket.AF_UNIX) as upstream:
                                upstream.settimeout(3)
                                upstream.connect(str(monitor_sock))
                                upstream.sendall(raw)
                                with upstream.makefile('rb') as response:
                                    answer = response.readline(8193)
                            self.request.sendall(answer)
                        except Exception as exc:
                            state['error'] = repr(exc)

                class ProxyServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
                    daemon_threads = True

                proxy = ProxyServer(str(agent_sock), Proxy)
                os.chmod(agent_sock, 0o600)
                proxy_thread = threading.Thread(target=proxy.serve_forever, daemon=True)
                proxy_thread.start()

            q = shlex.quote
            command = f'''set -eu
{q(str(BIN))} health-monitor register --socket {q(str(agent_sock))} --endpoint http://127.0.0.1:{service.server_port}/health > {q(str(root / 'reg'))}
python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["instance_id"])' {q(str(root / 'reg'))} > {q(str(root / 'id'))}
{q(str(BIN))} health-monitor baseline --socket {q(str(agent_sock))} --instance-id "$(cat {q(str(root / 'id'))})" > {q(str(root / 'baseline'))}
echo $$ > {q(str(child_pid))}
echo BASELINE_READY
exec sleep 300
'''

            class Mock(BaseHTTPRequestHandler):
                def log_message(self, *args):
                    pass

                def do_POST(self):
                    try:
                        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                        n = state['requests']
                        state['requests'] += 1
                        if n == 0:
                            msg = {'role': 'assistant', 'content': None, 'tool_calls': [
                                {'id': 'test_call', 'type': 'function', 'function': {'name': 'bash',
                                 'arguments': json.dumps({'command': command, 'timeout_s': 6})}}]}
                        elif n == 1:
                            tools = [m for m in req['messages'] if m.get('role') == 'tool']
                            result = str(tools[-1]['content'])
                            check('BASELINE_READY' in result and ('timeout' in result.lower() or 'timed out' in result.lower()),
                                  'missing real bash timeout: ' + result[-1000:])
                            check(release.wait(15), 'controller did not release mock response')
                            msg = {'role': 'assistant', 'content': 'Done'}
                        else:
                            raise AssertionError('unexpected mock request')
                        body = json.dumps({'id': 'mock', 'object': 'chat.completion', 'model': 'mock',
                                           'choices': [{'index': 0, 'message': msg, 'finish_reason': 'tool_calls' if n == 0 else 'stop'}],
                                           'usage': {'prompt_tokens': 10, 'completion_tokens': 10, 'total_tokens': 20}}).encode()
                        self.send_response(200)
                        self.send_header('Content-Type', 'application/json')
                        self.send_header('Content-Length', str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                    except Exception as exc:
                        state['error'] = repr(exc)
                        self.send_error(500)

            mock = ThreadingHTTPServer(('127.0.0.1', 0), Mock)
            mock_thread = threading.Thread(target=mock.serve_forever, daemon=True)
            mock_thread.start()
            env = {'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'LANG': 'C.UTF-8',
                   'HOME': str(root), 'FREEHAND_HOME': str(home), 'FREEHAND_HEALTH_MONITOR_SOCKET': str(agent_sock),
                   'MOCK_API_KEY': 'test', 'NO_PROXY': '127.0.0.1,localhost'}
            agent = subprocess.Popen([str(BIN), '--provider', 'openai-chat', '--api-base',
                                      f'http://127.0.0.1:{mock.server_port}/v1', '--api-key-env', 'MOCK_API_KEY',
                                      '--model', 'mock', '--json', '-p', 'Execute the requested verification.'],
                                     cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                     text=True, start_new_session=True)
            wait_for(lambda: child_pid.exists() or (agent.poll() is not None and state.get('error')), 5, 'baseline')
            check(child_pid.exists(), f'baseline failed: {state}')
            check(json.loads((root / 'baseline').read_text())['status'] == 'baseline_confirmed', 'baseline not confirmed')
            if mode == 'lost':
                stop_monitor(first, monitor_sock)

            expected = {'lost': 'lost', 'unknown': 'unknown', 'ack_lost': 'delivered'}[mode]
            def completed():
                report = delivery(intent, health)
                if report and report['intents'] == 1 and report[expected] == 1:
                    return report
                return None
            try:
                report = wait_for(completed, 12, f'{mode} delivery evidence')
            except AssertionError as exc:
                raise AssertionError(f'{exc}; requests={state["requests"]}, error={state["error"]}, timeout={state["timeout"]}; agent_rc={agent.poll()}; intents={lines(intent)}; health={lines(health)}; report={delivery(intent, health)}') from exc
            event = report['events'][0]
            check((report['intents'], report['delivered'], report['lost'], report['unknown']) ==
                  (1, int(expected == 'delivered'), int(expected == 'lost'), int(expected == 'unknown')), str(report))
            check(len(report['events']) == 1 and event['status'] == expected and
                  event['receiver_timeout'] == (mode == 'ack_lost'), str(report))
            check(event['sender_state'] == ('lost' if mode == 'lost' else 'intent'), str(report))
            check(report['delivery_loss_rate'] == ({'lost': 1.0, 'unknown': None, 'ack_lost': 0.0}[mode]), str(report))
            check(report['overall_coverage'] is None and report['overall_completeness_unknown'], str(report))
            intent_records = lines(intent)
            check(intent_records and intent_records[0]['state'] == 'intent', 'missing persisted intent')
            if mode != 'lost':
                sent = wait_for(lambda: state['timeout'], 3, 'captured timeout request')
                check(sent['call_token'] == event['event'], 'intent and socket token differ')
                check(state['timeout_closed'].wait(3), 'proxy did not finish handling timeout')
            if mode == 'ack_lost':
                def timeout_rows():
                    records = lines(health)
                    if records is None:
                        return None
                    return [r for r in records if r['slot'] == 'timeout' and bytes(r['event']).hex() == event['event']]
                check(len(wait_for(timeout_rows, 3, 'persisted monitor timeout')) == 1, 'duplicate timeout')
                ack = request(monitor_sock, sent)
                check(ack.get('ok') and ack.get('status') == 'scheduled', f'pre-restart duplicate: {ack}')
                check(len(timeout_rows()) == 1, 'pre-restart retry duplicated receipt')
                stop_monitor(first, monitor_sock)
                start_monitor()
                ack = request(monitor_sock, sent)  # exact token AND exact boot timestamp
                check(ack.get('ok') and ack.get('status') == 'scheduled', f'post-restart duplicate: {ack}')
                check(len(timeout_rows()) == 1, 'post-restart retry duplicated receipt')
                changed = dict(sent, triggered_at_boot_nanos=sent['triggered_at_boot_nanos'] + 1)
                conflict = request(monitor_sock, changed)
                check(not conflict.get('ok') and conflict.get('error') == 'delivery_unknown', f'changed payload accepted: {conflict}')
                check(len(timeout_rows()) == 1, 'conflicting retry changed receipt')
                report = delivery(intent, health)
                check(report and report['delivered'] == 1 and report['events'][0]['status'] == 'delivered', str(report))
            release.set()
            out, err = agent.communicate(timeout=15)
            check(agent.returncode == 0 and state['requests'] == 2 and state['error'] is None,
                  f'agent failed rc={agent.returncode}, state={state}, stderr={err[-2000:]}, stdout={out[-2000:]}')
            check(not alive(int(child_pid.read_text())), 'timed-out bash child still alive')
            report = delivery(intent, health)
            check(report and report['intents'] == 1 and report[expected] == 1 and
                  report['events'][0]['status'] == expected, 'final delivery report: ' + str(report))
            print(mode.upper() + '_REPORT ' + json.dumps(report, sort_keys=True), flush=True)
        finally:
            release.set()
            if agent and agent.poll() is None:
                os.killpg(agent.pid, signal.SIGKILL)
                agent.wait(timeout=5)
            if child_pid.exists():
                pid = int(child_pid.read_text())
                if alive(pid):
                    try:
                        environ = Path(f'/proc/{pid}/environ').read_bytes().split(b'\0')
                        if f'FREEHAND_HOME={home}'.encode() in environ:
                            os.kill(pid, signal.SIGKILL)
                    except (FileNotFoundError, ProcessLookupError):
                        pass
            for pid in pids:
                stop_monitor(pid, monitor_sock)
            for server, thread in ((proxy, proxy_thread), (mock, mock_thread), (service, service_thread)):
                if server:
                    server.shutdown()
                    server.server_close()
                if thread:
                    thread.join(timeout=5)


def main():
    check(sys.platform == 'linux', 'requires Linux')
    check(BIN.is_file() and REPORT.is_file(), 'existing compatible binaries required; no Cargo build is performed')
    for mode in ('lost', 'unknown', 'ack_lost'):
        print('Running ' + mode, flush=True)
        run_scenario(mode)
    print('PASS: lost, unknown and lost-ack/restart delivered events verified.')


if __name__ == '__main__':
    main()
