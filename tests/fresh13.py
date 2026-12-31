"""Exercise v13 file freshness against a real stdio server on synthetic files."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time


def probe(exe, root):
    env = {k: v for k, v in os.environ.items() if not k.startswith("PWSH_POOL_")}
    env.update(LOCALAPPDATA=str(root), PWSH_POOL_PROJECT_ROOT=str(root))
    with subprocess.Popen(
        [exe, "codex", "--compact"], cwd=root, env=env,
        creationflags=subprocess.CREATE_NO_WINDOW, stdin=-1, stdout=-1,
    ) as server:
        seq = 0

        def rpc(method, params):
            nonlocal seq
            seq += 1
            req = dict(jsonrpc="2.0", id=seq, method=method, params=params)
            server.stdin.write(json.dumps(req).encode() + b"\n")
            server.stdin.flush()
            msg = json.loads(server.stdout.readline())
            assert msg["id"] == seq and "error" not in msg, msg
            return msg["result"]

        def wait(file="shot.png", wait_ms=0, reject=False, **kwargs):
            args = dict(op="wait_for", cwd=str(root), file=file, wait_ms=wait_ms, **kwargs)
            r = rpc("tools/call", dict(name="wait", arguments=args))
            if reject:
                assert r.get("isError") or json.loads(r["content"][0]["text"]).get("ok") is False, r
                return
            assert not r.get("isError"), r
            return json.loads(r["content"][0]["text"])

        watchdog = threading.Timer(20, server.kill)
        watchdog.start()
        try:
            rpc("initialize", dict(protocolVersion="2025-06-18", capabilities={},
                                   clientInfo=dict(name="freshness", version="1")))
            path = root / "shot.png"
            absent = wait(file_baseline=True)
            assert absent["event"] == "file_baseline" and not absent["exists"]
            assert wait(changed_from=absent["file_token"])["timed_out"]
            path.touch()
            assert wait()["matched"] and not wait(nonempty=True)["matched"]
            assert wait(changed_from=absent["file_token"])["matched"]
            path.write_bytes(b"before")
            base = wait(file_baseline=True)
            assert base["exists"] and "before" not in json.dumps(base)
            token = base["file_token"]
            assert wait(changed_from=token, wait_ms=60)["timed_out"]
            assert wait(changed_from=token, wait_ms=0)["matched"] is False
            stamp = path.stat().st_mtime_ns
            path.write_bytes(b"before")
            assert wait(changed_from=token)["timed_out"]  # mtime only
            path.write_bytes(b"change")
            os.utime(path, ns=(stamp, stamp))
            hit = wait(changed_from=token)
            assert hit["matched"] and hit["size"] == 6 and hit["file_token"] != token
            assert wait(changed_from=hit["file_token"])["timed_out"]
            assert wait(changed_from=token, stable_ms=400, wait_ms=25)["timed_out"]
            # A writer keeping the file open must never produce a stable "done".
            with path.open("wb") as f:
                f.write(b"active")
                f.flush()
                assert wait(changed_from=token, wait_ms=100, stable_ms=10)["timed_out"]
            path.write_bytes(b"")
            assert wait(changed_from=token, nonempty=True)["timed_out"]

            def publish():
                path.write_bytes(b"part01")
                os.utime(path, ns=(stamp, stamp))
                time.sleep(0.24)
                path.write_bytes(b"part02")
                os.utime(path, ns=(stamp, stamp))

            producer = threading.Thread(target=publish)
            start = time.monotonic()
            producer.start()
            try:
                hit = wait(changed_from=token, nonempty=True, stable_ms=400, wait_ms=3000)
            finally:
                producer.join()
            assert hit["matched"] and time.monotonic() - start >= 0.60, hit
            assert hit["file_token"] == wait(file_baseline=True)["file_token"]
            wait("other.png", changed_from=token, reject=True)
            wait(changed_from="invalid", reject=True)
            wait(file_baseline=True, stable_ms=100, reject=True)
            for file in ("../out", ".env", "bad/auth.json", "shot.png:ads"):
                wait(file, file_baseline=True, reject=True)
            os.link(path, root / "link.png")
            wait("link.png", file_baseline=True, reject=True)
            print("PASS file baseline, same-mtime change, held writer, stability, safety")
        finally:
            server.stdin.close()
            server.wait(timeout=5)
            watchdog.cancel()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="fresh13-") as folder:
        probe(str(Path(sys.argv[1]).resolve()), Path(folder))
