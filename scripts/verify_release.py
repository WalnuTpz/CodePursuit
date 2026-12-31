#!/usr/bin/env python3
"""Verify a candidate against Git and offline Cargo metadata, optionally checking a publisher signature.
Requires the source toolchain and cached dependencies. Only --rebuild runs the binary.
"""

from __future__ import annotations

import argparse
from contextlib import nullcontext
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from typing import Any, Collection


sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_release


ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"
PAYLOAD_FILES = {
    "codepursuit",
    "config.example.json",
    "INSTALL.md",
    "SCHEMA_MIGRATION.md",
    "SBOM.spdx.json",
    "THIRD_PARTY_NOTICES.txt",
    "PROVENANCE.json",
}


class VerificationError(RuntimeError):
    pass


def tool(name: str) -> str:
    found = shutil.which(name)
    if found:
        return found
    raise VerificationError(f"required executable is unavailable: {name}")


def run(arguments: list[str], *, cwd: Path = ROOT, text: bool = True) -> str | bytes:
    process = subprocess.run(
        arguments,
        cwd=cwd,
        check=False,
        capture_output=True,
        text=text,
    )
    if process.returncode != 0:
        stderr = process.stderr.strip() if text else process.stderr.decode(errors="replace").strip()
        raise VerificationError(f"command failed ({' '.join(arguments)}): {stderr}")
    return process.stdout


def sha256_bytes(value: bytes) -> str:
    return hashlib.sha256(value).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def parse_digest(value: str) -> str:
    if not re.fullmatch(r"[a-fA-F0-9]{64}", value):
        raise argparse.ArgumentTypeError("expected a full SHA-256 digest (64 hex digits)")
    return value.lower()


def verify_detached_signature(record: bytes, signature: Path, keyring: Path) -> None:
    if not signature.is_file():
        raise VerificationError(f"publisher signature file is missing: {signature}")
    if not keyring.is_file() or keyring.samefile(signature):
        raise VerificationError(f"expected a separate publisher keyring file: {keyring}")
    try:
        with tempfile.TemporaryDirectory(prefix="codepursuit-gpgv-") as home:
            result = subprocess.run(
                [
                    "/usr/bin/gpgv", "--homedir", home, "--keyring", str(keyring),
                    "--weak-digest", "SHA1", "--status-fd", "1", "--", str(signature.absolute()), "-",
                ],
                input=record, capture_output=True, env={"LC_ALL": "C"},
            )
    except OSError as error:
        raise VerificationError(f"cannot check publisher signature with gpgv: {error}") from error
    if result.returncode:
        reason = result.stderr.decode(errors="replace").strip()
        raise VerificationError(f"publisher signature verification failed (gpgv {result.returncode}): {reason}")
    # VALIDSIG alone can also accompany an expired signature (EXPSIG).
    statuses = re.findall(rb"^\[GNUPG:\] (\w+)", result.stdout, re.MULTILINE)
    if b"VALIDSIG" not in statuses or statuses.count(b"GOODSIG") != statuses.count(b"VALIDSIG"):
        raise VerificationError("gpgv did not confirm a current, valid publisher signature")


def verify_checksum(
    archive: Path, expected: str | None = None, withdrawn: Collection[str] = (),
    *, signature: Path | None = None, trusted_keyring: Path | None = None,
) -> str:
    if (signature is None) != (trusted_keyring is None):
        raise VerificationError("--signature and --trusted-keyring must be supplied together")
    actual = sha256_file(archive)
    if actual in withdrawn:
        raise VerificationError(
            f"withdrawn archive {actual}. Do not install or run it. Preserve the previous program and data."
        )
    if expected is not None and actual != expected:
        raise VerificationError(f"archive SHA256 {actual} does not match the expected digest")
    checksum_path = archive.with_name(f"{archive.name}.sha256")
    try:
        record = checksum_path.read_bytes()
    except FileNotFoundError as error:
        raise VerificationError(f"checksum file is missing: {checksum_path}") from error
    fields = record.decode("utf-8").split()
    if len(fields) != 2 or fields[1] != archive.name:
        raise VerificationError("checksum file must contain one SHA256 entry for the archive")
    if fields[0] != actual:
        raise VerificationError("archive SHA256 does not match its checksum file")
    if signature is not None and trusted_keyring is not None:
        if record != f"{actual}  {archive.name}\n".encode():
            raise VerificationError("signed checksum must use two spaces and one final LF")
        if not trusted_keyring.is_absolute():
            raise VerificationError("--trusted-keyring requires an absolute path")
        keyring = trusted_keyring.resolve(strict=True)
        directory = archive.parent.resolve()
        if trusted_keyring.is_relative_to(directory) or keyring.is_relative_to(directory):
            raise VerificationError("keep the trusted publisher keyring outside the archive directory")
        verify_detached_signature(record, signature, keyring)
    return actual


