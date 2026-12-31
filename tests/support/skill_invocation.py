"""Exercise directory import, local lookup and skill.read through a loopback provider."""

import json
import os
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


class Peer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        number = str(len(self.server.requests))
        if len(self.server.requests) % 2:
            delta = {"tool_calls": [{
                "id": "read-" + number, "index": 0, "type": "function",
                "function": {"name": "skill_read", "arguments": json.dumps(self.server.arguments)},
            }]}
            reason = "tool_calls"
        else:
            delta, reason = {"content": "Checked the Skill."}, "stop"

        def frame(chunk, finish):
            return "data: " + json.dumps({
                "id": "answer-" + number, "model": request["model"],
                "choices": [{"index": 0, "delta": chunk, "finish_reason": finish}],
            }) + "\n\n"

        body = (frame({"role": "assistant", **delta}, None) + frame({}, reason)
                + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


MANUAL = {
    "claude": ("disable-model-invocation: true\n", ""),
    "codex": ("", "policy:\n  allow_implicit_invocation: false\n"),
    "opencode": ("metadata:\n  opencode/autoinvoke: false\n", ""),
}


def skill(path, name, origin, fields="", sidecar=""):
    path.mkdir(parents=True)
    (path / "SKILL.md").write_text(
        f"---\nname: {name}\ndescription: {origin}-workflow\n{fields}---\n{origin}-body\n"
    )
    (path / "guide.md").write_text(f"{origin}-guide")
    if sidecar:
        (path / "agents").mkdir()
        (path / "agents/openai.yaml").write_text(sidecar)


class SkillInvocation(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.workspace = self.root / "workspace"
        self.project = self.workspace / ".agents/skills"
        self.personal = self.root / "codepursuit/skills"
        skill(self.project / "normal", "normal", "automatic")
        self.peer = HTTPServer(("127.0.0.1", 0), Peer)
        self.addCleanup(self.peer.server_close)
        self.peer.requests = []
        thread = threading.Thread(target=self.peer.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.peer.shutdown)
        self.config = self.root / "config.json"
        self.config.write_text(json.dumps({
            "schema_version": 2, "database_path": str(self.root / "session.db"),
            "workspace_root": str(self.workspace), "workspace_id": "local", "session_id": "skills",
            "provider": {
                "kind": "custom", "api_surface": "chat_completions",
                "origin": f"http://127.0.0.1:{self.peer.server_port}", "base_path": "/v1",
                "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
                "model": "fixture", "transport_options_fingerprint": "local-test",
            },
            "builtin_policy": "read_only", "approval_policy": "allow_once", "instruction_policy": "agents",
            "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 600_000},
        }))

    def cli(self, *args):
        run = subprocess.run(
            [os.environ["CODEPURSUIT_BIN"], *args], cwd=self.workspace,
            env={"HOME": self.root, "XDG_CONFIG_HOME": self.root, "PATH": "/usr/bin:/bin"},
            stdin=subprocess.DEVNULL, text=True, capture_output=True, timeout=15,
        )
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        return run.stdout

    def skills(self, command, *args):
        return json.loads(self.cli("skills", command, "--config", self.config, "--json", *args))

    def read(self, prompt, *, expected="Failed", **arguments):
        self.peer.arguments = arguments
        before = len(self.peer.requests)
        self.cli("run", "--config", self.config, "--", prompt)
        self.assertEqual(len(self.peer.requests), before + 2)
        initial, continuation = self.peer.requests[-2:]
        result = continuation["messages"][-1]
        self.assertEqual(result["role"], "tool")
        effect = json.loads(result["content"])["payload"]
        self.assertEqual(effect["outcome"], expected, effect)
        return json.dumps(initial["messages"]), effect["result"]["content"]["value"]

    def test_copied_directories(self):
        for name, flags in MANUAL.items():
            skill(self.project / name, name, name, *flags)
            skill(self.personal / name, name, "shadowed")
        listing = self.cli("skills", "list", "--config", self.config)
        catalog = {s["name"]: s for s in self.skills("list")["skills"]}
        self.assertIsNone(catalog["normal"]["invocation_note"])
        self.assertIsNone(catalog["normal"]["shadowed_personal_path"])
        for name, reason in {
            "claude": "disable-model-invocation: true",
            "codex": "agents/openai.yaml policy.allow_implicit_invocation: false",
            "opencode": "metadata.opencode/autoinvoke: false",
        }.items():
            with self.subTest(name=name):
                self.assertIn(str(self.personal / name / "SKILL.md"), listing)
                self.assertIn(str(self.project / name / "SKILL.md"), listing)
                shown = self.skills("show", name)
                self.assertEqual(shown["descriptor"]["source"], "workspace")
                for descriptor in (catalog[name], shown["descriptor"]):
                    self.assertEqual(descriptor["invocation_note"], reason)
                    self.assertEqual(descriptor["shadowed_personal_path"],
                                     str(self.personal / name / "SKILL.md"))
                self.assertIn(name + "-body", shown["text"])
                self.assertNotIn("shadowed-body", shown["text"])
                request, result = self.read("Check the project", name=name)
                self.assertIn("automatic-workflow", request)
                self.assertNotIn("shadowed-workflow", request)
                self.assertNotIn(str(self.personal), request)
                self.assertNotIn(name + "-workflow", request)
                self.assertNotIn(name + "-body", request)
                self.assertIn("requires explicit selection", result)
                self.assertNotIn(name + "-body", result)
                request, result = self.read(
                    f"/skill {name} review", name=name, relative_path="guide.md", expected="Applied"
                )
                self.assertIn("source: workspace", result)
                self.assertIn(name + "-body", request)
                self.assertIn(name + "-guide", result)
                self.assertNotIn("shadowed-guide", result)
                _, again = self.read("Continue", name=name, relative_path="guide.md")
                self.assertIn("requires explicit selection", again)

    def test_disabled_policy_describes_both_explicit_commands(self):
        config = json.loads(self.config.read_text())
        config["instruction_policy"] = "disabled"
        self.config.write_text(json.dumps(config))
        self.assertEqual(self.skills("show", "normal")["descriptor"]["invocation_note"],
                         "disabled by instruction_policy")
        skill(self.project / "review", "review", "coding", "coding: {effort: high}\n")
        _, result = self.read("/coding-role review Check this", name="review",
                              relative_path="guide.md", expected="Applied")
        self.assertIn("coding-guide", result)
        tools = [t["function"] for t in self.peer.requests[0]["tools"]]
        description = next(t["description"] for t in tools if t["name"] == "skill_read")
        self.assertIn("/skill", description)
        self.assertIn("/coding-role", description)

    def test_project_policy_errors_never_expose_the_personal_version(self):
        skill(self.personal / "release", "release", "personal")
        skill(self.project / "release", "release", "project", "", "policy: {future_rule: false}")
        listing = self.cli("skills", "list", "--config", self.config)
        self.assertIn("future_rule", listing)
        self.assertIn("future_rule", self.skills("show", "release")["descriptor"]["invocation_note"])
        request, result = self.read("Review", name="release")
        self.assertNotIn("project-workflow", request)
        self.assertNotIn("personal-workflow", request)
        self.assertIn("requires explicit selection", result)
        policy = self.project / "release/agents/openai.yaml"
        policy.write_text("policy: {allow_implicit_invocation: broken}")
        catalog = self.skills("list")
        self.assertIn("release", catalog["shadowed_names"])
        self.assertIn("allow_implicit_invocation", str(catalog["issues"]))
        request, result = self.read("Continue", name="release")
        self.assertNotIn("personal-workflow", request)
        self.assertIn("allow_implicit_invocation", result)
        policy.write_text("policy: {allow_implicit_invocation: true}")
        request, result = self.read("Review again", name="release", expected="Applied")
        self.assertIn("project-workflow", request)
        self.assertIn("project-body", result)
        self.assertNotIn("personal-body", result)

    def test_preview_apply_and_lookup(self):
        for name, flags in MANUAL.items():
            with self.subTest(name=name):
                source = self.root / name
                skill(source, name, name, *flags)
                args = ("--format", "skill-directory", "--source", source, "--name", name,
                        "--target", "personal")
                preview = self.skills("import", *args)
                self.assertEqual(preview["blockers"], [])
                self.assertIn("Manual-only", str(preview["changes"]))
                self.assertFalse((self.personal / name).exists())
                applied = self.skills("import", *args, "--apply", preview["preview_id"])
                self.assertTrue(applied["applied"])
                listed = next(s for s in self.skills("list")["skills"] if s["name"] == name)
                self.assertEqual(listed["source"], "personal")
                self.assertFalse(listed["automatic_enabled"])
                shown = self.skills("show", name)
                self.assertTrue(shown["descriptor"]["disable_model_invocation"])
                self.assertEqual(shown["text"], (source / "SKILL.md").read_text())
                _, result = self.read("Review the project", name=name)
                self.assertIn("requires explicit selection", result)
                _, result = self.read(
                    f"/skill {name} review", name=name, relative_path="guide.md", expected="Applied"
                )
                self.assertIn("source: personal", result)
                self.assertIn(name + "-guide", result)


if __name__ == "__main__":
    unittest.main()
