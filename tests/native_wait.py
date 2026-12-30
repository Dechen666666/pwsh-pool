"""End-to-end protocol tests against the local Claude stdio endpoint. No model requests."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

CAP="io.modelcontextprotocol/tasks"
META={"io.modelcontextprotocol/protocolVersion":"2026-07-28",
      "io.modelcontextprotocol/clientInfo":{"name":"acceptance","version":"1"},
      "io.modelcontextprotocol/clientCapabilities":{"extensions":{CAP:{}}}}

def probe(binary,root):
    env={k:v for k,v in os.environ.items() if not k.startswith("PWSH_POOL_")}
    env.update(LOCALAPPDATA=str(root),PWSH_POOL_PROJECT_ROOT=str(root))
    with subprocess.Popen([binary,"claude","--compact"],cwd=root,env=env,stdin=-1,stdout=-1,
                          creationflags=subprocess.CREATE_NO_WINDOW) as server:
        seq=0
        def rpc(method,params,meta=META):
            nonlocal seq
            seq+=1
            request=dict(method=method,params=dict(params,_meta=meta),id=seq,jsonrpc="2.0")
            server.stdin.write(json.dumps(request).encode()+b"\n")
            server.stdin.flush()
            response=json.loads(server.stdout.readline())
            assert response["id"]==seq and "error" not in response,response.get("error")
            return response["result"]

        def wait(meta=META,**args):
            return rpc("tools/call",dict(name="wait",arguments=args),meta)

        def body(r):
            return json.loads(r["content"][0]["text"])

        def result(ticket,limit=6):
            end=time.monotonic()+limit
            while True:
                info=rpc("tasks/get",dict(taskId=ticket))
                assert info["resultType"]=="complete"
                if info["status"]!="working": return info
                assert time.monotonic()<end
                time.sleep(info["pollIntervalMs"]/1000)

        def job(seconds,code):
            r=rpc("tools/call",dict(name="run",arguments=dict(op="run_short",cwd=str(root),
                  shell="bash",timeout_ms=100,command=f"sleep {seconds}; echo event; exit {code}")))
            return body(r)["job_id"]

        try:
            assert CAP in rpc("server/discover",{})["capabilities"]["extensions"]
            assert len(rpc("tools/list",{})["tools"])==8
            slow=job(3,0)
            fail=job(1.3,3)
            zero=wait(op="job",job_id=slow,wait_ms=0)
            assert zero["resultType"]=="complete" and body(zero)["running"]
            log=wait(op="job",job_id=slow,action="log")
            assert log["resultType"]=="complete" and body(log)["action"]=="log"
            start=time.perf_counter()
            watch=wait(op="collect_jobs",job_ids=[slow,fail],wait_ms=120000)
            t=(time.perf_counter()-start)*1000
            assert watch["resultType"]=="task" and t<800
            again=wait(op="collect_jobs",job_ids=[fail,slow],wait_ms=120000)
            assert again["taskId"]==watch["taskId"]
            cancel=wait(op="job",job_id=slow,wait_ms=60000)
            rpc("tasks/cancel",dict(taskId=cancel["taskId"]))
            assert result(cancel["taskId"])["status"]=="cancelled"
            assert body(rpc("tools/call",dict(name="stats",arguments={})))["ok"]
            item=result(watch["taskId"])
            assert item["status"]=="completed"
            r=body(item["result"])
            assert r["failed_job_ids"]==[fail] and r["pending_job_ids"]==[slow] and not r["verified"]
            follow=wait(op="job",job_id=slow,wait_ms=5000)
            done=body(result(follow["taskId"])["result"])
            assert done["exit_code"]==0 and done["stdout"].strip()=="event"
            assert body(wait(op="job",job_id=slow,wait_ms=1000))["exit_code"]==0
            file=dict(op="wait_for",file="ready.txt",cwd=str(root),stable_ms=25,wait_ms=4000)
            one=wait(**file)
            (root/"ready.txt").write_text("ok")
            assert body(result(one["taskId"])["result"])["matched"]
            legacy={**META,"io.modelcontextprotocol/clientCapabilities":{}}
            f=body(wait(legacy,op="wait_for",cwd=str(root),file="missing.txt",wait_ms=50))
            assert f["background"] and not f["verified"]
            end=time.monotonic()+4
            while True:
                nxt=body(rpc("tools/call",dict(name="stats",arguments={}),legacy))
                if nxt.get("wait_ready"): break
                assert time.monotonic()<end
                time.sleep(.05)
            assert nxt["wait_ready"][0]["wait_id"]==f["wait_id"]
            timed=body(wait(legacy,op="job",job_id=f["wait_id"]))
            assert timed["timed_out"] and not timed["matched"]
            assert body(wait(legacy,op="job",job_id="wait-bad")).get("ok")==False
            print("PASS native tasks and legacy delivery, first failure, original survives cancel, duplicate, file, timeout, log, immediate, invalid ID",round(t,3),"ms")
        finally:
            server.stdin.close()
            server.wait(timeout=10)

if __name__=="__main__":
    with tempfile.TemporaryDirectory(prefix="v8-task-probe-") as td:
        probe(Path(sys.argv[1]).resolve(),Path(td))