def archive_payload(archive: Path) -> tuple[str, dict[str, bytes], list[tarfile.TarInfo]]:
    with tarfile.open(archive, mode="r:gz") as bundle:
        members = bundle.getmembers()
        roots = {member.name.split("/", 1)[0] for member in members}
        if len(roots) != 1:
            raise VerificationError("archive must contain exactly one top-level directory")
        root = roots.pop()
        expected = {root} | {f"{root}/{name}" for name in PAYLOAD_FILES}
        if len(members) != len(expected) or {member.name for member in members} != expected:
            raise VerificationError("archive entries do not match the release allowlist")
        payload: dict[str, bytes] = {}
        for member in members:
            if member.name == root:
                if not member.isdir():
                    raise VerificationError("the top-level archive entry must be a directory")
                continue
            if not member.isfile():
                raise VerificationError(f"release payload must be regular files: {member.name}")
            stream = bundle.extractfile(member)
            if stream is None:
                raise VerificationError(f"cannot read release payload: {member.name}")
            payload[member.name.removeprefix(f"{root}/")] = stream.read()
    return root, payload, members


def parse_json(payload: bytes, name: str) -> dict[str, Any]:
    try:
        value = json.loads(payload)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise VerificationError(f"{name} is not valid JSON: {error}") from error
    if not isinstance(value, dict):
        raise VerificationError(f"{name} must be a JSON object")
    return value


def git_blob(revision: str, path: str) -> bytes:
    return bytes(run([tool("git"), "show", f"{revision}:{path}"], text=False))


def verify_build_record(provenance: dict[str, Any], toolchain: bytes) -> None:
    if provenance["artifact"].get("binary") != "codepursuit":
        raise VerificationError("provenance binary must be codepursuit")
    if provenance["source"].get("tree") != "git archive source revision":
        raise VerificationError("provenance must record a git archive source revision")
    channel = tomllib.loads(toolchain.decode())["toolchain"]["channel"]
    build = provenance["build"]
    cargo = build.get("cargo")
    if not isinstance(cargo, str) or cargo.split()[:2] != ["cargo", channel]:
        raise VerificationError(f"provenance must record cargo {channel} from the source toolchain")
    rustc = build.get("rustc")
    if (
        not isinstance(rustc, list)
        or not rustc
        or not all(isinstance(line, str) for line in rustc)
        or rustc[0].split()[:2] != ["rustc", channel]
        or [line for line in rustc if line.startswith("release:")] != [f"release: {channel}"]
    ):
        raise VerificationError(f"provenance must record rustc {channel} from the source toolchain")


