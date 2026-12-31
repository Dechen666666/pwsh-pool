"""Isolated compact-MCP integration test. Usage: python tests/cap14.py <exe>."""
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


def main(executable):
    with TemporaryDirectory(prefix="cap14-") as base:
        root = Path(base) / "repo"
        root.mkdir()
        flags = subprocess.CREATE_NO_WINDOW
        subprocess.run(["git", "init", "-q"], check=True, cwd=root,
                       creationflags=flags, timeout=10)
        policy = Path(base) / "policy.json"
        policy.write_text(json.dumps({"roots": [base], "deny_files": ["locked.gd"]}),
                          encoding="utf-8")
        env = {k: v for k, v in os.environ.items() if not k.startswith("PWSH_POOL_")}
        env.update(PWSH_POOL_POLICY_FILE=str(policy), LOCALAPPDATA=base)
        clean = b"\xef\xbb\xbfalpha\r\nbeta\r\n"
        mixed = b"first\r\nhidden-marker\n"
        (root / "ok.rs").write_bytes(clean)
        (root / "mix.css").write_bytes(mixed)
        readonly = root / "readonly.rs"
        readonly.write_bytes(clean)
        readonly.chmod(0o444)
        (root / "binary.rs").write_bytes(b"a\0b")
        (root / "linked.rs").write_bytes(b"do not disclose\n")
        os.link(root / "linked.rs", root / "twin.rs")
        with subprocess.Popen([executable, "--compact"], cwd=root, env=env,
                              creationflags=flags, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE) as proc:
            def rpc(tool, op, **args):
                params = dict(name=tool, arguments=dict(op=op, cwd=str(root), **args))
                req = dict(jsonrpc="2.0", id=1, method="tools/call", params=params)
                proc.stdin.write((json.dumps(req) + "\n").encode())
                proc.stdin.flush()
                reply = json.loads(proc.stdout.readline())
                return json.loads(reply["result"]["content"][0]["text"])

            expected = {
                "ok.rs": "READY", "new.py": "NEW_FILE", "mix.css": "MIXED_EOL",
                "config.mjs": "PROTECTED_CONFIG", "package.json": "UNSUPPORTED_FILE",
                ".gitignore": "UNSUPPORTED_FILE", "locked.gd": "PROTECTED_PATH",
                "../outside.rs": "INVALID_PATH", "binary.rs": "UNSUPPORTED_CONTENT",
                "linked.rs": "UNSAFE_PATH", "readonly.rs": "READ_ONLY",
            }
            files = [dict(path=path) for path in expected]
            report = rpc("edit", "preflight", files=files)
            assert report["ok"] and not report["editable"], report
            assert {r["path"]: r["code"] for r in report["files"]} == expected, report
            assert "version" not in report and "hidden-marker" not in json.dumps(report)
            assert all("text" not in r for r in report["files"])
            assert not (root / "new.py").exists()
            assert rpc("edit", "preflight", files=files[:2])["editable"]
            for op in ("read_files", "inspect_files", "edit_snapshot"):
                result = rpc("edit" if op == "edit_snapshot" else "read", op,
                             files=[dict(path=p, start=1, end=1)
                                    for p in ("ok.rs", "mix.css", "readonly.rs")])
                assert result["version"], result
                first, second, third = (r["editability"] for r in result["files"])
                assert third == dict(editable=False, code="READ_ONLY"), third
                assert first == dict(editable=True, code="READY"), first
                assert second == dict(editable=False, code="MIXED_EOL"), second
            changes = [dict(path="ok.rs", old="alpha", new="gamma"),
                       dict(path="mix.css", old="first", new="last")]
            preview = rpc("edit", "batch_edit", version=result["version"],
                          edits=changes[:1], preview=True)
            assert preview["ok"] and preview["preview"], preview
            blocked = rpc("edit", "batch_edit", version=result["version"], edits=changes)
            assert not blocked.get("ok") and "line endings" in json.dumps(blocked), blocked
            assert (root / "ok.rs").read_bytes() == clean
            assert (root / "mix.css").read_bytes() == mixed
            assert readonly.read_bytes() == clean
            readonly.chmod(0o666)
            proc.stdin.close()
            assert proc.wait(timeout=5) == 0
    print("cap14 OK")


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve()))
