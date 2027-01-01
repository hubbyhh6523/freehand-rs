#!/usr/bin/env python3
"""Linux end-to-end exercise using existing binaries; no cargo or external services."""
import base64, json, os, pathlib, re, shlex, signal, socketserver, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request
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

# The model transport below records tool traffic only in the private temporary
# directory/process. It never prints the model request, response, or tool output.
def reread_scenario(scenario, live):
    with tempfile.TemporaryDirectory(prefix='fh-read-e2e-') as td:
        p = pathlib.Path(td); os.chmod(p, 0o700)
        home=p/'home'; home.mkdir(mode=0o700)
        obs=p/'observations'; obs.mkdir(mode=0o700)
        (home/'config.json').write_text(json.dumps({'workdir': str(p), 'tool_output_max_chars': 2000, 'stream': False}))
        marker='PRIVATE_REREAD_SENTINEL_72a9d8b3'
        fixture=p/'fixture.txt'; fixture.write_text((marker+'\n')*5000)
        cat='/bin/cat -- '+str(fixture)
        # Use bash syntax distinct from literal_cat for the first truncated output.
        first='python3 -c '+shlex.quote('import sys; sys.stdout.write(open('+repr(str(fixture))+').read())')
        state={'requests':[], 'responses':[], 'error':None}
        class Handler(BaseHTTPRequestHandler):
            def log_message(self,*args): pass
            def do_POST(self):
                try:
                    request=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                    state['requests'].append(request)
                    if live:
                        # Request an actual non-streaming completion upstream, then
                        # adapt its message to the agent's streaming Chat protocol.
                        # The upstream receives only the caller-selected credential.
                        streamed=bool(request.get('stream'))
                        upstream_request=dict(request); upstream_request['stream']=False
                        upstream_request.pop('stream_options',None)
                        key=os.environ[os.environ['FREEHAND_E2E_API_KEY_ENV']]
                        url=os.environ['FREEHAND_E2E_API_BASE'].rstrip('/')+'/chat/completions'
                        upstream=urllib.request.Request(url, data=json.dumps(upstream_request).encode(), headers={'Content-Type':'application/json','Authorization':'Bearer '+key}, method='POST')
                        with urllib.request.urlopen(upstream, timeout=120) as response:
                            completion=json.loads(response.read())
                        body=json.dumps(completion).encode()
                        if streamed:
                            choice=completion['choices'][0]; message=choice['message']
                            delta={k:v for k,v in message.items() if k in ('role','content','tool_calls','reasoning_content','reasoning') and v is not None}
                            for i,call in enumerate(delta.get('tool_calls',[])): call['index']=i
                            chunks=[{'id':completion.get('id','live'),'object':'chat.completion.chunk','model':completion.get('model','live'),'choices':[{'index':0,'delta':delta,'finish_reason':None}]},
                                    {'id':completion.get('id','live'),'object':'chat.completion.chunk','model':completion.get('model','live'),'choices':[{'index':0,'delta':{},'finish_reason':choice.get('finish_reason','stop')}], 'usage':completion.get('usage')}]
                            body=(''.join('data: '+json.dumps(chunk)+'\n\n' for chunk in chunks)+'data: [DONE]\n\n').encode()
                    else:
                        n=len(state['requests'])-1
                        tools=[m for m in request['messages'] if m.get('role')=='tool']
                        result=tools[-1].get('content','') if tools else ''
                        if n==0: name='bash'; args={'command':first,'timeout_s':10}
                        elif n==1:
                            match=re.search(r'Captured output snapshot: ([0-9a-f]{32})',result)
                            check(match, 'first output lacks snapshot')
                            state['snapshot']=match.group(1)
                            if scenario=='controlled': name='read_output_snapshot'; args={'snapshot_id':match.group(1),'offset':0,'max_bytes':64}
                            elif scenario=='bash': name='bash'; args={'command':cat,'timeout_s':10}
                            else: name=None; args=None
                        elif n==2 and scenario=='controlled':
                            name='read_output_snapshot'; args={'snapshot_id':state['snapshot'],'offset':0,'max_bytes':16385}
                        elif (n==3 and scenario=='controlled') or (n==2 and scenario=='bash'):
                            name=None; args=None
                        else: raise AssertionError('unexpected model request')
                        msg={'role':'assistant','content':'Done' if name is None else None}
                        if name: msg['tool_calls']=[{'id':f'call_{n}','type':'function','function':{'name':name,'arguments':json.dumps(args)}}]
                        completion={'id':'mock','object':'chat.completion','model':'mock','choices':[{'index':0,'message':msg,'finish_reason':'tool_calls' if name else 'stop'}],'usage':{'prompt_tokens':10,'completion_tokens':10,'total_tokens':20}}
                        body=json.dumps(completion).encode()
                    state['responses'].append(completion)
                    self.send_response(200); self.send_header('Content-Type','text/event-stream' if live and streamed else 'application/json'); self.send_header('Content-Length',str(len(body))); self.end_headers(); self.wfile.write(body)
                except Exception as exc:
                    # Never include server exceptions: they may contain request data or credentials.
                    state['error']=state['error'] or (f'HTTP {exc.code}' if isinstance(exc, urllib.error.HTTPError) else type(exc).__name__); self.send_error(502, 'model transport failed')
        class Server(socketserver.ThreadingMixIn,HTTPServer): daemon_threads=True
        server=Server(('127.0.0.1',0),Handler); threading.Thread(target=server.serve_forever,daemon=True).start()
        prompt=('For this test make exactly the following tool calls in sequence, then stop. '
                'First call bash with command '+first+' and timeout_s 10. ')
        if scenario=='controlled':
            prompt+=('From that result extract its captured output snapshot ID. Call read_output_snapshot '
                     'with that ID, offset 0, max_bytes 64. Then call it again with the same ID, '
                     'offset 0, max_bytes 16385, to test rejection. Do not use any other tools.')
        elif scenario=='bash':
            prompt+='Then call bash with command '+cat+' and timeout_s 10. Do not use any other tools.'
        else: prompt+='Do not call any more tools or read any output snapshot.'
        env={'PATH':os.environ.get('PATH','/usr/bin:/bin'),'LANG':'C.UTF-8','HOME':str(p),
             'FREEHAND_HOME':str(home),'FREEHAND_READ_OBSERVE':'1','FREEHAND_READ_OBSERVE_DIR':str(obs),
             'MOCK_API_KEY':'local-only','NO_PROXY':'127.0.0.1,localhost'}
        model=os.environ.get('FREEHAND_E2E_MODEL','mock') if live else 'mock'
        args=[str(BIN),'--provider','openai-chat','--api-base',f'http://127.0.0.1:{server.server_port}/v1',
              '--api-key-env','MOCK_API_KEY','--model',model,'--json','-p',prompt]
        try:
            process=subprocess.Popen(args,cwd=p,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,start_new_session=True)
            try: stdout,stderr=process.communicate(timeout=240 if live else 45)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid,signal.SIGKILL); process.communicate(); raise AssertionError('agent timed out')
            check(process.returncode==0 and not state['error'], f'agent/model transport failed (exit {process.returncode}, transport {state["error"]})')
            # Gather the actual assistant tool calls and actual tool replies, not the prompt.
            calls=[]; replies={}
            for completion in state['responses']:
                message=completion['choices'][0]['message']
                for call in message.get('tool_calls') or []:
                    calls.append((call['id'],call['function']['name'],json.loads(call['function']['arguments'])))
            for request in state['requests']:
                for message in request['messages']:
                    if message.get('role')=='tool': replies[message['tool_call_id']]=message.get('content','')
            expected={'controlled':['bash','read_output_snapshot','read_output_snapshot'], 'bash':['bash','bash'], 'none':['bash']}[scenario]
            check([c[1] for c in calls]==expected, 'model did not execute the required exact tool sequence')
            check(calls[0][2].get('command')==first, 'initial bash command differs')
            first_result=replies.get(calls[0][0],'')
            match=re.search(r'Captured output snapshot: ([0-9a-f]{32})',first_result)
            check(match is not None, 'initial result lacks snapshot')
            snapshot=match.group(1)
            if scenario=='controlled':
                ok,bad=calls[1][2],calls[2][2]
                check(ok=={'snapshot_id':snapshot,'offset':0,'max_bytes':64} and bad=={'snapshot_id':snapshot,'offset':0,'max_bytes':16385}, 'controlled read arguments differ')
                page=json.loads(replies[calls[1][0]])
                check(base64.b64decode(page['data_base64'],validate=True)==(('$ '+first+'\n').encode()+fixture.read_bytes())[:64] and page['next_offset']==64 and not page['eof'], 'controlled page differs')
                check('unavailable' in replies[calls[2][0]].lower() or 'invalid' in replies[calls[2][0]].lower(), 'oversized page not rejected')
            if scenario=='bash':
                check(calls[1][2].get('command')==cat, 'ordinary bash command differs')
                check(marker in replies.get(calls[1][0],''), 'ordinary bash output lacks fixture marker')
            files=sorted(obs.glob('read-observation-*.jsonl'))
            check(files, 'missing observation stream')
            check(all(f.stat().st_mode & 0o077 == 0 for f in files), 'observation file not private')
            paths=[re.fullmatch(r'read-observation-([0-9a-f]{32})-(\d{20})\.jsonl',f.name) for f in files]
            check(all(paths), 'bad segmented observation filename')
            stream_ids={match.group(1) for match in paths}
            check(len(stream_ids)==1, 'expected one observation stream')
            stream_id=next(iter(stream_ids))
            check([int(match.group(2)) for match in paths]==list(range(len(files))), 'observation segments are missing or unordered')
            payloads=[]
            expected_seq=0
            secrets=(marker,str(p),str(fixture),first,cat,snapshot,
                     base64.b64encode((('$ '+first+'\n').encode()+fixture.read_bytes())[:64]).decode())
            for segment,path in enumerate(paths):
                raw=files[segment].read_bytes()
                check(raw.endswith(b'\n'), 'incomplete observation record')
                check(all(secret.encode() not in raw for secret in secrets), 'private content leaked into observation stream')
                records=[json.loads(line) for line in raw.splitlines()]
                segment_payloads=[]
                for record in records:
                    check(set(record)=={'schema','stream_id','segment','seq','payload'}
                          and record['schema']=='freehand-read-observation-v2'
                          and record['stream_id']==stream_id
                          and record['segment']==segment
                          and record['seq']==expected_seq,
                          'bad segmented stream schema or sequence')
                    expected_seq+=1
                    segment_payloads.append(record['payload'])
                check(segment_payloads[0]=={'kind':'segment_start'}, 'missing segment start')
                expected_end='stream_end' if segment==len(files)-1 else 'segment_end'
                check(segment_payloads[-1].get('kind')==expected_end, 'bad segment boundary')
                check(not any(x.get('kind')=='segment_start' for x in segment_payloads[1:])
                      and not any(x.get('kind') in ('segment_end','stream_end') for x in segment_payloads[:-1]),
                      'unexpected segment boundary')
                payloads.extend(x for x in segment_payloads if x['kind'] not in ('segment_start','segment_end'))
            check(payloads[0]=={'kind':'stream_start'} and payloads[-1].get('kind')=='stream_end', 'incomplete observation stream')
            check(payloads[-1].get('dropped')==0 and not any(x.get('kind')=='observation_dropped' for x in payloads), 'observation dropped')
            events=[x['event'] for x in payloads if x.get('kind')=='observation']
            fields={'candidate_closed':{'kind','at_ms','duration_ms','byte_cap','char_truncated','judge_omitted',
                                        'delivery','controlled_success','read_coverage_unknown','reason'}}
            check(all(e.get('kind') in fields and set(e)==fields[e['kind']] for e in events), 'unexpected observation event fields')
            expected_candidates=2 if scenario=='bash' else 1
            check(len(events)==expected_candidates, 'unexpected closed-candidate count')
            check(all(e['byte_cap']=='yes' or e['char_truncated']=='yes' for e in events), 'candidate truncation not observed')
            check(all(e['delivery']=='unknown' for e in events), 'delivery must remain unknown')
            check(all(e['reason'] in ('NextUser','Deadline','SessionEnd') for e in events), 'candidate window not closed')
            observed_success=1 if scenario=='controlled' else 0
            check(sum(e['controlled_success'] for e in events)==observed_success, 'closed-window controlled-read summary differs')
            if scenario=='bash':
                check(any(e['read_coverage_unknown'] for e in events), 'ordinary bash coverage must remain unknown')
            report=json.loads(subprocess.check_output([str(REPORT),'--read-observations',str(obs)],text=True))
            check(report['streams_discovered']==1 and report['streams_incomplete_or_unknown']==0, 'observation streams incomplete')
            check(report['candidates_discovered']==expected_candidates and report['controlled_success_candidates']==0, 'report candidate or eligible-success counts differ')
            check(report['unknown_candidates']==expected_candidates, 'delivery-unknown candidates must remain unknown')
            check(report['delivery_eligibility_unknown_candidates']==expected_candidates, 'report delivery eligibility must be unknown')
            check(report['determinable_coverage']==0, 'unconfirmed delivery must not contribute to descriptive coverage')
            check(report['determinable_reread_numerator']==0
                  and report['determinable_reread_denominator']==0
                  and report['determinable_reread_rate'] is None
                  and report['determinable_reread_unknown_candidates']==expected_candidates,
                  'determinable reread evidence must remain unknown')
            check(report['production_reread_rate'] is None and report['overall_coverage'] is None, 'report invented production rate or overall coverage')
            print('REREAD_REPORT '+scenario+' '+json.dumps(report,sort_keys=True),flush=True)
            print('DETERMINABLE_REREAD '+scenario+' '
                  +json.dumps({'numerator':report['determinable_reread_numerator'],
                               'denominator':report['determinable_reread_denominator'],
                               'unknown':report['determinable_reread_unknown_candidates'],
                               'rate':report['determinable_reread_rate']},sort_keys=True),flush=True)
            # No event is not evidence of no read unless coverage and delivery are known.
            status={'controlled':'observed controlled success and failure', 'bash':'ordinary bash read outcome and correlation unknown', 'none':'no subsequent read event; actual reread unknown'}[scenario]
            print(f'REREAD {scenario}: {status}; windows=closed; delivery=unknown; privacy=PASS',flush=True)
        finally:
            server.shutdown(); server.server_close()

def reread_main(live):
    check(sys.platform=='linux' and BIN.is_file() and REPORT.is_file(), 'Linux and existing freehand and report binaries required')
    if live:
        for name in ('FREEHAND_E2E_API_BASE','FREEHAND_E2E_MODEL','FREEHAND_E2E_API_KEY_ENV'):
            check(os.environ.get(name), name+' is required for live model testing')
        check(os.environ.get(os.environ['FREEHAND_E2E_API_KEY_ENV']), 'selected API key is missing')
    print('Reread scenarios: real agent + '+('live OpenAI-compatible model' if live else 'deterministic local model mock'),flush=True)
    for scenario in ('controlled','bash','none'): reread_scenario(scenario,live)
    print('REREAD PASS',flush=True)

if __name__=='__main__':
    if sys.argv[1:] in (['--reread'], ['--reread','--live']): reread_main('--live' in sys.argv)
    elif len(sys.argv)==1: main()
    else: raise SystemExit('usage: e2e_gap_real.py [--reread [--live]]')