def verify_metadata(
    root: str,
    payload: dict[str, bytes],
    members: list[tarfile.TarInfo],
    expected_revision: str,
) -> tuple[str, str]:
    provenance = parse_json(payload["PROVENANCE.json"], "PROVENANCE.json")
    if provenance.get("schema_version") != 1:
        raise VerificationError("unsupported provenance schema")
    try:
        source = provenance["source"]
        artifact = provenance["artifact"]
        build = provenance["build"]
        revision = source["revision"]
        version = artifact["version"]
        source_epoch = source["commit_unix_seconds"]
    except (KeyError, TypeError) as error:
        raise VerificationError("provenance is missing a required release field") from error
    commit = run([
        tool("git"), "rev-parse", "--verify", "--end-of-options", f"{expected_revision}^{{commit}}"
    ])
    if commit.strip() != expected_revision:
        raise VerificationError("expected revision must be a full commit ID")
    if revision != expected_revision:
        raise VerificationError(
            f"provenance revision {revision} does not match expected revision {expected_revision}"
        )
    commit_epoch = int(run([tool("git"), "show", "-s", "--format=%ct", revision]))
    if source_epoch != commit_epoch:
        raise VerificationError("provenance timestamp does not match the source commit")
    if not isinstance(build, dict):
        raise VerificationError("provenance build must be an object")
    if root != f"codepursuit-{version}-{TARGET}":
        raise VerificationError("archive name does not match provenance version and target")
    if (
        build.get("target") != TARGET
        or build.get("profile") != "release"
        or build.get("features") != "default"
    ):
        raise VerificationError("provenance does not describe the required Linux release target")
    if build.get("locked") is not True or build.get("offline") is not True:
        raise VerificationError("provenance must record a locked, offline build")
    expected_hashes = {
        "codepursuit": artifact.get("binary_sha256"),
        "config.example.json": artifact.get("config_example_sha256"),
        "INSTALL.md": artifact.get("install_note_sha256"),
        "SCHEMA_MIGRATION.md": artifact.get("schema_migration_note_sha256"),
        "SBOM.spdx.json": artifact.get("sbom_sha256"),
        "THIRD_PARTY_NOTICES.txt": artifact.get("dependency_notice_sha256"),
    }
    for name, expected in expected_hashes.items():
        if expected != sha256_bytes(payload[name]):
            raise VerificationError(f"provenance digest does not match {name}")
    lock_bytes = git_blob(revision, "Cargo.lock")
    if source.get("cargo_lock_sha256") != sha256_bytes(lock_bytes):
        raise VerificationError("provenance Cargo.lock digest does not match the source revision")
    toolchain = git_blob(revision, "rust-toolchain.toml")
    if source.get("rust_toolchain_sha256") != sha256_bytes(toolchain):
        raise VerificationError("provenance rust-toolchain digest does not match the source revision")
    verify_build_record(provenance, toolchain)
    manifest = tomllib.loads(git_blob(revision, "Cargo.toml").decode())
    if manifest["workspace"]["package"]["version"] != version:
        raise VerificationError("provenance version does not match the source Cargo.toml")
    source_payloads = {
        "config.example.json": "examples/config.v2.json",
        "INSTALL.md": "docs/distribution/INSTALL.md",
        "SCHEMA_MIGRATION.md": "docs/distribution/SCHEMA_MIGRATION.md",
    }
    for name, source_path in source_payloads.items():
        if payload[name] != git_blob(revision, source_path):
            raise VerificationError(f"{name} does not match source revision {source_path}")
    for member in members:
        expected_mode = 0o755 if member.name in {root, f"{root}/codepursuit"} else 0o644
        if member.uid != 0 or member.gid != 0 or member.mode != expected_mode:
            raise VerificationError(f"archive metadata is not deterministic: {member.name}")
        if member.uname != "root" or member.gname != "root" or member.mtime != source_epoch:
            raise VerificationError(f"archive ownership or timestamp is not deterministic: {member.name}")
    verify_inventory(payload, revision, commit_epoch, lock_bytes, build.get("rust_flags"))
    return revision, version


def verify_inventory(
    payload: dict[str, bytes],
    revision: str,
    commit_epoch: int,
    lock_bytes: bytes,
    rust_flags: object,
) -> None:
    with tempfile.TemporaryDirectory(prefix="codepursuit-release-inventory-") as temporary:
        tree = build_release.clean_source_tree(Path(temporary), revision)
        environment, flags = build_release.fixed_build_environment(tree, commit_epoch)
        if rust_flags != flags:
            raise VerificationError("provenance rust_flags do not match the release build")
        sbom, notices, _ = build_release.locked_inventory(
            tree, environment, lock_bytes, revision, commit_epoch
        )
    if payload["SBOM.spdx.json"] != sbom:
        raise VerificationError("SBOM.spdx.json does not match the locked Cargo dependency graph")
    if payload["THIRD_PARTY_NOTICES.txt"] != notices:
        raise VerificationError("THIRD_PARTY_NOTICES.txt differs from the locked dependency list or upstream materials")


