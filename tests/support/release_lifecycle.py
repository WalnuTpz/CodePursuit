#!/usr/bin/env python3
"""Exercise a previously source-verified, unsigned Linux archive in an empty home."""

import argparse
import hashlib
import json
import os
import platform
import pty
import re
import select
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import termios
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler
from socketserver import TCPServer
from pathlib import Path

SYSTEM_PATH = "/usr/bin:/bin"
FIRST = "FixFee42. Check the total with Python before and after fixing fee.py."
NEXT = "CopyFee43. Change the copied total to 43, then run the check in the copy."
ANSWER = "CheckedFee42. The corrected total is 42."
FINISHED = "CheckedFee43. The copied total is 43."
SESSION = "fees"
FORK = "new-fees"
CHECK = ["python3", "-IB", "check.py"]
TARGET = "x86_64-unknown-linux-gnu"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def snapshot(root):
    return {p.relative_to(root): (p.stat().st_mode, digest(p) if p.is_file() else None)
            for p in root.rglob("*")}


def record(report, stage, **result):
    report[stage] = result
    print(stage, json.dumps(result, ensure_ascii=False), flush=True)


def text(data):
    return re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", data).decode(errors="replace")


@contextmanager
def child(argv, cwd, env, **streams):
    proc = subprocess.Popen(argv, cwd=cwd, env=env, start_new_session=True, **streams)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()


def run(env, cwd, *argv, stdin=b"", expect=0):
    with child(argv, cwd, env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
               stderr=subprocess.PIPE) as proc:
        out, err = proc.communicate(stdin, timeout=120)
    require(proc.returncode == expect,
            f"{argv[:2]} exited {proc.returncode}, expected {expect}: {text(out + err)[-1400:]}")
    return out.decode(), err.decode()


def reopen(env, project, cfg, session, markers):
    # Give the TUI a controlling terminal even when the guest runs via a serial console.
    master, slave = pty.openpty()
    try:
        termios.tcsetwinsize(slave, (42, 128))
        setup = ("import fcntl, os, sys, termios; fcntl.ioctl(0, termios.TIOCSCTTY, 0); "
                 "os.execvp('codepursuit', sys.argv[1:])")
        argv = [sys.executable, "-IB", "-c", setup, "codepursuit", "resume",
                "--config", cfg, session]
        with child(argv, project, env, stdin=slave, stdout=slave, stderr=slave) as proc:
            data = bytearray()
            deadline = time.monotonic() + 90
            sent = False
            while time.monotonic() < deadline:
                if select.select([master], [], [], 0.1)[0]:
                    data.extend(os.read(master, 65536))
                    if not sent and all(marker in text(data) for marker in markers):
                        os.write(master, b"/exit\r")
                        sent = True
                elif proc.poll() is not None:
                    break
            require(sent and proc.poll() == 0, f"resume {session}: {text(data)[-1200:]}")
            print(f"TUI {session}", *(m for m in markers if m in text(data)), flush=True)
    finally:
        os.close(slave)
        os.close(master)


