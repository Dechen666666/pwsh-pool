"""v13 per-attempt failure tracking. Run with python -B tests/fail13.py <exe>."""
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def call(server, name, **args):
    packet = dict(id=1, jsonrpc="2.0", method="tools/call", params=dict(name=name, arguments=args))
    server.stdin.write(json.dumps(packet).encode() + b"\n")
    server.stdin.flush()
    reply = json.loads(server.stdout.readline())
    return json.loads(reply["result"]["content"][0]["text"])


def check(server, root):
    marker = root / "ready"
    params = dict(cwd=str(root), shell="bash",
                  command="if test -f ready; then echo ok; else echo 'MemoryError private-test-only' >&2; exit 3; fi")

    def submit():
        return call(server, "run", op="start_long", **params)["job_id"]

    def status(job):
        return call(server, "wait", op="job", job_id=job, wait_ms=10000, background=False)

    first = submit()
    result = status(first)
    detail = result["failure_diagnosis"]
    assert result["exit_code"] == 3 and detail["category"] == "memory_pressure"
    assert detail["consecutive"] == 1 and not detail["repeated"]
    assert "private-test-only" not in json.dumps(detail)
    assert not status(first)["guidance"]["repeated"]
    second = submit()
    batch = call(server, "wait", op="collect_jobs", job_ids=[first, second],
                 wait_ms=10000, background=False)
    assert not batch["verified"]
    assert [item["failure_diagnosis"]["consecutive"] for item in batch["jobs"]] == [1, 2]
    assert status(second)["failure_diagnosis"]["stop_unchanged_retry"]
    marker.touch()
    assert status(submit())["exit_code"] == 0
    marker.rename(root / "done")
    assert status(first)["failure_diagnosis"]["consecutive"] == 1
    assert status(submit())["failure_diagnosis"]["consecutive"] == 1
    r = call(server, "run", op="run_batch", cwd=str(root), commands=[
        dict(shell="bash", command=params["command"]),
        dict(shell="bash", command="echo 'RPC server is unavailable' >&2; exit 1"),
    ])
    assert r["results"][0]["failure_diagnosis"]["consecutive"] == 2
    assert r["results"][1]["failure_diagnosis"]["category"] == "process_crash"


if __name__ == "__main__":
    exe = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="fail13-") as td:
        env = {k: v for k, v in os.environ.items() if not k.startswith("PWSH_POOL_")}
        env["LOCALAPPDATA"] = td
        with subprocess.Popen([exe, "codex", "--compact"], env=env, cwd=td,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              creationflags=subprocess.CREATE_NO_WINDOW) as server:
            try:
                check(server, Path(td))
            finally:
                server.stdin.close()
                assert server.wait(15) == 0
    print("PASS failure scope, query dedup, cross-job count, clean success, batch and redaction")
