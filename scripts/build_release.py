#!/usr/bin/env python3
"""Build one deterministic, unsigned Linux release candidate from Git HEAD."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import gzip
import hashlib
from io import BytesIO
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
from typing import Any
from urllib.parse import quote


sys.path.insert(0, str(Path(__file__).resolve().parent))
import inspect_notices


ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"
ARCHIVE_FILES = (
    "codepursuit",
    "config.example.json",
    "INSTALL.md",
    "SCHEMA_MIGRATION.md",
    "SBOM.spdx.json",
    "THIRD_PARTY_NOTICES.txt",
    "PROVENANCE.json",
)


class BuildError(RuntimeError):
    pass


def tool(name: str) -> str:
    found = shutil.which(name)
    if found:
        return found
    if name in {"cargo", "rustc", "rustup"}:
        fallback = Path.home() / ".cargo" / "bin" / name
        if fallback.is_file():
            return str(fallback)
    raise BuildError(f"required executable is unavailable: {name}")


def run(
    arguments: list[str],
    *,
    cwd: Path = ROOT,
    env: dict[str, str] | None = None,
    text: bool = True,
) -> str | bytes:
    process = subprocess.run(
        arguments,
        cwd=cwd,
        env=env,
        check=False,
        capture_output=True,
        text=text,
    )
    if process.returncode != 0:
        stderr = process.stderr.strip() if text else process.stderr.decode(errors="replace").strip()
        raise BuildError(f"command failed ({' '.join(arguments)}): {stderr}")
    return process.stdout


def sha256_bytes(value: bytes) -> str:
    return hashlib.sha256(value).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def json_bytes(value: Any) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True, ensure_ascii=False) + "\n").encode()


def clean_source_tree(destination: Path, revision: str) -> Path:
    archive = destination / "source.tar"
    source = destination / "source"
    source.mkdir()
    run(
        [
            tool("git"),
            "archive",
            "--format=tar",
            f"--output={archive}",
            revision,
        ]
    )
    run([tool("tar"), "-xf", str(archive), "-C", str(source)])
    return source


def fixed_build_environment(source: Path, source_epoch: int) -> tuple[dict[str, str], list[str]]:
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    rust_flags = [
        f"--remap-path-prefix={source}=/usr/src/codepursuit",
        f"--remap-path-prefix={cargo_home}=/usr/local/cargo",
        "-Cstrip=symbols",
        "-Clink-arg=-Wl,--build-id=none",
    ]
    environment = os.environ.copy()
    for name in (
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_TARGET_DIR",
        "CC",
        "CFLAGS",
        "CPPFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
        "RUSTC_WRAPPER",
        "RUSTFLAGS",
    ):
        environment.pop(name, None)
    environment.update(
        {
            "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(rust_flags),
            "CARGO_INCREMENTAL": "0",
            "CARGO_TARGET_DIR": str(source / "target"),
            "LANG": "C",
            "LC_ALL": "C",
            "RUSTUP_AUTO_INSTALL": "0",
            "SOURCE_DATE_EPOCH": str(source_epoch),
            "TZ": "UTC",
        }
    )
    recorded_flags = [
        "--remap-path-prefix=<clean-source>=/usr/src/codepursuit",
        "--remap-path-prefix=<cargo-home>=/usr/local/cargo",
        "-Cstrip=symbols",
        "-Clink-arg=-Wl,--build-id=none",
    ]
    return environment, recorded_flags


def package_graph(metadata: dict[str, Any]) -> tuple[dict[str, Any], set[str], list[tuple[str, str]]]:
    packages = {package["id"]: package for package in metadata["packages"]}
    roots = [
        package
        for package in metadata["packages"]
        if package["name"] == "codepursuit" and Path(package["manifest_path"]).name == "Cargo.toml"
    ]
    if len(roots) != 1:
        raise BuildError("Cargo metadata must contain exactly one root codepursuit package")
    root = roots[0]
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    included = {root["id"]}
    relationships: list[tuple[str, str]] = []
    pending = [root["id"]]
    while pending:
        package_id = pending.pop()
        for dependency in nodes[package_id]["deps"]:
            kinds = dependency.get("dep_kinds", [])
            if kinds and all(kind.get("kind") == "dev" for kind in kinds):
                continue
            dependency_id = dependency["pkg"]
            relationships.append((package_id, dependency_id))
            if dependency_id not in included:
                included.add(dependency_id)
                pending.append(dependency_id)
    return root, included, sorted(set(relationships))


def spdx_id(package: dict[str, Any]) -> str:
    label = re.sub(r"[^A-Za-z0-9.-]", "-", f"{package['name']}-{package['version']}")
    identity = "\0".join(
        (package["name"], package["version"], package.get("source") or "workspace")
    )
    suffix = hashlib.sha256(identity.encode()).hexdigest()[:12]
    return f"SPDXRef-Package-{label}-{suffix}"


def lock_checksums(lock: dict[str, Any]) -> dict[tuple[str, str, str | None], str]:
    return {
        (item["name"], item["version"], item.get("source")): item["checksum"]
        for item in lock["package"]
        if "checksum" in item
    }


def create_sbom(
    metadata: dict[str, Any],
    lock: dict[str, Any],
    revision: str,
    source_epoch: int,
    target: str,
) -> tuple[bytes, bytes, str]:
    root, included, relationships = package_graph(metadata)
    packages = {package["id"]: package for package in metadata["packages"]}
    checksums = lock_checksums(lock)
    identifiers = {package_id: spdx_id(packages[package_id]) for package_id in included}
    spdx_packages = []
    for package_id in sorted(included, key=lambda item: (packages[item]["name"], packages[item]["version"], item)):
        package = packages[package_id]
        source = package.get("source")
        checksum = checksums.get((package["name"], package["version"], source))
        if source is not None and not checksum:
            raise BuildError(f"missing Cargo.lock checksum for {package['name']} {package['version']}")
        entry: dict[str, Any] = {
            "SPDXID": identifiers[package_id],
            "copyrightText": "NOASSERTION",
            "downloadLocation": "NOASSERTION",
            "externalRefs": [
                {
                    "referenceCategory": "PACKAGE-MANAGER",
                    "referenceLocator": f"pkg:cargo/{quote(package['name'], safe='')}@{quote(package['version'], safe='')}",
                    "referenceType": "purl",
                }
            ],
            "filesAnalyzed": False,
            "licenseConcluded": "NOASSERTION",
            "licenseDeclared": package.get("license") or "NOASSERTION",
            "name": package["name"],
            "primaryPackagePurpose": "APPLICATION" if package_id == root["id"] else "LIBRARY",
            "versionInfo": package["version"],
        }
        if checksum:
            entry["checksums"] = [{"algorithm": "SHA256", "checksumValue": checksum}]
        spdx_packages.append(entry)
    relationship_entries = [
        {
            "spdxElementId": "SPDXRef-DOCUMENT",
            "relationshipType": "DESCRIBES",
            "relatedSpdxElement": identifiers[root["id"]],
        }
    ]
    relationship_entries.extend(
        {
            "spdxElementId": identifiers[parent],
            "relationshipType": "DEPENDS_ON",
            "relatedSpdxElement": identifiers[dependency],
        }
        for parent, dependency in relationships
    )
    created = datetime.fromtimestamp(source_epoch, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    sbom = {
        "SPDXID": "SPDXRef-DOCUMENT",
        "creationInfo": {
            "created": created,
            "creators": ["Tool: codepursuit/scripts/build_release.py"],
        },
        "dataLicense": "CC0-1.0",
        "documentNamespace": f"urn:codepursuit:spdx:{revision}:{target}",
        "name": f"codepursuit-{root['version']}-{target}",
        "packages": spdx_packages,
        "relationships": relationship_entries,
        "spdxVersion": "SPDX-2.3",
    }
    notices = [
        "CodePursuit third-party dependency notices",
        "Format: codepursuit.dependency-notice.v1",
        f"Source revision: {revision}",
        "Generated from the locked non-development Cargo dependency graph.",
        "",
    ]
    external_packages = [
        packages[package_id]
        for package_id in included
        if packages[package_id].get("source") is not None
    ]
    for package in sorted(external_packages, key=lambda item: (item["name"], item["version"])):
        license_name = package.get("license") or "NOASSERTION"
        repository = package.get("repository") or "not declared"
        notices.append(f"{package['name']} {package['version']} | license: {license_name} | source: {repository}")
    return json_bytes(sbom), ("\n".join(notices) + "\n").encode(), root["version"]


def locked_inventory(
    source: Path,
    environment: dict[str, str],
    lock_bytes: bytes,
    revision: str,
    source_epoch: int,
) -> tuple[bytes, bytes, str]:
    metadata = run(
        [
            tool("cargo"), "metadata", "--locked", "--offline",
            "--format-version", "1", "--filter-platform", TARGET,
        ],
        cwd=source,
        env=environment,
    )
    packages = tomllib.loads(lock_bytes.decode())
    sbom, listing, version = create_sbom(json.loads(metadata), packages, revision, source_epoch, TARGET)
    appendix = (
        b"\nAppendix - Selected upstream materials\n"
        b"Package licenses, native notices and embedded resource credits from "
        b"libsqlite3-sys, onig_sys and two-face.\n\n"
    )
    return sbom, listing + appendix + inspect_notices.render(packages["package"]), version


def write_deterministic_archive(
    archive: Path,
    bundle_name: str,
    files: dict[str, bytes],
    source_epoch: int,
) -> None:
    temporary = archive.with_suffix(archive.suffix + ".tmp")
    with temporary.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=source_epoch) as compressed:
            with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                directory = tarfile.TarInfo(bundle_name)
                directory.type = tarfile.DIRTYPE
                directory.mode = 0o755
                directory.uid = directory.gid = 0
                directory.uname = directory.gname = "root"
                directory.mtime = source_epoch
                tar.addfile(directory)
                for name in ARCHIVE_FILES:
                    content = files[name]
                    info = tarfile.TarInfo(f"{bundle_name}/{name}")
                    info.size = len(content)
                    info.mode = 0o755 if name == "codepursuit" else 0o644
                    info.uid = info.gid = 0
                    info.uname = info.gname = "root"
                    info.mtime = source_epoch
                    tar.addfile(info, BytesIO(content))
    temporary.replace(archive)


def build(output_directory: Path, revision_reference: str = "HEAD") -> tuple[Path, Path]:
    if sys.platform != "linux":
        raise BuildError("the local release candidate builder supports Linux/WSL only")
    revision = str(
        run([tool("git"), "rev-parse", "--verify", "--end-of-options", f"{revision_reference}^{{commit}}"])
    ).strip()
    source_epoch = int(str(run([tool("git"), "show", "-s", "--format=%ct", revision])).strip())
    with tempfile.TemporaryDirectory(prefix="codepursuit-release-") as temporary_name:
        temporary = Path(temporary_name)
        source = clean_source_tree(temporary, revision)
        lock_bytes = (source / "Cargo.lock").read_bytes()
        toolchain_bytes = (source / "rust-toolchain.toml").read_bytes()
        channel = tomllib.loads(toolchain_bytes.decode())["toolchain"]["channel"]
        environment, recorded_flags = fixed_build_environment(source, source_epoch)
        environment["CODEPURSUIT_ARCHIVE_REVISION"] = revision
        cargo = tool("cargo")
        rustc = tool("rustc")
        cargo_version = str(run([cargo, "--version"], cwd=source, env=environment)).strip()
        if cargo_version.split()[:2] != ["cargo", channel]:
            raise BuildError(f"rust-toolchain.toml requires cargo {channel}, found {cargo_version}")
        rustc_verbose = str(run([rustc, "-Vv"], cwd=source, env=environment)).strip()
        rustc_release = next(
            (line.removeprefix("release: ") for line in rustc_verbose.splitlines() if line.startswith("release: ")),
            "",
        )
        if rustc_release != channel:
            raise BuildError(f"rust-toolchain.toml requires {channel}, active rustc is {rustc_release or 'unknown'}")
        sbom_bytes, notices_bytes, version = locked_inventory(
            source, environment, lock_bytes, revision, source_epoch
        )
        run(
            [cargo, "build", "--locked", "--offline", "--release", "--target", TARGET],
            cwd=source,
            env=environment,
        )
        binary_bytes = (source / "target" / TARGET / "release" / "codepursuit").read_bytes()
        config_bytes = (source / "examples" / "config.v2.json").read_bytes()
        install_bytes = (source / "docs" / "distribution" / "INSTALL.md").read_bytes()
        schema_migration_bytes = (
            source / "docs" / "distribution" / "SCHEMA_MIGRATION.md"
        ).read_bytes()
        provenance = {
            "schema_version": 1,
            "artifact": {
                "binary": "codepursuit",
                "binary_sha256": sha256_bytes(binary_bytes),
                "config_example_sha256": sha256_bytes(config_bytes),
                "dependency_notice_sha256": sha256_bytes(notices_bytes),
                "install_note_sha256": sha256_bytes(install_bytes),
                "schema_migration_note_sha256": sha256_bytes(schema_migration_bytes),
                "sbom_sha256": sha256_bytes(sbom_bytes),
                "version": version,
            },
            "build": {
                "cargo": cargo_version,
                "features": "default",
                "locked": True,
                "offline": True,
                "profile": "release",
                "rust_flags": recorded_flags,
                "rustc": rustc_verbose.splitlines(),
                "target": TARGET,
            },
            "source": {
                "cargo_lock_sha256": sha256_bytes(lock_bytes),
                "commit_unix_seconds": source_epoch,
                "revision": revision,
                "rust_toolchain_sha256": sha256_bytes(toolchain_bytes),
                "tree": "git archive source revision",
            },
        }
        files = {
            "codepursuit": binary_bytes,
            "config.example.json": config_bytes,
            "INSTALL.md": install_bytes,
            "SCHEMA_MIGRATION.md": schema_migration_bytes,
            "SBOM.spdx.json": sbom_bytes,
            "THIRD_PARTY_NOTICES.txt": notices_bytes,
            "PROVENANCE.json": json_bytes(provenance),
        }
        bundle_name = f"codepursuit-{version}-{TARGET}"
        output_directory.mkdir(parents=True, exist_ok=True)
        archive = output_directory / f"{bundle_name}.tar.gz"
        write_deterministic_archive(archive, bundle_name, files, source_epoch)
        checksum = archive.with_name(f"{archive.name}.sha256")
        checksum.write_text(f"{sha256_file(archive)}  {archive.name}\n", encoding="utf-8")
        return archive, checksum


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=ROOT / "dist",
        help="directory for the archive and SHA256 file (default: dist)",
    )
    parser.add_argument(
        "--revision",
        default="HEAD",
        help="source commit to export (default: HEAD; used by exact-revision rebuild verification)",
    )
    arguments = parser.parse_args()
    try:
        archive, checksum = build(arguments.output_dir.resolve(), arguments.revision)
    except (BuildError, KeyError, OSError, ValueError, tarfile.TarError) as error:
        print(f"release build failed: {error}", file=sys.stderr)
        return 1
    print(f"unsigned release candidate: {archive}")
    print(f"checksum: {checksum}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
