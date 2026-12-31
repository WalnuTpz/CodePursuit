#!/usr/bin/env python3
"""Run the local history baseline in isolated prepare/measure processes."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import signal
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
TEST_NAME = "session::history_performance::history_baseline"
TAIL_BYTES = 8192


class Cancelled(Exception):
    pass


class RunFailed(Exception):
    pass


def error_message(error):
    chain = []
    while error is not None:
        chain.append(f"{type(error).__name__}: {error}")
        error = error.__cause__ or (None if error.__suppress_context__ else error.__context__)
    return "; then ".join(reversed(chain))


class Cancellation:
    def __init__(self):
        self.signum = None

    def receive(self, signum, _frame):
        if self.signum is None:
            self.signum = signum

    def check(self):
        if self.signum is not None:
            raise Cancelled(f"received {signal.Signals(self.signum).name}")


def utc_now():
    return datetime.now(timezone.utc).isoformat()


def positive_seconds(value):
    try:
        number = float(value)
    except ValueError as error:
        raise argparse.ArgumentTypeError("expected a positive number of seconds") from error
    if not 0 < number < float("inf"):
        raise argparse.ArgumentTypeError("expected a positive, finite number of seconds")
    return number


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--calls", type=int, choices=(100, 1000, 10000),
                        nargs="+", default=[100, 1000, 10000])
    parser.add_argument("--history-shape", choices=("fixed-turns", "single-turn"), default="fixed-turns")
    parser.add_argument("--output", type=Path, help="new summary JSON path")
    parser.add_argument("--test-binary", type=Path, help="already compiled test executable")
    parser.add_argument("--build-label", help="operator-supplied build provenance")
    parser.add_argument("--build-timeout", type=positive_seconds, default=900.0)
    parser.add_argument("--prepare-timeout", type=positive_seconds, default=900.0)
    parser.add_argument("--measure-timeout", type=positive_seconds, default=180.0)
    return parser.parse_args(argv)


def phase_record():
    return {"status": "not_run", "returncode": None, "wall_seconds": None, "metrics": None}


def output_tail(path):
    try:
        with path.open("rb") as stream:
            stream.seek(0, os.SEEK_END)
            stream.seek(max(0, stream.tell() - TAIL_BYTES))
            return stream.read().decode("utf-8", errors="replace")
    except FileNotFoundError:
        return ""


def end_process_group(process):
    # The leader may have exited while a descendant still holds the workspace.
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=1)
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait()


def run_process(command, *, timeout, log_path, cancellation, record, env=None):
    """Run one process group; retain only bounded failure output in its record."""
    started = time.monotonic()
    process = None
    record["status"] = "running"
    try:
        cancellation.check()
        with log_path.open("wb") as log:
            process = subprocess.Popen(
                command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL,
                stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
            )
            deadline = started + timeout
            while True:
                cancellation.check()
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise subprocess.TimeoutExpired(command, timeout)
                try:
                    process.wait(timeout=min(remaining, 0.1))
                    break
                except subprocess.TimeoutExpired:
                    continue
            if process.returncode:
                record["status"] = "failed"
                record["error"] = f"process exited with return code {process.returncode}"
            else:
                record["status"] = "success"
    except Cancelled as error:
        record["status"] = "cancelled"
        record["error"] = str(error)
    except subprocess.TimeoutExpired:
        record["status"] = "timed_out"
        record["error"] = f"process exceeded {timeout:g} seconds"
    except OSError as error:
        record["status"] = "failed"
        record["error"] = f"{type(error).__name__}: {error}"
    finally:
        if process is not None:
            end_process_group(process)
            record["returncode"] = process.returncode
        record["wall_seconds"] = time.monotonic() - started
    if record["status"] == "success" and cancellation.signum is not None:
        record["status"] = "cancelled"
        record["error"] = f"received {signal.Signals(cancellation.signum).name}"
    if record["status"] != "success":
        record["output_tail"] = output_tail(log_path)
    return record


def require_success(record, cancellation, label):
    if record["status"] == "cancelled":
        cancellation.check()
    if record["status"] != "success":
        raise RunFailed(f"{label}: {record['error']}")
    cancellation.check()


def metadata_command(command, name, workspace, cancellation, errors):
    record = phase_record()
    path = workspace / f"metadata-{name}.log"
    try:
        run_process(command, timeout=10, log_path=path, cancellation=cancellation, record=record)
        if record["status"] == "cancelled":
            cancellation.check()
        if record["status"] != "success":
            errors[name] = record["error"]
            return None
        return path.read_bytes()
    finally:
        path.unlink(missing_ok=True)


def dirty_paths(data):
    entries = data.split(b"\0")
    paths = []
    index = 0
    while index < len(entries) and entries[index]:
        entry = entries[index]
        status = entry[:2]
        paths.append(os.fsdecode(entry[3:]))
        index += 1
        if b"R" in status or b"C" in status:
            paths.append(os.fsdecode(entries[index]))
            index += 1
    return paths


def linux_models():
    cpu = None
    machine = None
    if sys.platform.startswith("linux"):
        try:
            for line in Path("/proc/cpuinfo").read_text(errors="replace").splitlines():
                key, separator, value = line.partition(":")
                if separator and key.strip() in ("model name", "Hardware"):
                    cpu = value.strip()
                    break
        except OSError:
            pass
        for path in (Path("/sys/devices/virtual/dmi/id/product_name"),
                     Path("/sys/firmware/devicetree/base/model")):
            try:
                machine = path.read_text(errors="replace").strip("\x00\n ") or None
                if machine:
                    break
            except OSError:
                continue
    return cpu, machine


def collect_metadata(workspace, cancellation, summary):
    errors = summary["metadata_errors"]
    revision = metadata_command(["git", "rev-parse", "HEAD"], "git_revision", workspace, cancellation, errors)
    if revision is not None:
        summary["git"]["revision"] = revision.decode("utf-8", errors="replace").strip()
    changes = metadata_command(
        ["git", "status", "--porcelain=v1", "-z", "--untracked-files=all"],
        "git_status", workspace, cancellation, errors,
    )
    if changes is not None:
        summary["git"]["dirty_paths"] = dirty_paths(changes)
    rustc = metadata_command(["rustc", "--version"], "rustc", workspace, cancellation, errors)
    if rustc is not None:
        summary["versions"]["rustc"] = rustc.decode("utf-8", errors="replace").strip()
    cancellation.check()


def cargo_executable(log_path, target_dir):
    matches = set()
    with log_path.open(encoding="utf-8", errors="replace") as stream:
        for line in stream:
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(message, dict):
                continue
            target = message.get("target", {})
            if (message.get("reason") == "compiler-artifact"
                    and target.get("name") == "codepursuit"
                    and "lib" in target.get("kind", [])
                    and Path(target.get("src_path", "")) == ROOT / "src/lib.rs"
                    and message.get("profile", {}).get("test") is True
                    and message.get("executable")):
                executable = Path(message["executable"]).resolve()
                if executable.is_relative_to(target_dir.resolve()):
                    matches.add(executable)
    if len(matches) != 1:
        raise RunFailed(f"cargo produced {len(matches)} matching lib test executables in its target directory")
    return matches.pop()


def build_test_binary(args, workspace, cancellation, build):
    target = workspace / "target"
    log = workspace / "build.log"
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target)
    command = ["cargo", "test", "--release", "--lib", "--no-run", "--message-format=json"]
    print("building release lib test binary", file=sys.stderr, flush=True)
    try:
        run_process(command, timeout=args.build_timeout, log_path=log, cancellation=cancellation,
                    record=build, env=env)
        require_success(build, cancellation, "build")
        try:
            return cargo_executable(log, target)
        except (OSError, RunFailed) as error:
            build["status"] = "failed"
            build["error"] = str(error)
            build["output_tail"] = output_tail(log)
            raise RunFailed(f"build: {error}") from error
    finally:
        log.unlink(missing_ok=True)


def run_baseline(args, workspace, cancellation, summary):
    collect_metadata(workspace, cancellation, summary)
    build = summary["build"]
    if args.test_binary is None:
        binary = build_test_binary(args, workspace, cancellation, build)
    else:
        binary = args.test_binary.expanduser().resolve()
    for index, count in enumerate(args.calls):
        cancellation.check()
        run = {"calls": count, "prepare": phase_record(), "measure": phase_record()}
        summary["runs"].append(run)
        with tempfile.TemporaryDirectory(prefix=f"calls-{count}-{index}-", dir=workspace) as temporary:
            work_dir = Path(temporary)
            for phase, timeout in (("prepare", args.prepare_timeout), ("measure", args.measure_timeout)):
                cancellation.check()
                print(f"{count} calls: {phase}", file=sys.stderr, flush=True)
                result_path = work_dir / f"{phase}.json"
                log = work_dir / f"{phase}.log"
                env = os.environ.copy()
                env.update({"CODEPURSUIT_PERF_WORK_DIR": str(work_dir),
                            "CODEPURSUIT_PERF_CALLS": str(count),
                            "CODEPURSUIT_PERF_HISTORY_SHAPE": args.history_shape,
                            "CODEPURSUIT_PERF_PHASE": phase,
                            "CODEPURSUIT_PERF_RESULT": str(result_path)})
                command = [str(binary), "--exact", TEST_NAME, "--ignored", "--nocapture", "--test-threads=1"]
                record = run[phase]
                try:
                    run_process(command, timeout=timeout, log_path=log, cancellation=cancellation,
                                record=record, env=env)
                    require_success(record, cancellation, f"{count} {phase}")
                    try:
                        with result_path.open(encoding="utf-8") as result:
                            record["metrics"] = json.load(result)
                    except (OSError, UnicodeError, json.JSONDecodeError) as error:
                        record["status"] = "failed"
                        record["error"] = f"could not read {phase} JSON: {type(error).__name__}: {error}"
                        record["output_tail"] = output_tail(log)
                        raise RunFailed(f"{count} {phase}: {record['error']}") from error
                    metrics = record["metrics"]
                    workload = metrics.get("workload") if isinstance(metrics, dict) else None
                    shape = workload.get("history_shape") if isinstance(workload, dict) else None
                    if shape != args.history_shape:
                        record["status"] = "failed"
                        record["error"] = (f"metrics.workload.history_shape: expected {args.history_shape!r}, "
                                           f"got {shape!r}")
                        record["output_tail"] = output_tail(log)
                        raise RunFailed(f"{count} {phase}: {record['error']}")
                    cancellation.check()
                finally:
                    log.unlink(missing_ok=True)


def main(argv=None):
    args = parse_args(argv)
    timestamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    output = (args.output or ROOT / "private" / "acceptance" / "batches" /
              f"history-perf-{timestamp}" / "summary.json").expanduser().absolute()
    cancellation = Cancellation()
    old_handlers = {signum: signal.signal(signum, cancellation.receive)
                    for signum in (signal.SIGINT, signal.SIGTERM)}
    try:
        output.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        descriptor = os.open(output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        result_file = os.fdopen(descriptor, "w", encoding="utf-8")
    except OSError as error:
        for signum, handler in old_handlers.items():
            signal.signal(signum, handler)
        print(f"cannot create summary {output}: {error}", file=sys.stderr)
        return 1

    external = args.test_binary is not None
    build = phase_record()
    build.update({"source": "external" if external else "cargo", "profile": None if external else "release",
                  "label": args.build_label})
    if external:
        build["status"] = "external"
    cpu, machine = linux_models()
    summary = {
        "schema_version": 1, "started_at_utc": utc_now(), "status": "running",
        "parameters": {"calls": args.calls, "history_shape": args.history_shape, "output": str(output),
                       "test_binary": str(args.test_binary) if external else None,
                       "build_label": args.build_label, "build_timeout_seconds": args.build_timeout,
                       "prepare_timeout_seconds": args.prepare_timeout,
                       "measure_timeout_seconds": args.measure_timeout},
        "git": {"revision": None, "dirty_paths": None},
        "platform": {"system": platform.system(), "release": platform.release(),
                     "machine": platform.machine(), "logical_cpus": os.cpu_count(),
                     "linux_cpu_model": cpu, "linux_machine_model": machine},
        "versions": {"python": sys.version, "rustc": None},
        "metadata_errors": {}, "build": build, "runs": [],
    }
    save_error = None
    try:
        try:
            with tempfile.TemporaryDirectory(prefix="codepursuit-history-") as temporary:
                try:
                    run_baseline(args, Path(temporary), cancellation, summary)
                    summary["status"] = "success"
                except Cancelled as error:
                    summary["status"] = "cancelled"
                    summary["error"] = str(error)
                except Exception as error:
                    summary["status"] = "failed"
                    summary["error"] = error_message(error)
        except Exception as error:
            message = error_message(error)
            if summary["status"] in ("failed", "cancelled"):
                summary["cleanup_error"] = message
            else:
                summary["status"] = "failed"
                summary["error"] = message
    finally:
        summary["finished_at_utc"] = utc_now()
        try:
            # Defer signals during cleanup and persist one that arrives while writing.
            while True:
                saved_signal = cancellation.signum
                if saved_signal is not None:
                    summary["status"] = "cancelled"
                    summary["cancellation_signal"] = signal.Signals(saved_signal).name
                    summary.setdefault("error", f"received {summary['cancellation_signal']}")
                result_file.seek(0)
                result_file.truncate()
                json.dump(summary, result_file, indent=2, ensure_ascii=True)
                result_file.write("\n")
                result_file.flush()
                os.fsync(result_file.fileno())
                if cancellation.signum == saved_signal:
                    break
        except Exception as error:
            save_error = error
        finally:
            result_file.close()
            for signum, handler in old_handlers.items():
                signal.signal(signum, handler)
    print(json.dumps({"output": str(output), "status": summary["status"]}))
    if "error" in summary:
        print(summary["error"], file=sys.stderr)
    if "cleanup_error" in summary:
        print(f"cleanup failed: {summary['cleanup_error']}", file=sys.stderr)
    if save_error:
        print(f"cannot save summary {output}: {save_error}", file=sys.stderr)
        return 1
    if cancellation.signum is not None:
        return 128 + cancellation.signum
    return 0 if summary["status"] == "success" else 1


if __name__ == "__main__":
    sys.exit(main())