def verify_install_lifecycle(archive: Path, root: str, version: str, revision: str) -> None:
    with tempfile.TemporaryDirectory(prefix="codepursuit-release-install-") as temporary_name:
        temporary = Path(temporary_name)
        prefix = temporary / "prefix"
        prefix.mkdir()
        outside_sentinel = temporary / "outside-prefix.sentinel"
        outside_sentinel.write_text("unchanged\n", encoding="utf-8")

        run([tool("tar"), "-xzf", str(archive), "-C", str(prefix)])
        installed_root = prefix / root
        expected = {root} | {f"{root}/{name}" for name in PAYLOAD_FILES}
        actual = {path.relative_to(prefix).as_posix() for path in prefix.rglob("*")}
        if actual != expected:
            raise VerificationError("temporary prefix install does not match the archive allowlist")

        binary = installed_root / "codepursuit"
        reported_version = str(run([str(binary), "--version"], cwd=installed_root)).strip()
        if reported_version.splitlines()[:2] != [f"codepursuit {version}", f"Source archive {revision}"]:
            raise VerificationError(f"binary version or source does not match provenance: {reported_version!r}")
        help_text = str(run([str(binary), "--help"], cwd=installed_root))
        if "Usage:" not in help_text or "codepursuit --version" not in help_text or reported_version not in help_text:
            raise VerificationError("binary --help output is incomplete")

        smoke = prefix / "first-run-smoke"
        workspace = smoke / "workspace"
        workspace.mkdir(parents=True)
        database = smoke / "session.db"
        config = smoke / "config.json"
        smoke_config = json.loads(
            (installed_root / "config.example.json").read_text(encoding="utf-8")
        )
        smoke_config.update(
            {
                "database_path": str(database),
                "workspace_root": str(workspace),
                "session_id": "release-smoke-session",
                "workspace_id": "release-smoke-workspace",
                "builtin_policy": "read_only",
                "approval_policy": "deny",
                "instruction_policy": "disabled",
            }
        )
        smoke_config["provider"]["credential_env"] = "CODEPURSUIT_RELEASE_SMOKE_CREDENTIAL"
        config.write_text(json.dumps(smoke_config, indent=2) + "\n", encoding="utf-8")
        environment = os.environ.copy()
        environment["CODEPURSUIT_RELEASE_SMOKE_CREDENTIAL"] = "release-smoke-only"
        for phase in ("first run", "Session reopen"):
            process = subprocess.run(
                [str(binary), "headless", str(config)],
                cwd=installed_root,
                env=environment,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            if process.returncode != 0:
                raise VerificationError(
                    f"installed binary {phase} failed: {process.stderr.strip()}"
                )
            first_line = process.stdout.splitlines()[0] if process.stdout else ""
            try:
                disclosure = json.loads(first_line)
            except json.JSONDecodeError as error:
                raise VerificationError(
                    f"installed binary {phase} did not emit JSONL disclosure"
                ) from error
            if disclosure.get("kind") != "invocation.disclosure":
                raise VerificationError(
                    f"installed binary {phase} did not start with invocation disclosure"
                )
        if not database.is_file():
            raise VerificationError("installed binary first run did not create a durable Session")

        shutil.rmtree(smoke)
        shutil.rmtree(installed_root)
        if any(prefix.iterdir()):
            raise VerificationError("temporary prefix is not empty after uninstall")
        if outside_sentinel.read_text(encoding="utf-8") != "unchanged\n":
            raise VerificationError("install or uninstall changed a path outside its prefix")
        if set(temporary.iterdir()) != {prefix, outside_sentinel}:
            raise VerificationError("install or uninstall left a path outside its prefix")


def rebuild_twice(expected_archive: Path, expected_digest: str, revision: str) -> None:
    builder = ROOT / "scripts" / "build_release.py"
    with tempfile.TemporaryDirectory(prefix="codepursuit-release-rebuild-") as temporary_name:
        temporary = Path(temporary_name)
        rebuilt: list[Path] = []
        for index in (1, 2):
            output = temporary / f"build-{index}"
            run(
                [
                    sys.executable,
                    str(builder),
                    "--output-dir",
                    str(output),
                    "--revision",
                    revision,
                ]
            )
            archives = list(output.glob("*.tar.gz"))
            if len(archives) != 1:
                raise VerificationError("release rebuild did not produce exactly one archive")
            rebuilt.append(archives[0])
        digests = [sha256_file(path) for path in rebuilt]
        if digests[0] != digests[1]:
            raise VerificationError("two clean rebuilds produced different archive digests")
        if digests[0] != expected_digest:
            raise VerificationError(
                f"clean rebuild does not match supplied archive {expected_archive.name}"
            )


def verify(
    archive: Path, expected_revision: str, rebuild: bool,
    expected_sha256: str | None = None, withdrawn: Collection[str] = (),
    *, signature: Path | None = None, trusted_keyring: Path | None = None,
) -> None:
    if not archive.is_file():
        raise VerificationError(f"release archive does not exist: {archive}")
    digest = verify_checksum(
        archive, expected_sha256, withdrawn, signature=signature, trusted_keyring=trusted_keyring,
    )
    signed = signature is not None
    snapshot = tempfile.TemporaryDirectory(prefix="codepursuit-verify-") if signed or rebuild else nullcontext()
    with snapshot as temp:
        if temp:
            # Keep signed content and installation checks tied to the verified bytes.
            archive = shutil.copyfile(archive, Path(temp) / archive.name)
            if sha256_file(archive) != digest:
                raise VerificationError("archive changed during verification")
        root, payload, members = archive_payload(archive)
        revision, version = verify_metadata(root, payload, members, expected_revision)
        if rebuild:
            rebuild_twice(archive, digest, revision)
            verify_install_lifecycle(archive, root, version, revision)
    label = "archive and metadata" if signed else "unsigned archive and metadata"
    print(f"{label}: PASS ({archive.name})")
    print("publisher signature: PASS (.sha256)" if signed else "publisher signature: not checked")
    print("locked Cargo dependency graph and declared licenses: PASS")
    print("selected upstream materials from three locked archives: PASS")
    if expected_sha256:
        print("expected archive SHA256: PASS")
    if withdrawn:
        print("archive does not match the supplied withdrawn digests")
    if rebuild:
        print("two clean rebuilds and installation smoke test: PASS")
    else:
        print("rebuilds and installation smoke test: not run (use --rebuild)")
    print("latest withdrawal status: not checked")
    print(f"source revision: {revision}")
    print(f"archive sha256: {digest}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path, help="release .tar.gz archive")
    parser.add_argument(
        "--signature", type=Path,
        help="detached OpenPGP signature of the exact .sha256 file (requires --trusted-keyring)",
    )
    parser.add_argument(
        "--trusted-keyring", type=Path,
        help="absolute path to an independently trusted publisher keyring (requires --signature)",
    )
    parser.add_argument(
        "--expected-revision",
        help="source revision to require (default: current Git HEAD)",
    )
    parser.add_argument(
        "--expected-sha256",
        type=parse_digest,
        help="require the archive SHA-256 from an independently verified record",
    )
    parser.add_argument(
        "--withdrawn-sha256",
        action="append",
        type=parse_digest,
        default=[],
        help="reject this known withdrawn archive SHA-256 before unpacking (repeatable)",
    )
    parser.add_argument(
        "--rebuild",
        action="store_true",
        help="perform two clean provenance-revision builds and compare their archive bytes",
    )
    arguments = parser.parse_args()
    try:
        expected_revision = arguments.expected_revision
        if expected_revision is None:
            expected_revision = str(run([tool("git"), "rev-parse", "HEAD"])).strip()
        verify(
            arguments.archive.resolve(), expected_revision, arguments.rebuild,
            arguments.expected_sha256, arguments.withdrawn_sha256,
            signature=arguments.signature, trusted_keyring=arguments.trusted_keyring,
        )
    except (OSError, ValueError, KeyError, VerificationError, build_release.BuildError, tarfile.TarError) as error:
        print(f"release verification failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
