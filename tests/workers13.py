"""MCP agents sharing a connection, using the actual v13 Windows server."""
import subprocess,sys,tempfile,os,time,json
from pathlib import Path
from native_wait import META
def test(exe,root,client):
    env={k:v for k,v in os.environ.items() if not k.startswith('PWSH_POOL_')}
    env.update(LOCALAPPDATA=root,PWSH_POOL_PROJECT_ROOT=root)
    p=subprocess.Popen([exe,client,'--compact'],stdin=-1,stdout=-1,cwd=root,env=env,creationflags=subprocess.CREATE_NO_WINDOW)
    def call(who,name,**args):
        meta=dict(META if client=='claude' else {},session_id='s',agent_id=who)
        req=dict(jsonrpc="2.0",id=1,method='tools/call',params=dict(name=name,arguments=args,_meta=meta))
        p.stdin.write(json.dumps(req).encode()+b'\n')
        p.stdin.flush()
        r=json.loads(p.stdout.readline())['result']
        assert 'taskId' not in r and not r.get('isError'),str(r)[:190]
        return json.loads(r['content'][0]['text'])
    try:
        def run():
            j=call('a','run',op='start_long',cwd=root,command='python -c "import time;time.sleep(1);print(99)"',shell='powershell')
            t=time.perf_counter()
            w=call('a','wait',op='job',job_id=j['job_id'],wait_ms=10000)
            ms=round((time.perf_counter()-t)*1000,2)
            assert w['background'] and w['wait_id']
            return w['wait_id'],ms
        wid,ms=run()
        other=call('b','run',op='run_short',cwd=root,command='python -c "import time;time.sleep(2)"',timeout_ms=8000)
        assert not other.get('wait_ready')
        seen=call('a','stats')
        assert any(x['wait_id']==wid for x in seen['wait_ready']),seen.keys()
        assert not call('a','stats').get('wait_ready')
        assert call('a','wait',op='job',job_id=wid,wait_ms=0)['exit_code']==0
        wid2,ms2=run()
        result=call('a','wait',op='job',job_id=wid2,wait_ms=15000)
        assert result['exit_code']==0 and '99' in result['stdout']
        print(client,'automatic receipts ms',ms,ms2,'agent isolation, one reminder and bounded join OK',flush=True)
    finally:
        p.stdin.close()
        p.wait(timeout=10)
with tempfile.TemporaryDirectory() as d:
    for c in ('codex','claude'):test(str(Path(sys.argv[1]).resolve()),d,c)
