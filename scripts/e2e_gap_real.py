#!/usr/bin/env python3
"""Linux end-to-end exercise using existing binaries; no cargo or external services."""
import base64, json, os, pathlib, re, shlex, signal, socketserver, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = pathlib.Path(__file__).resolve().parents[1]
BIN = pathlib.Path(os.environ.get('FREEHAND_BIN', ROOT / 'target/debug/freehand')).resolve()
REPORT = pathlib.Path(os.environ.get('FREEHAND_REPORT_BIN', ROOT / 'target/debug/freehand-gap-report')).resolve()

def check(ok, message):
    if not ok: raise AssertionError(message)

def wait_for(fn, seconds, what):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            result = fn()
            if result: return result
        except (FileNotFoundError, ConnectionError, json.JSONDecodeError): pass
        time.sleep(.1)
    raise AssertionError('timed out waiting for ' + what)

def alive(pid):
    try:
        return pathlib.Path(f'/proc/{pid}/stat').read_text().split(') ')[1][0] != 'Z'
    except (FileNotFoundError, ProcessLookupError): return False

def terminate_ours(pid, marker):
    if not pid: return
    try:
        cmd = pathlib.Path(f'/proc/{pid}/cmdline').read_bytes().replace(b'\0', b' ').decode(errors='replace')
        if marker in cmd: os.kill(pid, signal.SIGTERM)
    except (FileNotFoundError, ProcessLookupError): pass

SERVICE = '''import http.server, json, os, pathlib, sys\np=pathlib.Path(sys.argv[1])\nclass H(http.server.BaseHTTPRequestHandler):\n def do_GET(self):\n  if self.path != "/health": self.send_error(404); return\n  try: data=json.dumps({"instance_id":(p/"id").read_text().strip()}).encode()\n  except FileNotFoundError: self.send_error(503); return\n  self.send_response(200); self.send_header("Content-Length",str(len(data))); self.end_headers(); self.wfile.write(data)\n  with (p/"probes").open("a") as f: f.write(str(__import__("time").monotonic())+"\\n")\n def log_message(self,*a): pass\ns=http.server.HTTPServer(("127.0.0.1",0),H)\n(p/"port").write_text(str(s.server_port))\ns.serve_forever()\n'''

