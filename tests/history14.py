"""Session memory through real hook entry points, entirely synthetic payloads."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


def verify(exe, root):
    env = {k: v for k, v in os.environ.items() if not k.startswith("PWSH_POOL_")}
    policy = root / "policy.json"
    policy.write_text(json.dumps({"roots":[str(root)]}), encoding="utf8")
    env.update(LOCALAPPDATA=str(root), PWSH_POOL_POLICY_FILE=str(policy))
    sentinel = "HISTORY_PRIVATE_449018"
    scope = dict(cwd=str(root / sentinel), session_id=sentinel)
    route = ["--route", "claude", "--compact"]

    def hook(flags, **values):
        msg = {**scope, **values}
        proc = subprocess.run([exe, *flags], input=json.dumps(msg).encode(),
                              capture_output=True, env=env, timeout=6, check=True,
                              creationflags=subprocess.CREATE_NO_WINDOW)
        assert sentinel.encode() not in proc.stdout + proc.stderr
        return json.loads(proc.stdout or b"{}")

    def report(**kw):
        return hook(["--report14"], **kw)

    def post(call, name, args, body, agent="", err=False):
        reply = dict(content=[dict(type="text", text=json.dumps(body))], isError=err)
        return hook(["--resume"], hook_event_name="PostToolUse", tool_use_id=call,
                    tool_name="mcp__pwsh_pool__"+name, tool_input=args,
                    tool_response=reply, agent_id=agent)

    args = dict(op="preflight", files=[dict(path=sentinel+".json")])
    result = dict(ok=True, editable=False,
                  files=[dict(editable=False, code="UNSUPPORTED_FILE"),
                         dict(editable=False, code="MIXED_EOL"),
                         dict(editable=True, code="READY")])
    post("review", "edit", args, result)
    assert report()["avoided"] == 2
    assert report()["failed"] == report()["blocked"] == 0
    for call in ("run1", "run1", "run2"):
        post(call, "run", dict(op="run_short", command=sentinel),
             dict(exit_code=7, diagnosis=dict(code="REAL_FAILURE"), stderr=sentinel),
             agent="child")
    post("pending", "run", dict(op="start_long"), dict(running=True))
    post("success", "read", dict(op="read_files"),
         dict(ok=True, files=[dict(text=sentinel)]))
    post("bad", "edit", dict(op="edit_snapshot"),
         dict(ok=False, diagnosis=dict(code="PROTECTED_CONFIG")), err=True)
    m = report()
    assert m["total"] == 6 and m["preflight"] == 1, m
    assert m["failed"] == 2 and m["success"] == 1 and m["blocked"] == 1, m
    assert m["repeated"] == 1 and m["repeat_rate"] == 1/6, m
    assert m["pending"] == 1 and m["codes"]["REAL_FAILURE"] == 2, m
    assert report(agent_id="child") == m
    assert report(session_id="other")["total"] == report(cwd="D:/2_Work/other")["total"] == 0
    assert not report(session_id="")["ok"]
    for event in ("SessionStart", "SubagentStart"):
        info = hook(route, hook_event_name=event, source="compact", agent_id="other-worker")
        assert "REAL_FAILURE" in info["hookSpecificOutput"]["additionalContext"], info
    hook(route, hook_event_name="PreToolUse", tool_name="Read",
         tool_input=dict(file_path=scope["cwd"]+"/test.md"), tool_use_id="deny")
    assert report()["blocked"] == 2 and report()["codes"]["ROUTE_REQUIRED"] == 1, report()
    for valid in (True, False):
        post("args"+str(valid), "read", dict(op="check_call", target="run"),
             dict(ok=True, valid=valid, executed=False, **({} if valid else
                  dict(diagnosis=dict(code="INVALID_ARGUMENT")))))
    assert report()["preflight"] == 3 and report()["blocked"] == 2 and report()["avoided"] == 3
    hook(route, hook_event_name="PreToolUse", tool_name="Bash",
         tool_input=dict(command="sleep 1"), tool_use_id="idle")
    assert report()["codes"]["IDLE_WAIT"] == 1
    hook(["--resume"], hook_event_name="PostToolUseFailure", tool_use_id="failure",
         tool_name="mcp__pwsh_pool__run", tool_input=dict(op="run_short"), error=sentinel)
    assert report()["failed"] == 3 and report()["blocked"] == 3
    db = root / "pwsh-pool" / "history-v14.sqlite3"
    assert sentinel.encode() not in db.read_bytes()
    with sqlite3.connect(db) as connection:
        connection.execute("UPDATE events SET expires=0")
    connection.close()
    assert report()["total"] == 0
    print("PASS v14 replay, cross-agent scope, compact, preflight, denial, privacy and TTL")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as td:
        verify(str(Path(sys.argv[1]).resolve()), Path(td))
