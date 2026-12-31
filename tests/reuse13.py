"""Run against a local v13 binary. Uses an isolated ledger and disposable fixtures."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import zipfile


def tamper(path):
    """Different bytes, same file ID, size and timestamps."""
    stat = path.stat()
    data = path.read_bytes()
    path.write_bytes(bytes([data[0] ^ 1]) + data[1:])
    os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))


class Client:
    def __init__(self, binary, root, mode):
        self.root = root
        env = {k: v for k, v in os.environ.items() if not k.startswith("PWSH_POOL_")}
        env.update(LOCALAPPDATA=str(root), PWSH_POOL_PROJECT_ROOT=str(root))
        self.p = subprocess.Popen(
            [binary, mode, "--compact"], cwd=root, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        self.seq = self.rev = 0

    def close(self):
        self.p.stdin.close()
        self.p.wait(8)
        assert self.p.returncode == 0

    def call(self, name, deny=False, **args):
        self.seq += 1
        req = dict(jsonrpc="2.0", id=self.seq, method="tools/call",
                   params=dict(name=name, arguments=args))
        self.p.stdin.write(json.dumps(req).encode() + b"\n")
        self.p.stdin.flush()
        reply = json.loads(self.p.stdout.readline())
        assert reply["id"] == self.seq
        result = reply["result"]
        raw = result["content"][0]["text"]
        if deny:
            assert result.get("isError") or json.loads(raw).get("ok") is False, raw[:300]
            return
        assert not result.get("isError"), raw[:350]
        body = json.loads(raw)
        assert body.get("ok") is not False, raw[:350]
        self.rev = body.get("revision", self.rev)
        return body

    def task(self, action="get", **extra):
        if action != "get":
            extra["revision"] = self.rev
        return self.call("task", cwd=str(self.root), task_id="reuse13", action=action, **extra)

    def run(self, ident, command, timeout=10000, deny=False):
        return self.call("run", cwd=str(self.root), task_id="reuse13", op="run_batch",
                         revision=self.rev, ids=[ident], deny=deny,
                         commands=[dict(command=command, timeout_ms=timeout, shell="powershell")])

    def record(self, ident, deny=False):
        return self.task("record", id=ident, status="passed", evidence="Reviewed stage data", deny=deny)


def run(binary, case):
    with tempfile.TemporaryDirectory(prefix="reuse13-") as path:
        root = Path(path)
        source = root / "frame.csv"
        source.write_bytes(b"index,value\n1,20\n")
        package = root / "draft.zip"
        c = Client(binary, root, "codex")
        try:
            reqs = [
                dict(id="pack", title="Create draft", inputs=["frame.csv"], artifact="draft.zip"),
                dict(id="verify", title="Review zip", inputs=["draft.zip"], depends_on=["pack"],
                     expect="CHECKED"),
                dict(id="other", title="Independent manual review"),
                dict(id="release", title="Final approval", depends_on=["verify", "other"]),
            ]
            c.task("define", requirements=reqs)
            c.record("verify", deny=True)
            build = "python -m zipfile -c draft.zip frame.csv"
            if case == "async":
                build = "Start-Sleep -Milliseconds 700; " + build
            row = c.run("pack", build, 100 if case == "async" else 10000)["results"][0]
            if case == "async":
                assert row["running"]
                row = c.call("wait", op="job", job_id=row["job_id"], wait_ms=10000, background=False)
            assert row.get("exit_code") == 0, str(row)[:320]
            with zipfile.ZipFile(package) as z:
                assert z.read("frame.csv") == source.read_bytes()
            if case in ("before", "async"):
                tamper(package)
                c.record("pack", deny=True)
                assert not c.task()["closeout"]["reusable_checks"]
                return
            draft = c.record("pack")
            assert not draft["ready"] and draft["closeout"]["reusable_checks"] == ["pack"]
            assert draft["closeout"]["reusable_artifacts"] == [dict(id="pack", path="draft.zip")]
            c.run("pack", build, deny=True)
            if case == "failure":
                c.run("verify", "Write-Output MISSING")
                c.record("verify", deny=True)
                blocked = c.task("record", id="verify", status="failed", evidence="Expected line missing")
                assert not blocked["ready"] and "verify" in blocked["closeout"]["missing_required"]
                c.record("release", deny=True)
                return
            c.run("verify", "Write-Output CHECKED")
            c.record("verify")
            c.record("other")
            assert c.record("release")["ready"]
        finally:
            c.close()
        c = Client(binary, root, "claude")
        try:
            start = time.perf_counter()
            reused = c.task(stage="finish")
            ms = (time.perf_counter() - start) * 1000
            assert reused["ready"], str(reused)[:350]
            assert reused["closeout"]["reusable_checks"] == ["pack", "verify"]
            assert "bindings" not in reused["state"]["requirements"][0]
            if case == "missing":
                package.unlink()
            else:
                tamper(source if case == "input" else package)
            stale = c.task(stage="finish")
            assert not stale["ready"] and not stale["closeout"]["reusable_artifacts"]
            assert set(stale["stale_ids"]) == {"pack", "verify", "release"}, stale["stale_ids"]
            assert stale["closeout"]["accepted"] == ["other"]
            print(f"{case}: verified cross-process reuse in {ms:.2f} ms and isolated invalidation")
        finally:
            c.close()


if __name__ == "__main__":
    for case in ("before", "async", "failure", "input", "output", "missing"):
        run(str(Path(sys.argv[1]).resolve()), case)
    print("PASS v13 reuse, dependency invalidation, artifact sealing, required verification")