def main():
    check(sys.platform == 'linux', 'requires Linux')
    check(BIN.is_file() and REPORT.is_file(), 'existing debug binaries required; do not build concurrently')
    with tempfile.TemporaryDirectory(prefix='fh-e2e-') as td:
        p = pathlib.Path(td); os.chmod(p, 0o700)
        home=p/'home'; home.mkdir(mode=0o700); logs=p/'health'; logs.mkdir(mode=0o700)
        (home/'config.json').write_text(json.dumps({'workdir':str(p),'tool_output_max_chars':2000}))
        (p/'service.py').write_text(SERVICE)
        sock=p/'monitor.sock'; archive=p/'archive.jsonl'; metrics=p/'metrics.jsonl'; intents=p/'delivery-intents.jsonl'
        monitor = service = child = None; agent = None; server = None
        try:
            start=subprocess.run([str(BIN),'health-monitor','start','--socket',str(sock),'--log-dir',str(logs)],capture_output=True,text=True,check=True)
            monitor=json.loads(start.stdout)['pid']; wait_for(lambda:sock.exists(),5,'monitor socket')
            q=shlex.quote; b=q(str(BIN)); d=q(str(p)); s=q(str(sock))
            cmd=f'''set -eu
setsid python3 {q(str(p/'service.py'))} {d} > {q(str(p/'service.log'))} 2>&1 < /dev/null &
echo $! > {q(str(p/'service.pid'))}
for i in $(seq 1 100); do test -s {q(str(p/'port'))} && break; sleep 0.05; done
port=$(cat {q(str(p/'port'))})
{b} health-monitor register --socket {s} --endpoint "http://127.0.0.1:$port/health" > {q(str(p/'registration'))}
python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["instance_id"])' {q(str(p/'registration'))} > {q(str(p/'id'))}
{b} health-monitor baseline --socket {s} --instance-id "$(cat {q(str(p/'id'))})" > {q(str(p/'baseline'))}
echo $$ > {q(str(p/'child.pid'))}
echo BASELINE_READY
sleep 300
'''
            state={'n':0, 'snapshot':None, 'pages':[], 'results':[]}
            class Handler(BaseHTTPRequestHandler):
                def log_message(self,*args): pass
                def do_POST(self):
                    try:
                        request=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                        messages=request['messages']; n=state['n']; state['n']+=1
                        tools=[m for m in messages if m.get('role')=='tool']
                        result=tools[-1].get('content','') if tools else ''
                        if not isinstance(result,str): result=json.dumps(result)
                        state['results'].append(result)
                        if n==0: name='bash'; args={'command':cmd,'timeout_s':4}
                        elif n==1:
                            check('BASELINE_READY' in result and ('timeout' in result.lower() or 'timed out' in result.lower()),'missing real timeout result: '+result[-1200:])
                            name='bash'; args={'command':"python3 -c 'print(\"abcdefghijklmnopqrstuvwxyz0123456789\" * 4000)'",'timeout_s':10}
                        elif n==2:
                            match=re.search(r'Captured output snapshot: ([0-9a-f]{32})',result); check(match, 'snapshot missing: '+result[-1000:]); state['snapshot']=match.group(1)
                            name='read_output_snapshot'; args={'snapshot_id':state['snapshot'],'offset':0,'max_bytes':64}
                        elif n in (3,4):
                            page=json.loads(result); data=base64.b64decode(page['data_base64'],validate=True); check(len(data)==64 and page['next_offset']==64*(n-2) and not page['eof'],'bad snapshot page'); state['pages'].append(data)
                            name='read_output_snapshot'; args={'snapshot_id':state['snapshot'],'offset':page['next_offset'],'max_bytes':64} if n==3 else {'snapshot_id':state['snapshot'],'offset':0,'max_bytes':16385}
                        elif n==5:
                            check('invalid' in result.lower() or 'unavailable' in result.lower(),'expected rejected read: '+result)
                            # Keep the real agent runtime alive until its detached sender has finished.
                            def delivery_ready():
                                records=[json.loads(line) for line in intents.read_text().splitlines()]
                                if not any(r['state']=='delivered' for r in records): return False
                                health=[json.loads(line) for line in (logs/'health-events.jsonl').read_text().splitlines()]
                                return any(r['slot']=='timeout' for r in health)
                            wait_for(delivery_ready,8,'sender and receiver delivery records')
                            name=None; args=None
                        else: raise AssertionError('unexpected model request')
                        msg={'role':'assistant','content':'Done' if name is None else None}
                        if name: msg['tool_calls']=[{'id':f'call_{n}','type':'function','function':{'name':name,'arguments':json.dumps(args)}}]
                        body=json.dumps({'id':'mock','object':'chat.completion','model':'mock','choices':[{'index':0,'message':msg,'finish_reason':'tool_calls' if name else 'stop'}],'usage':{'prompt_tokens':10,'completion_tokens':10,'total_tokens':20}}).encode()
                        self.send_response(200); self.send_header('Content-Type','application/json'); self.send_header('Content-Length',str(len(body))); self.end_headers(); self.wfile.write(body)
                    except Exception as e:
                        state['error']=repr(e); self.send_error(500,str(e))
            class Server(socketserver.ThreadingMixIn,HTTPServer): daemon_threads=True
            server=Server(('127.0.0.1',0),Handler); threading.Thread(target=server.serve_forever,daemon=True).start()
            env={'PATH':os.environ.get('PATH','/usr/bin:/bin'), 'LANG':'C.UTF-8'}; env.update(HOME=str(p),FREEHAND_HOME=str(home),FREEHAND_HEALTH_MONITOR_SOCKET=str(sock),FREEHAND_GAP_ARCHIVE_FILE=str(archive),FREEHAND_GAP_METRICS_FILE=str(metrics),MOCK_API_KEY='test',NO_PROXY='127.0.0.1,localhost')
            agent=subprocess.Popen([str(BIN),'--provider','openai-chat','--api-base',f'http://127.0.0.1:{server.server_port}/v1','--api-key-env','MOCK_API_KEY','--model','mock','--json','-p','Execute the requested verification.'],cwd=p,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,start_new_session=True)
            out,err=agent.communicate(timeout=45)
            check(agent.returncode==0 and state.get('error') is None and state['n']==6, f'agent failed rc={agent.returncode}, mock={state.get("error")}, requests={state["n"]}, stderr={err[-3000:]}, stdout={out[-3000:]}')
            service=int((p/'service.pid').read_text()); child=int((p/'child.pid').read_text())
            check((b'abcdefghijklmnopqrstuvwxyz0123456789' in b''.join(state['pages'])), 'snapshot pages have unexpected bytes')
            check(json.loads((p/'registration').read_text())['instance_id']==(p/'id').read_text().strip(), 'service identity differs from registration')
            check(json.loads((p/'baseline').read_text()).get('status')=='baseline_confirmed','baseline not confirmed')
            check(re.fullmatch('[0-9a-f]{32}',(p/'id').read_text().strip()),'bad random identity')
            check(alive(service) and not alive(child), 'service did not survive or bash child not cleaned')
            print('Agent complete: real timeout, bash child cleaned, detached service alive; snapshot pages and rejection verified.',flush=True)
            def report(mode, file):
                return json.loads(subprocess.run([str(REPORT),mode],input=file.read_bytes(),stdout=subprocess.PIPE,stderr=subprocess.PIPE,check=True).stdout)
            ar=report('--archive',archive)
            check(ar['snapshot_captures_observed']>=1 and ar['snapshot_read_successes_observed']>=2 and ar['snapshot_read_rejections_observed']>=1, 'archive counts: '+str(ar))
            hf=logs/'health-events.jsonl'
            print('Waiting for independent 1s/10s/60s monitor samples...',flush=True)
            hr=wait_for(lambda:(lambda x: x if all(x[k]['health_rate'] is not None for k in ('at_1s','at_10s','at_60s')) else None)(report('--health',hf)),75,'all health samples')
            check(hr['recorded_timeouts']==1 and hr['eligible_instances']==1 and all(hr[k]['healthy']==1 and hr[k]['health_rate']==1.0 for k in ('at_1s','at_10s','at_60s','joint')), 'health report: '+str(hr))
            dr=json.loads(subprocess.run([str(REPORT),'--delivery','--health-log',str(hf)],input=intents.read_bytes(),stdout=subprocess.PIPE,stderr=subprocess.PIPE,check=True).stdout)
            check((dr['intents'],dr['delivered'],dr['lost'],dr['unknown'])==(1,1,0,0), 'delivery report: '+str(dr))
            check(len(dr['events'])==1 and dr['events'][0]['status']=='delivered' and dr['events'][0]['receiver_timeout'] is True, 'delivery event: '+str(dr))
            check(alive(service) and not alive(child),'process state changed')
            check(len((p/'probes').read_text().splitlines())>=4,'expected baseline plus three real service probes')
            print('HEALTH_REPORT '+json.dumps(hr,sort_keys=True)); print('ARCHIVE_REPORT '+json.dumps(ar,sort_keys=True)); print('DELIVERY_REPORT '+json.dumps(dr,sort_keys=True)); print('PASS')
        finally:
            if agent and agent.poll() is None:
                os.killpg(agent.pid,signal.SIGKILL); agent.wait()
            if service is None and (p/'service.pid').exists(): service=int((p/'service.pid').read_text())
            if child is None and (p/'child.pid').exists(): child=int((p/'child.pid').read_text())
            terminate_ours(service,str(p/'service.py')); terminate_ours(monitor,str(sock))
            # The child belongs to the bash process group; never kill an unrelated reused PID.
            if child and alive(child):
                try:
                    environ=pathlib.Path(f'/proc/{child}/environ').read_bytes().split(b'\0')
                    if f'FREEHAND_HOME={home}'.encode() in environ: os.kill(child, signal.SIGKILL)
                except (FileNotFoundError, ProcessLookupError): pass
            if server: server.shutdown(); server.server_close()

if __name__=='__main__': main()
