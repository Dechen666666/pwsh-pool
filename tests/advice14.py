"""Exercise the v14 compact MCP error envelope in a disposable Git repository."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Timer


def main():
    exe = Path(sys.argv[1]).resolve(strict=True)
    hidden = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    env = {k: v for k, v in os.environ.items() if not k.startswith("PWSH_POOL_")}
    with tempfile.TemporaryDirectory(prefix="advice14-") as temp:
        root = Path(temp)
        env.update(LOCALAPPDATA=temp, PWSH_POOL_PROJECT_ROOT=temp)
        subprocess.run(["git", "init", "-q"], cwd=root, env=env, timeout=10,
                       check=True, creationflags=hidden)
        with subprocess.Popen(
            [str(exe), "codex", "--compact"], cwd=root, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, creationflags=hidden,
        ) as client:
            timer = Timer(45, client.kill)
            timer.start()
            sequence = 0

            def call(name, op, **kwargs):
                nonlocal sequence
                sequence += 1
                packet = dict(jsonrpc="2.0", id=sequence, method="tools/call",
                              params=dict(name=name, arguments=dict(cwd=temp, op=op, **kwargs)))
                client.stdin.write(json.dumps(packet).encode() + b"\n")
                client.stdin.flush()
                reply = json.loads(client.stdout.readline())
                assert reply["id"] == sequence and "result" in reply, reply
                return json.loads(reply["result"]["content"][0]["text"])

            def check(result, code):
                info = result["diagnosis"]
                assert info["code"] == code and info["next"], result
                assert "private-sample" not in str(info) and temp not in str(info)
                assert result.get("ok") is False or result.get("exit_code") not in (0, None), result

            try:
                batch = call("run", "run_batch", commands=[
                    dict(shell="bash", command="echo ok"),
                    dict(shell="bash", command="echo private-sample >&2; exit 7"),
                ])
                check(batch, "BATCH_FAILURE")
                good, failed = batch["results"]
                assert good["exit_code"] == 0 and "diagnosis" not in good
                assert failed["exit_code"] == 7 and "private-sample" in failed["stderr"]
                check(failed, "REAL_FAILURE")
                for path, code in [
                    ("package.json", "UNSUPPORTED_FILE"),
                    ("config.rs", "PROTECTED_CONFIG"),
                ]:
                    result = call("edit", "edit_snapshot", files=[dict(path=path)])
                    check(result, code)
                result = call("edit", "batch_edit", version="0" * 32, edits=[
                    dict(path="sample.rs", old="", new="private-sample"),
                ])
                check(result, "STALE_VERSION")
                assert not (root / "sample.rs").exists()
            finally:
                client.stdin.close()
                client.wait()
                timer.cancel()
            assert client.returncode == 0, client.returncode
    print("advice14 OK")


if __name__ == "__main__":
    main()
