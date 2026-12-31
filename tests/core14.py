"""Exercise startup, schema parity and advisory calls in isolation."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

exe = Path(sys.argv[1]).resolve(strict=True)
flags = subprocess.CREATE_NO_WINDOW
with tempfile.TemporaryDirectory(prefix='core14-') as cwd:
    env = {k:v for k,v in os.environ.items() if not k.startswith('PWSH_POOL_')}
    env.update(LOCALAPPDATA=cwd)
    common = dict(cwd=cwd, env=env, creationflags=flags, capture_output=True, timeout=15, check=True)
    base = dict(cwd=cwd, op='run_short', command='echo wrong > forbidden.txt', agent_id='me')
    cases = [
        ('run',base,True),
        ('run',dict(op='run_batch',cwd=cwd,commands=[dict(cmd='echo 3')]),False),
        ('run',dict(base,command='sleep 2'),False),
        ('wait',dict(op='job',action='cancel',job_id='no'),False),
        ('read',dict(op='check_call',target='stats',arguments={}),False),
        ('read',dict(op='read_files',cwd=cwd,files=[dict(path='missing.md')]),True),
        ('edit',dict(op='preflight',cwd=cwd,files=[dict(path='sample.md')]),True),
        ('edit',dict(op='batch_edit',cwd=cwd,edits=[]),False),
        ('stats',dict(op='stats'),False),
    ]
    for cli, mode in [('codex','query'),('claude','claude')]:
        queue = [('initialize',{}),('tools/list',{})]
        if cli == 'claude':
            queue.append(('server/discover',{'_meta':{'io.modelcontextprotocol/protocolVersion':'2026-07-28'}}))
        for target,args,_ in cases:
            queue.append(('tools/call',dict(name='read',arguments=dict(op='check_call',target=target,arguments=args))))
        data = b''.join(json.dumps(dict(jsonrpc='2.0',id=i,method=m,params=a)).encode()+b'\n'
                        for i,(m,a) in enumerate(queue))
        p = subprocess.run([exe,cli,'--compact'],input=data,**common)
        out = {r['id']:r['result'] for r in map(json.loads,p.stdout.splitlines())}
        rule = out[0]['instructions']
        assert all(t in rule for t in ['POOL14','.md','preflight','check_call','必测','先判断'])
        assert len(out[1]['tools']) == 8
        if cli == 'claude':
            assert out[2]['instructions']==rule
        for i,(target,args,want) in enumerate(cases,len(queue)-len(cases)):
            reply = out[i]
            assert not reply['isError'], reply
            b = json.loads(reply['content'][0]['text'])
            assert b['valid']==want and b['executed'] is False, (target,args,b)
        assert not (Path(cwd)/'forbidden.txt').exists()

        def hook(event, **args):
            raw = json.dumps(dict(cwd=cwd,session_id='core',hook_event_name=event,**args)).encode()
            r = subprocess.run([exe,'--route',mode,'--compact'],input=raw,**common)
            return json.loads(r.stdout)['hookSpecificOutput']
        for event,src in [('SessionStart','startup'),('SessionStart','compact'),('SessionStart','resume'),
                          ('SubagentStart','startup')]:
            assert hook(event,source=src)['additionalContext'].startswith(rule)
        hint = hook('PreToolUse',tool_name='mcp__pwsh_pool__edit',
                    tool_input=dict(op='edit_snapshot',cwd=cwd,files=[dict(path='package.json')]))
        assert 'preflight' in hint['additionalContext'] and 'permissionDecision' not in hint
        print(cli,'startup + discovery + 9 no-dispatch checks + advisory only OK')
