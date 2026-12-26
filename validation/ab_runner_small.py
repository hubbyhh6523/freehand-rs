import json, sys, time, json as J
sys.path.insert(0, '/freehand-rs/bench')
import bench_restore as br
path='/api/sessions/bench100k'
targets={'before':('/tmp/freehand-before','/tmp/freehand-small-A',18781),'after':('/tmp/freehand-after','/tmp/freehand-small-B',18782)}
N=20
cold={k:{'total':[],'boot':[],'get':[]} for k in targets}; warm={k:[] for k in targets}; peaks={k:[] for k in targets}; wp={}
for i in range(N):
    for name in (['before','after'] if i%2==0 else ['after','before']):
        binary,home,port=targets[name]
        proc,boot=br.start(binary,home,port)
        try:
            t0=time.perf_counter(); st,body,get=br.get(port,path); total=boot+get
            assert st==200
            data=J.loads(body); body_len=len(body)
            cold[name]['total'].append(total); cold[name]['boot'].append(boot); cold[name]['get'].append(get)
            peaks[name].append(br.vmhwm_kb(proc.pid))
            st,body,ms=br.get(port,path); assert st==200 and len(body)==body_len
            warm[name].append(ms)
            wp[name]=br.vmhwm_kb(proc.pid)
        finally:
            proc.terminate(); proc.wait(timeout=10)
        print('sample',i+1,name,'cold',round(total,1),'warm',round(ms,1),flush=True)
print(json.dumps({'runs':N,'response_bytes':body_len,'cold_total':{k:br.stats(v['total']) for k,v in cold.items()},'warm_get':{k:br.stats(v) for k,v in warm.items()},'cold_rss_peak_kb_max':{k:max(peaks[k]) for k in peaks},'warm_rss_peak_kb':wp},indent=1))
