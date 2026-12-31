"""Read-only receipt recovery across fresh processes, no model calls."""
import json, os, sys, tempfile, subprocess
from pathlib import Path

def start(root,client):
    env={k:v for k,v in os.environ.items() if not k.startswith('PWSH_POOL_')}
    env['LOCALAPPDATA']=str(root)
    return subprocess.Popen([exe,client,'--compact'],env=env,cwd=root,stdin=-1,stdout=-1,creationflags=subprocess.CREATE_NO_WINDOW)

def call(server,name,**args):
    data=dict(id=1,jsonrpc='2.0',method='tools/call',params=dict(name=name,arguments=args))
    server.stdin.write(json.dumps(data).encode()+b'\n')
    server.stdin.flush()
    obj=json.loads(server.stdout.readline())
    return json.loads(obj['result']['content'][0]['text'])

def shutdown(server):
    server.stdin.close()
    assert server.wait(15)==0

exe=Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory(prefix='flow-recovery-') as td:
    root=Path(td)
    with start(root,'claude') as server:
        job=call(server,'run',op='start_long',shell='bash',command='sleep 1; echo ephemeral-marker; exit 9',cwd=str(root))
        ticket=call(server,'wait',op='job',job_id=job['job_id'],wait_ms=30000)
        assert ticket.get('wait_id'),ticket
        # Observe the live result from a different connection after orderly worker shutdown.
        import time
        end=time.monotonic()+6
        while True:
            current=call(server,'wait',op='job',job_id=job['job_id'],wait_ms=0)
            if not current.get('running'): break
            assert time.monotonic()<end
            time.sleep(.15)
        assert current['exit_code']==9 and current['receipt_saved'] and 'ephemeral-marker' in current['stdout'],current
        shutdown(server)
    with start(root,'codex') as server:
        for i in (job['job_id'],ticket['wait_id']):
            r=call(server,'wait',op='job',job_id=i,wait_ms=0)
            assert r['recovered'] and not r['verified'] and r['truncated'],r
            row=r.get('jobs',[r])[0]
            assert row['status']=='failed' and row['exit_code']==9 and 'stdout' not in row,row
        shutdown(server)
    db=(root/'pwsh-pool'/'receipts-v12.sqlite3').read_bytes()
    assert b'ephemeral-marker' not in db
    print('PASS fresh process: wait ID, job ID, exit 9, no logged output, no automatic success')