class Reply(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    timeout = 10

    def do_POST(self):
        step = len(self.server.received)
        self.server.received.append(self.path)
        try:
            require(self.path == "/v1/chat/completions", self.path)
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            require(request["model"] == "fixture", "unexpected model")
            if step == 0:
                require(FIRST in str(request["messages"]), "missing first task")
            if step == 4:
                history = str(request["messages"])
                require(all(s in history for s in (FIRST, ANSWER, NEXT)), "missing fork history")
            action = self.server.steps[step]
            if isinstance(action, str):
                delta, reason = {"content": action}, "stop"
            else:
                name, arguments = action
                call = dict(id=f"call-{step}", index=0, type="function",
                            function=dict(name=name, arguments=json.dumps(arguments)))
                delta, reason = {"tool_calls": [call]}, "tool_calls"

            def frame(data, finish):
                event = dict(id=f"local-{step}", model="fixture",
                             choices=[dict(index=0, delta=data, finish_reason=finish)])
                return "data: " + json.dumps(event) + "\n\n"

            body = (frame({"role": "assistant", **delta}, None) + frame({}, reason)
                    + "data: [DONE]\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except Exception as error:
            self.server.errors.append(repr(error))
            self.send_error(400)


@contextmanager
def local_peer():
    def verify():
        return "verification_run", dict(argv=CHECK, network_scope="denied",
                                        filesystem_scope="workspace")

    def patch(old, new):
        return "workspace_patch", dict(path="fee.py", edits=[dict(old_text=old, new_text=new)])

    with TCPServer(("127.0.0.1", 0), Reply) as server:
        server.steps = [verify(), patch("40 - 2", "40 + 2"), verify(), ANSWER,
                        patch("40 + 2", "40 + 3"), verify(), FINISHED]
        server.received, server.errors = [], []
        thread = threading.Thread(target=server.serve_forever, args=(0.05,))
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()
            if server.errors:
                print("loopback errors", server.errors, file=sys.stderr)


def expect_calls(server, count):
    require(not server.errors and len(server.received) == count,
            f"expected {count} loopback requests, got {server.received}, {server.errors}")


def check_history(env, project, cfg, session, answer, exits):
    view = json.loads(run(env, project, "codepursuit", "inspect", "--config", cfg,
                          "--json", session)[0])
    require(view["session_id"] == session, "wrong session")
    items = [i["content"] for i in view["items"]]
    replies = [c["value"]["text"] for c in items if c["kind"] == "assistant"]
    require(ANSWER in replies and replies[-1] == answer, f"unexpected answers {replies}")
    observed = []
    for item in items:
        if item["kind"] != "tool" or item["value"]["operation"] != "verification.run":
            continue
        tool = item["value"]
        require(json.loads(tool["arguments"])["argv"] == CHECK, "wrong command")
        result = json.loads(tool["outcome"]["payload"]["result"]["content"]["value"])
        require((result["sandbox"], result["network"], result["termination"]) ==
                ("strong", "denied", "exited"), f"unexpected verification {result}")
        observed.append(result["exit_code"])
    require(observed == exits, f"verification exits {observed}, expected {exits}")


def setup_project(env, data, server):
    project = data / "original project"
    cfg = data / "config.json"
    project.mkdir(parents=True)
    sentinel = Path(env["HOME"]) / "only on host"
    sentinel.write_text("outside")
    (project / "fee.py").write_text("total = 40 - 2\n")
    (project / "expected").write_text("42")
    (project / "check.py").write_text(f"""import os, socket, sys
from pathlib import Path
assert os.getcwd() == '/workspace'
assert not Path({str(sentinel)!r}).exists()
try:
    socket.create_connection(('127.0.0.1', {server.server_address[1]}), timeout=1).close()
except OSError:
    pass
else:
    raise RuntimeError('host loopback reachable')
scope = {{}}
exec(Path('fee.py').read_text(), scope)
actual = scope['total']
with open('totals', 'a') as log:
    print(actual, file=log)
if actual != int(Path('expected').read_text()):
    sys.exit(13)
""")
    run(env, project, "git", "init", "-q", "-b", "main")
    run(env, project, "git", "add", "fee.py", "expected", "check.py")
    run(env, project, "codepursuit", "init", "--config", cfg, "--provider", "openai",
        "--model", "fixture", "--permission-mode", "ask")
    diagnosis = json.loads(run(env, project, "codepursuit", "doctor", "--config", cfg,
                               "--json", expect=4)[0])
    failed = [c for c in diagnosis["checks"] if c["status"] == "fail"]
    require([c["code"] for c in failed] == ["provider.credential"], f"doctor: {failed}")
    require(any(c["code"] == "sandbox.strong" and c["status"] == "pass"
                for c in diagnosis["checks"]), "Strong was not tested")
    conf = json.loads(cfg.read_text())
    conf.update(session_id=SESSION, provider=dict(
        kind="custom", api_surface="chat_completions", model="fixture",
        origin=f"http://127.0.0.1:{server.server_address[1]}", base_path="/v1",
        api_revision="chat-completions-v1", destination_fingerprint="loopback",
        transport_options_fingerprint="offline"))
    cfg.write_text(json.dumps(conf))
    run(env, project, "codepursuit", "doctor", "--config", cfg, "--json")
    expect_calls(server, 0)
    return project, cfg


def exercise(env, data, server, report):
    original = data / "source group"
    project, cfg = setup_project(env, original, server)
    run(env, project, "codepursuit", "run", "--config", cfg, "--json", FIRST)
    expect_calls(server, 4)
    require((project / "fee.py").read_text() == "total = 40 + 2\n", "edit failed")
    require((project / "totals").read_text() == "38\n42\n", "wrong red/green execution")
    check_history(env, project, cfg, SESSION, ANSWER, [13, 0])
    reopen(env, project, cfg, SESSION, ["FixFee42", "CheckedFee42"])
    expect_calls(server, 4)
    record(report, "task", exits=[13, 0], sandbox="strong", network="denied",
           cwd="/workspace", host_marker_visible=False, host_loopback_reachable=False,
           missing_credential=4, totals=[38, 42], requests=4, reopen_requests=0)
    archive = data / "offline backup"
    copy = data / "independent project"
    restored = data / "restored data"
    new_cfg = restored / "config.json"
    run(env, data, "codepursuit", "backup", "--config", cfg, "--output", archive, "--json")
    shutil.copytree(project, copy)
    require(snapshot(copy) == snapshot(project) and not copy.samefile(project), "copy mismatch")
    saved = original.rename(data / "detached original")
    old_snapshot = snapshot(saved)
    require(not project.exists() and not cfg.exists(), "original still available")
    # Keep the originals inaccessible even if an operation retains a relocated path.
    saved.chmod(0)
    try:
        run(env, data, "codepursuit", "restore", "--from", archive, "--output", restored,
            "--project-copy", copy, "--session", SESSION, "--as", FORK, "--json")
        offline = archive.rename(data / "detached backup")
        offline.chmod(0)
        try:
            conf = json.loads(new_cfg.read_text())
            require(conf["workspace_root"] == str(copy) and conf["session_id"] == FORK and
                    Path(conf["database_path"]).is_relative_to(restored), "restore binding")
            listing = run(env, copy, "codepursuit", "sessions", "list", "--config", new_cfg)[0]
            require(SESSION in listing.replace(FORK, "") and FORK in listing, "lost session")
            export = run(env, copy, "codepursuit", "export", "--config", new_cfg, "--json", FORK)[0]
            require(FIRST in export and ANSWER in export, "lost history")
            expect_calls(server, 4)
            (copy / "expected").write_text("43")
            run(env, copy, "codepursuit", "resume", "--config", new_cfg, FORK, "--json",
                stdin=NEXT.encode())
            expect_calls(server, 7)
            require((copy / "fee.py").read_text() == "total = 40 + 3\n", "wrong copy edit")
            require((copy / "totals").read_text() == "38\n42\n43\n", "verification replay")
            require(run(env, copy, "git", "show", ":fee.py")[0] == "total = 40 - 2\n",
                    "staged file changed")
            check_history(env, copy, new_cfg, FORK, FINISHED, [13, 0, 0])
            check_history(env, copy, new_cfg, SESSION, ANSWER, [13, 0])
        finally:
            offline.chmod(0o700)
    finally:
        saved.chmod(0o700)
    require(snapshot(saved) == old_snapshot and not original.exists() and not archive.exists(),
            "original or backup reappeared or changed")
    record(report, "restore", source=SESSION, restored=FORK, original_offline=True,
           backup_offline_on_resume=True, inherited_history=True, original_unchanged=True,
           totals=[38, 42, 43], staged_total=38, extra_requests=3)
    return copy, new_cfg


def environment(root):
    home = root / "empty home"
    home.mkdir()
    tmp = root / "scratch"
    tmp.mkdir()
    return dict(HOME=str(home), TMPDIR=str(tmp), LANG="C.UTF-8", TERM="xterm-256color",
                PATH=f"{home}/.local/bin:{SYSTEM_PATH}", GIT_CONFIG_NOSYSTEM="1")


def bash(env, cwd, snippet, expect=0, missing=None):
    if missing:
        tools = Path(env["TMPDIR"]) / ("without-" + missing)
        tools.mkdir()
        for name in ("cat", "sha256sum", "mktemp", "tar", "gzip", "install", "cp", "mv", "rm"):
            if name != missing:
                (tools / name).symlink_to("/usr/bin/" + name)
        env = dict(env, PATH=str(tools))
    out, err = run(env, cwd, "/bin/bash", "--noprofile", "--norc", "-c", snippet,
                   expect=expect)
    if missing:
        require(missing in err and "command not found" in err, f"{missing}: {err}")
    return out, err


def candidate(args, root, report):
    directory = root / "local candidate"
    directory.mkdir()
    archive = directory / args.archive.name
    shutil.copyfile(args.archive, archive)
    require(digest(archive) == args.sha256, "archive differs from the externally pinned SHA-256")
    checksum = Path(str(archive) + ".sha256")
    shutil.copyfile(str(args.archive) + ".sha256", checksum)
    require(checksum.read_text().rstrip("\n") == f"{args.sha256}  {archive.name}",
            "adjacent checksum or filename mismatch")
    name = archive.name.removesuffix(".tar.gz")
    with tarfile.open(archive, "r:gz") as package:
        def member(file):
            return package.extractfile(f"{name}/{file}").read()

        provenance = json.loads(member("PROVENANCE.json"))
        require(provenance["source"]["revision"] == args.revision, "source revision mismatch")
        artifact = provenance["artifact"]
        require(provenance["build"]["target"] == TARGET and
                archive.name == f"codepursuit-{artifact['version']}-{TARGET}.tar.gz",
                "wrong release target or name")
        guide = member("INSTALL.md")
        require(hashlib.sha256(guide).hexdigest() == artifact["install_note_sha256"],
                "INSTALL.md digest differs from provenance")
        schema = member("SCHEMA_MIGRATION.md").decode()
    blocks = re.findall(r"^```bash\n(.*?)^```$", guide.decode(), re.S | re.M)

    def section(start):
        block, = (b for b in blocks if b.startswith(start))
        return block

    assignment = 'bin="$HOME/.local/bin/codepursuit"\n'
    commands = [section("bundle="), section(assignment + "if"),
                section(assignment + "[["), section('"$backup_bin/')]
    require(commands[0].splitlines()[0] == f"bundle={name}", "wrong archive in INSTALL.md")

    def version(label):
        return re.search(rf"^\| {label} \| ([\d.]+) \|", schema, re.M)[1]

    details = (f"SQLite {version('SQLite database')} · Durable Event {version('Durable Event')} "
               f"· Product config {version('Product config')}")
    banner = f"codepursuit {artifact['version']}\nSource archive {args.revision}\n{details}\n"
    record(report, "candidate", revision=args.revision, archive_sha256=args.sha256,
           binary_sha256=artifact["binary_sha256"], target=TARGET, formats=details)
    return directory, checksum, name, commands, banner, artifact["binary_sha256"]


def install(env, directory, checksum, name, commands, banner, expected_digest, report):
    unpack, first, _, _ = commands
    program = Path(env["HOME"]) / ".local/bin/codepursuit"
    correct = checksum.read_bytes()
    checksum.write_bytes((b"1" if correct.startswith(b"0") else b"0") + correct[1:])
    out, err = bash(env, directory, unpack, expect=1)
    require("mismatch" in err and not out and not list(directory.glob("codepursuit.*")),
            "wrong checksum did not stop before extraction")
    checksum.write_bytes(correct)
    out, err = bash(env, directory, "unset verified_sha256\n" + unpack, expect=1)
    require("mismatch" in err and not out and not list(directory.glob("codepursuit.*")),
            "unverified archive was accepted or left temporary files")
    for missing in ("cp", "sha256sum", "tar"):
        out, _ = bash(env, directory, unpack, expect=127, missing=missing)
        require(not out and not list(directory.glob("codepursuit.*"))
                and not program.exists(), f"continued without {missing}")
    # Replace the local download after hashing, before tar opens its input.
    download = directory / f"{name}.tar.gz"
    change_download = """
sha256sum() {
  command sha256sum "$@" && printf 'changed' > "$download"
}
"""
    out, _ = bash(dict(env, download=str(download)), directory,
                  change_download + unpack.rstrip() + " && pwd -P")
    require(download.read_bytes() == b"changed", "download did not change after hashing")
    require(out.startswith(banner + "Usage:"), "version/help differs from archive and format notes")
    (bundle,) = directory.glob("codepursuit.*/" + name)
    require(out.splitlines()[-1] == str(bundle.resolve()), "not in the verified program directory")
    require(set(bundle.parent.iterdir()) == {bundle}, "temporary archive copy was not removed")
    path, _ = bash(env, bundle, first)
    require(path.strip() == str(program) and not program.is_symlink() and
            digest(program) == expected_digest, "wrong first installation")
    inode = program.stat().st_ino
    _, err = bash(env, bundle, first, expect=1)
    require("Already installed" in err and program.stat().st_ino == inode,
            "duplicate install did not preserve the existing binary")
    require(run(env, directory, "codepursuit", "--version")[0] == banner,
            "unexpected installed program")
    print(banner, end="", flush=True)
    record(report, "install", checksum_mismatch=1, missing_pin=1, missing_cp=127,
           missing_sha256sum=127, missing_tar=127, download_changed_after_hash=True,
           first_install=0, duplicate=1, path_with_spaces=True, help_and_version=True)
    return bundle, program


def update(env, root, bundle, program, commands, banner, data, report):
    _, _, switch, undo = commands
    old = program.stat().st_ino
    previous = snapshot(data)

    def unchanged():
        require(program.stat().st_ino == old and
                run(env, root, "codepursuit", "--version")[0] == banner and
                snapshot(data) == previous, "failed update modified installation or data")

    bash(env, bundle, switch, expect=127, missing="install")
    unchanged()
    broken = root / "startup failure"
    broken.mkdir()
    (broken / "codepursuit").symlink_to("/usr/bin/false")
    bash(env, broken, switch, expect=1)
    unchanged()
    bash(env, bundle, switch, expect=127, missing="mv")
    unchanged()
    # Switch to another installation of the same archive. No migration or second release.
    result, _ = bash(env, bundle, switch)
    backup = Path(result.splitlines()[0].removeprefix("Previous version in "))
    binary_copy = backup / "codepursuit"
    saved = binary_copy.stat().st_ino
    require(backup.parent == program.parent and result.endswith(banner)
            and program.stat().st_ino not in (old, saved), "replacement was not published")
    program.chmod(0o644)
    bash(env, root, '"$HOME/.local/bin/codepursuit" --version', expect=126)
    versions, _ = bash(dict(env, bin=str(program), backup_bin=str(backup)), root, undo)
    require(program.stat().st_ino == saved and versions == banner * 2 and
            digest(program) == report["candidate"]["binary_sha256"] and
            snapshot(data) == previous, "rollback did not restore the saved installation")
    record(report, "rollback", missing_install=127, failed_trial=1, missing_mv=127,
           same_archive_replacement=True, lost_execute_bit=126, saved_program_restored=True,
           user_data_unchanged=True)


def lifecycle(args, root, report):
    env = environment(root)
    directory, checksum, name, commands, banner, sha = candidate(args, root, report)
    bundle, program = install(
        dict(env, verified_sha256=args.sha256), directory, checksum, name, commands, banner, sha, report
    )
    data = root / "user files"
    with local_peer() as server:
        project, cfg = exercise(env, data, server, report)
        update(env, root, bundle, program, commands, banner, data, report)
        reopen(env, project, cfg, FORK, ["CopyFee43", "CheckedFee43"])
        check_history(env, project, cfg, FORK, FINISHED, [13, 0, 0])
        expect_calls(server, 7)
    before = snapshot(data)
    home = Path(env["HOME"])
    retained = snapshot(home)
    del retained[program.relative_to(home)]
    require(bash(env, root, "command -v codepursuit")[0].strip() == str(program),
            "unexpected uninstall target")
    program.unlink()
    require(not program.exists() and snapshot(data) == before and snapshot(home) == retained,
            "uninstall changed user files or program backups")
    record(report, "uninstall", reopened_after_rollback=True, extra_requests=0,
           data_files_preserved=sum(value is not None for _, value in before.values()),
           home_and_previous_binaries_preserved=True, mode_and_contents_unchanged=True)


def filesystem(path):
    # statfs groups ext2, ext3 and ext4 under one magic number.
    mounts = []
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        fields, details = line.split(" - ", 1)
        mount = Path(fields.split()[4].replace(r"\040", " "))
        if path.is_relative_to(mount):
            mounts.append((len(mount.parts), details.split()[0]))
    return max(mounts)[1]


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True, help="archive with adjacent .sha256")
    parser.add_argument("--revision", required=True, help="externally verified full git commit")
    parser.add_argument("--sha256", required=True, help="externally verified archive SHA-256")
    parser.add_argument("--output", required=True, type=Path, help="new private output directory")
    args = parser.parse_args()
    if not re.fullmatch("[0-9a-f]{40}", args.revision) or not re.fullmatch("[0-9a-f]{64}", args.sha256):
        parser.error("expected a 40-character revision and a 64-character SHA-256")
    if os.geteuid() == 0:
        parser.error("run as an ordinary user so inaccessible originals are actually inaccessible")
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    started = time.monotonic()
    report = dict(status="failed", scope="unsigned offline package, scripted loopback",
                  untested=["source parity", "rebuild", "signature", "published-version migration",
                            "live provider", "distribution"])

    def stop(signum, frame):
        raise InterruptedError(f"signal {signum}")

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGHUP, stop)
    try:
        with tempfile.TemporaryDirectory(dir=output, prefix="offline test ") as temp:
            root = Path(temp)
            env = dict(PATH=SYSTEM_PATH, HOME=temp, TMPDIR=temp)
            record(report, "host", kernel=platform.release(), cpu=platform.machine(),
                   os=platform.freedesktop_os_release()["PRETTY_NAME"], libc=os.confstr("CS_GNU_LIBC_VERSION"),
                   filesystem=filesystem(root),
                   git=run(env, root, "git", "--version")[0].strip(),
                   bubblewrap=run(env, root, "bwrap", "--version")[0].strip())
            lifecycle(args, root, report)
        report["status"] = "passed"
    except BaseException as exc:
        report["error"] = f"{type(exc).__name__}: {exc}"[:1600]
        raise
    finally:
        report["seconds"] = round(time.monotonic() - started, 2)
        (output / "summary.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
        print("L3", report["status"], "in", report["seconds"], "s", flush=True)


if __name__ == "__main__":
    main()
