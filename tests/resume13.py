"""Real process and OS-event tests. No desktop, no user data, no paid calls."""
import json,sys,os,subprocess,time,tempfile,uuid,statistics
from pathlib import Path

def trial(exe,home,client):
    env={k:v for k,v in os.environ.items() if not k.startswith("PWSH_POOL_")}
    env.update(LOCALAPPDATA=str(home),PWSH_POOL_PROJECT_ROOT=str(home))
    opts=dict(cwd=home,env=env,creationflags=subprocess.CREATE_NO_WINDOW)
    p=subprocess.Popen([exe,client,"--compact"],stdin=-1,stdout=-1,**opts)
    session=uuid.uuid4().hex
    scope=dict(session_id=session,agent_id='test-worker')
    def hook(event,**kw):
        msg=dict(scope,hook_event_name=event)
        msg.update(kw)
        z=subprocess.run([exe,'--resume'],input=json.dumps(msg).encode(),stdout=-1,timeout=20,check=True,**opts)
        return json.loads(z.stdout)
    def tool(name,args,record=True):
        msg=dict(jsonrpc="2.0",id=1,method="tools/call",params=dict(name=name,arguments=args))
        p.stdin.write(json.dumps(msg).encode()+b'\n')
        p.stdin.flush()
        m=json.loads(p.stdout.readline())
        assert 'result' in m and not m['result'].get('isError'),str(m)[:320]
        if record:
            assert not hook("PostToolUse",tool_input=args,tool_name='mcp__pwsh_pool__'+name,tool_response=m['result'])
        return json.loads(m['result']['content'][0]['text'])
    def launch(command,**kw):
        return tool('run',dict(op="start_long",cwd=str(home),command=command,shell="powershell",timeout_s=20,**kw))['job_id']
    def wait(j,ms=0,**kw):
        return tool('wait',dict(op='job',job_id=j,wait_ms=ms,**kw))
    try:
        blocked=launch('Write-Output block',memory_mb=65536)
        state=wait(blocked,180,background=False)
        assert state.get('queued') and state.get('queue_reason')=='memory_pressure',state
        small=launch('Write-Output usable',heavy=True,memory_mb=8)
        wake=hook('SubagentStop')
        assert small in wake.get('reason','') and blocked not in wake.get('reason',''),wake
        assert wait(small)['exit_code']==0
        assert tool('run',dict(op='cancel_job',job_id=blocked))['cancelled']
        assert not hook('SubagentStop')
        times=[]
        for n in range(3):
            j=launch("python -c \"import time;time.sleep(1.15);print(721)\"")
            start=time.perf_counter()
            ticket=wait(j,120000,background=True)
            times.append(round((time.perf_counter()-start)*1000,2))
            assert ticket.get('background') and ticket.get('verified')==False,ticket
            assert not hook("Stop",agent_id="unrelated")
            assert not hook("SubagentStop",stop_hook_active=True)
            assert tool('run',dict(op='run_short',cwd=str(home),command='Write-Output parallel'),False)['stdout'].strip()=='parallel'
            assert wait(ticket['wait_id']).get('running'),"independent job did not overlap"
            try:
                wake=hook('SubagentStop')
            except subprocess.TimeoutExpired:
                print("status at timeout",client,n,wait(j),wait(ticket['wait_id']),flush=True)
                raise
            assert wake['decision']=='block' and ticket['wait_id'] in wake['reason'] and j not in wake['reason'],wake
            r=wait(ticket['wait_id'])
            assert r['exit_code']==0 and '721' in r['stdout'],r
            assert not hook('SubagentStop'),"duplicate continuation"
        scope.pop('agent_id')
        j=launch("python -c \"import time;time.sleep(.7);raise SystemExit(7)\"")
        wake=hook('Stop')
        assert j in wake.get('reason','') and wait(j)['exit_code']==7
        assert not hook('Stop')
        print(client,dict(ticket_with_hooks_ms=times,median=statistics.median(times),memory_pressure=True,subagent_resume=3,stop_failure=True))
    finally:
        p.stdin.close()
        p.wait(timeout=10)
if __name__=='__main__':
    with tempfile.TemporaryDirectory() as d:
        for client in ('codex','claude'):
            trial(str(Path(sys.argv[1]).resolve()),Path(d),client)
