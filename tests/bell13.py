"""Time a subagent PostToolUse and compare main-agent event delivery."""
import subprocess,sys,tempfile,time,json,os,uuid
from pathlib import Path

def test(path,base):
    env={k:v for k,v in os.environ.items() if not k.startswith("PWSH_POOL_")}
    env.update(LOCALAPPDATA=base,PWSH_POOL_PROJECT_ROOT=base)
    opts=dict(cwd=base,env=env,creationflags=subprocess.CREATE_NO_WINDOW)
    p=subprocess.Popen([path,'claude','--compact'],stdin=-1,stdout=-1,**opts)
    def tool(name,**args):
        req=dict(jsonrpc='2.0',id=1,method='tools/call',params=dict(name=name,arguments=args))
        p.stdin.write(json.dumps(req).encode()+b'\n');p.stdin.flush()
        return json.loads(p.stdout.readline())['result']
    def body(r):return json.loads(r['content'][0]['text'])
    try:
        for mode in ['child','parent']:
            j=body(tool('run',op='start_long',cwd=base,shell='bash',command='sleep 3; echo 731',timeout_s=20))
            args=dict(op='job',job_id=j['job_id'],wait_ms=60000)
            post=dict(session_id=uuid.uuid4().hex,hook_event_name='PostToolUse',tool_name='mcp__pwsh_pool__wait',tool_input=args,tool_response=tool('wait',**args))
            if mode=='child':post.update(agent_id='probe')
            token=body(post['tool_response'])['wait_id']
            msg=json.dumps(post).encode()
            if not base_mode:subprocess.run([path,'--resume'],input=msg,stdout=-1,check=True,timeout=4,**opts)
            t=time.perf_counter()
            b=subprocess.run([path,'--wait-ready'],input=msg,stdout=-1,stderr=-1,timeout=15,**opts)
            ms=round((time.perf_counter()-t)*1000,2)
            print(mode,'hook ms',ms,'exit',b.returncode,flush=True)
            if mode=='child' and not base_mode:
                assert b.returncode==0 and ms<1500
                assert body(tool('wait',op='job',job_id=token,wait_ms=0))['running']
            else:assert b.returncode==2 and token.encode() in b.stderr
            if not base_mode:
                post['hook_event_name']='SubagentStop' if mode=='child' else 'Stop'
                wake=subprocess.run([path,'--resume'],input=json.dumps(post).encode(),stdout=-1,timeout=15,check=True,**opts)
                assert (token.encode() in wake.stdout)==(mode=='child')
            assert body(tool('wait',op='job',job_id=token,wait_ms=5000))['exit_code']==0
    finally:p.stdin.close();p.wait(timeout=10)
base_mode='--before' in sys.argv
with tempfile.TemporaryDirectory() as d:test(str(Path(sys.argv[1]).resolve()),d)