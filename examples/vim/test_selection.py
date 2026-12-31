"""在真实 Vim 中检查选区和发送条件。用本地脚本记录启动和 stdin。"""

import json
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path


VIM = shutil.which("vim", path="/usr/bin:/bin")
ADAPTER = Path(__file__).resolve().with_name("selection.vim")
MISSING = {"api_surface": "api_surface", "approval_policy": "deny", "egress": "出站许可"}


@unittest.skipUnless(VIM, "未安装 Vim")
class SelectionTest(unittest.TestCase):
    def check_selection(self, keys="gg0lv$", *, change="", missing=""):
        with tempfile.TemporaryDirectory() as home:
            root = Path(home)
            project = root / "project"
            project.mkdir()
            source = project / "example.txt"
            source.write_text("前梨子🍐\n第二行\n", encoding="utf-8")
            recorder = root / "record"
            recorder.write_text('#!/bin/sh\ncat > "$HOME/sent"\n', encoding="utf-8")
            recorder.chmod(0o700)
            config = {
                "schema_version": 2, "database_path": str(root / "session.db"),
                "workspace_root": str(project), "workspace_id": "demo", "session_id": "vim",
                "builtin_policy": "read_only", "approval_policy": "deny",
                "instruction_policy": "disabled",
                "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 60000},
                "provider": {
                    "kind": "custom", "api_surface": "chat_completions", "model": "demo",
                    "origin": "http://127.0.0.1:9", "base_path": "/v1",
                    "destination_fingerprint": "local", "api_revision": "chat-completions-v1",
                    "transport_options_fingerprint": "default-v1",
                },
            }
            if missing:
                target = config["provider"] if missing == "api_surface" else config
                del target[missing]
            path = root / "config.json"
            path.write_text(json.dumps(config), encoding="utf-8")
            script = root / "check.vim"
            # 用 Vim 自己的复制结果作对照。直接执行命令，避免 try 改变 Vim 的出错行为。
            script.write_text(f"""let source = bufnr()
normal! {keys}"zy
call writefile([json_encode(getreg('z'))], $HOME.'/expected')
'<,'>CodePursuitPreview
{change}
if exists(':CodePursuitSend')
  CodePursuitSend
endif
""", encoding="utf-8")
            env = dict(PATH="/usr/bin:/bin", LC_ALL="C.UTF-8", HOME=home, TMPDIR=home,
                       XDG_CONFIG_HOME=home, XDG_CACHE_HOME=home, XDG_DATA_HOME=home,
                       XDG_STATE_HOME=home, XDG_RUNTIME_DIR=home, CP_BIN=str(recorder), CP_CONFIG=str(path))
            run = subprocess.run(
                [VIM, "-Nu", "NONE", "-i", "NONE", "-n", "--noplugin", "-es",
                 "--cmd", "set nomodeline encoding=utf-8",
                 "--cmd", "if !has('job') || !has('channel') || !exists('*json_decode')"
                          " || !exists('*sha256') | cquit 77 | endif",
                 "-S", str(ADAPTER), "-S", str(script),
                 "-c", "call writefile([v:errmsg], $HOME.'/error')",
                 "-c", """while !empty(filter(job_info(), 'job_status(v:val) ==# "run"'))"""
                        " | sleep 5m | endwhile",
                 "-c", "qa!", "--", str(source)],
                cwd=project, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=5,
            )
            if run.returncode == 77:
                self.skipTest("Vim 缺少 job、channel、JSON 或 SHA-256 支持")
            error = (root / "error").read_text(encoding="utf-8")
            sent = root / "sent"
            if change or missing:
                self.assertFalse(sent.exists(), "拒绝提交时仍启动了子进程")
                self.assertNotEqual(run.returncode, 0)
                self.assertIn("重新预览" if change else MISSING[missing], error)
            else:
                self.assertEqual(run.returncode, 0, error)
                expected = json.loads((root / "expected").read_text(encoding="utf-8"))
                self.assertEqual(sent.read_bytes(), expected.encode("utf-8"))

    def test_visual_bytes(self):
        for keys in ("gg0lv$", "2G0v$", "2G0lvk"):
            with self.subTest(keys=keys):
                self.check_selection(keys)

    def test_changed_preview(self):
        for change in ("call setbufline(source, 1, 'changed')", "call writefile(['{}'], $CP_CONFIG)"):
            with self.subTest(change=change):
                self.check_selection(change=change)

    def test_missing_fields(self):
        for key in MISSING:
            with self.subTest(key=key):
                self.check_selection(missing=key)


if __name__ == "__main__":
    unittest.main()
