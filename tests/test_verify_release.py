"""Check candidate provenance, locked inventories and archive identity."""

from contextlib import redirect_stdout
from io import BytesIO, StringIO
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from unittest.mock import patch
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import build_release as builder
import verify_release as release


class BuildRecordTests(unittest.TestCase):
    def setUp(self):
        self.toolchain = b'[toolchain]\nchannel = "1.97.1"\n'
        self.record = {
            "source": {"tree": "git archive source revision"},
            "artifact": {"binary": "codepursuit"},
            "build": {
                "cargo": "cargo 1.97.1 (fixture)",
                "rustc": ["rustc 1.97.1 (fixture)", "release: 1.97.1"],
            },
        }

    def test_matches_the_archive_revision_not_the_local_installation(self):
        release.verify_build_record(self.record, self.toolchain)
        with self.assertRaisesRegex(release.VerificationError, "cargo 1.96.0"):
            release.verify_build_record(self.record, b'[toolchain]\nchannel = "1.96.0"\n')

    def test_missing_or_inconsistent_build_fields(self):
        for section, field, value in (
            ("source", "tree", "local checkout"),
            ("artifact", "binary", "other-program"),
            ("build", "cargo", None),
            ("build", "cargo", "cargo 1.97.10"),
            ("build", "rustc", []),
            ("build", "rustc", ["rustc 1.97.1", "release: 1.96.0", "release: 1.97.1"]),
            ("build", "rustc", ["rustc 1.97.1", "release: 1.96.0"]),
        ):
            with self.subTest(field=field, value=value):
                altered = {**self.record, section: {**self.record[section], field: value}}
                with self.assertRaisesRegex(release.VerificationError, field + "|archive"):
                    release.verify_build_record(altered, self.toolchain)


class InventoryTests(unittest.TestCase):
    def setUp(self):
        self.revision = "1" * 40
        self.lock = (
            b'[[package]]\nname="sample"\nversion="1.0.0"\nsource="registry+fixture"\n'
            b'checksum="' + b"a" * 64 + b'"\n'
        )
        self.metadata = {
            "packages": [
                {"id": "app", "name": "codepursuit", "version": "0.0.0", "manifest_path": "Cargo.toml"},
                {"id": "dep", "name": "sample", "version": "1.0.0", "source": "registry+fixture",
                 "license": "MIT"},
            ],
            "resolve": {"nodes": [
                {"id": "app", "deps": [{"pkg": "dep"}]},
                {"id": "dep", "deps": []},
            ]},
        }

    def notice_cache(self):
        home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.dict(os.environ, CARGO_HOME=str(home)))
        cache = home / "registry/cache/fixture"
        cache.mkdir(parents=True)

        def add(name, version, files):
            prefix = f"{name}-{version}"
            path = cache / f"{prefix}.crate"
            files[".cargo_vcs_info.json"] = b'{"git":{"sha1":"fixture"}}'
            files["Cargo.toml"] = b'[package]\nrepository="fixture"'
            with tarfile.open(path, "w:gz") as archive:
                for key, data in files.items():
                    member = tarfile.TarInfo(f"{prefix}/{key}")
                    member.size = len(data)
                    archive.addfile(member, BytesIO(data))
            self.lock += (
                f'[[package]]\nname="{name}"\nversion="{version}"\n'
                'source="registry+https://github.com/rust-lang/crates.io-index"\n'
                f'checksum="{builder.sha256_file(path)}"\n'
            ).encode()

        header = b'#define SQLITE_VERSION "fixture"\n#define SQLITE_SOURCE_ID "sample"\n'
        add("libsqlite3-sys", "0.38.2", {
            "LICENSE": b"SQLite binding text", "sqlite3/sqlite3.h": header, "sqlite3/sqlite3.c": header,
        })
        add("onig_sys", "69.9.1", {
            "LICENSE.md": b"Onig binding text", "oniguruma/COPYING": b"Onig native text",
            "oniguruma/src/oniguruma.h": b"#define ONIGURUMA_VERSION_MAJOR 6",
        })
        entry = struct.pack("<IQ4sQ4s", 0, 4, b"text", 4, b"path")
        credits = b"".join(struct.pack("<Q", n) + entry * n for n in (66, 12))
        add("two-face", "0.5.2+bat-0.26.1", {
            "LICENSE-APACHE": b"Apache fixture\r\n", "LICENSE-MIT": b"MIT fixture\n",
            "generated/syntaxes-onig-newlines.bin": struct.pack("<Q", 220),
            "generated/themes.bin": struct.pack("<Q", 32),
            "generated/acknowledgements_full.bin": zlib.compress(credits),
            "README.md": b"### `bat`'s NOTICE\nbat fixture",
            "src/acknowledgement/core_types.rs": b'const BAT_ACK: &str = "\ncredits";',
        })
        return cache

    def test_missing_or_changed_notice_archive_stops_inventory(self):
        cache = self.notice_cache()
        path = cache / "onig_sys-69.9.1.crate"
        with (
            patch.object(builder, "tool", return_value="cargo"),
            patch.object(builder, "run", return_value=json.dumps(self.metadata)),
        ):
            path.unlink()
            for message in ("Missing onig_sys", "SHA-256 mismatch for onig_sys"):
                with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                    builder.locked_inventory(cache, {}, self.lock, self.revision, 0)
                path.write_bytes(b"changed")

    def test_external_package_requires_a_matching_lock_checksum(self):
        lock = tomllib.loads(self.lock.decode())
        lock["package"][0]["version"] = "1.0.1"
        with self.assertRaisesRegex(builder.BuildError, "Cargo.lock checksum for sample 1.0.0"):
            builder.create_sbom(self.metadata, lock, self.revision, 0, builder.TARGET)

    def test_inventory_must_match_the_source_even_when_both_files_agree(self):
        self.notice_cache()
        lock = tomllib.loads(self.lock.decode())
        sbom, listing, _ = builder.create_sbom(self.metadata, lock, self.revision, 0, builder.TARGET)
        self.assertIn(b"a" * 64, sbom)
        self.assertIn(b"sample 1.0.0 | license: MIT", listing)
        tree = Path("fixture")
        _, flags = builder.fixed_build_environment(tree, 0)

        def check(inventory, licenses):
            payload = {"SBOM.spdx.json": inventory, "THIRD_PARTY_NOTICES.txt": licenses}
            release.verify_inventory(payload, self.revision, 0, self.lock, flags)

        with (
            patch.object(builder, "clean_source_tree", return_value=tree),
            patch.object(builder, "tool", return_value="cargo"),
            patch.object(builder, "run", return_value=json.dumps(self.metadata)),
        ):
            _, notices, _ = builder.locked_inventory(tree, {}, self.lock, self.revision, 0)
            self.assertTrue(notices.startswith(listing))
            for text in (b"SQLite binding text", b"Onig native text", b"Apache fixture\r\n",
                         b"MIT fixture\n", b"bat fixture", b"path\ntext"):
                self.assertIn(text, notices)
            check(sbom, notices)
            for altered in (listing, notices.replace(b"Onig native text", b"other text")):
                with self.assertRaisesRegex(release.VerificationError, "THIRD_PARTY_NOTICES"):
                    check(sbom, altered)
            wrong_license = notices.replace(b"MIT", b"ISC")
            with self.assertRaisesRegex(release.VerificationError, "THIRD_PARTY_NOTICES"):
                check(sbom, wrong_license)
            with self.assertRaisesRegex(release.VerificationError, "SBOM"):
                check(sbom.replace(b"MIT", b"ISC"), wrong_license)
            for changed in (
                sbom.replace(b"a" * 64, b"b" * 64),
                sbom.replace(b"DEPENDS_ON", b"DESCRIBES"),
            ):
                with self.assertRaisesRegex(release.VerificationError, "SBOM"):
                    check(changed, notices)


class ArchiveIdentityTests(unittest.TestCase):
    def test_withdrawal_precedes_unpack_and_rebuild_even_with_a_matching_pin(self):
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "candidate.tar.gz"
            archive.write_bytes(b"do not unpack")
            digest = builder.sha256_file(archive)
            archive.with_name(archive.name + ".sha256").write_text(f"{digest}  {archive.name}\n")
            result = subprocess.run(
                [
                    sys.executable, "-IBS", release.__file__, str(archive), "--rebuild",
                    "--expected-revision", "1" * 40, "--expected-sha256", digest,
                    "--withdrawn-sha256", "0" * 64, "--withdrawn-sha256", digest.upper(),
                ],
                text=True, capture_output=True,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn(f"withdrawn archive {digest}", result.stderr)
            self.assertNotIn("PASS", result.stdout)
            with self.assertRaisesRegex(release.VerificationError, "expected digest"):
                release.verify_checksum(archive, "0" * 64)


class PublisherSignatureTests(unittest.TestCase):
    def setUp(self):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.archive = directory / "download" / "candidate.tar.gz"
        self.archive.parent.mkdir()
        self.archive.write_bytes(b"candidate")
        self.digest = builder.sha256_file(self.archive)
        self.checksum = self.archive.with_suffix(".gz.sha256")
        self.record = f"{self.digest}  {self.archive.name}\n".encode()
        self.checksum.write_bytes(self.record)
        self.signature = self.archive.with_suffix(".gz.sha256.sig")
        self.signature.write_bytes(b"invalid signature")
        self.keyring = directory / "publisher.gpg"
        self.keyring.write_bytes(b"fixture")

    def test_cli_requires_both_inputs_and_stops_before_unpacking(self):
        signature = ["--signature", str(self.signature)]
        keyring = ["--trusted-keyring", str(self.keyring)]
        bundled = self.archive.parent / "publisher.gpg"
        bundled.touch()
        link = self.keyring.with_suffix(".link")
        link.symlink_to(bundled)
        for options, reason in (
            (signature, "together"),
            (keyring, "together"),
            (signature + ["--trusted-keyring", "relative.gpg"], "absolute"),
            (signature + ["--trusted-keyring", str(link)], "outside"),
            (signature + keyring, "publisher signature"),
        ):
            with self.subTest(options=options):
                result = subprocess.run(
                    [sys.executable, "-IBS", release.__file__, str(self.archive),
                     "--rebuild", "--expected-revision", "1" * 40, *options],
                    text=True, capture_output=True,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(reason, result.stderr)
                self.assertNotIn("PASS", result.stdout)

    def test_signed_checksum_must_be_the_exact_builder_record(self):
        for altered in (
            self.record.replace(b"  ", b" "), self.record.replace(b"\n", b"\r\n"),
            self.record.replace(b"candidate", b"other"), self.record * 2,
            self.record.replace(self.digest.encode(), b"0" * 64),
        ):
            self.checksum.write_bytes(altered)
            with self.subTest(record=altered), self.assertRaisesRegex(release.VerificationError, "checksum"):
                release.verify(self.archive, "1" * 40, True,
                               signature=self.signature, trusted_keyring=self.keyring)

    def test_missing_tool_or_unconfirmed_signature_never_reaches_unpack(self):
        expired = b"[GNUPG:] EXPSIG fixture\n[GNUPG:] VALIDSIG fixture\n"
        for result in (FileNotFoundError("/usr/bin/gpgv"), subprocess.CompletedProcess([], 0, expired)):
            with (
                self.subTest(result=result),
                patch.object(subprocess, "run", side_effect=[result]),
                patch.object(release, "archive_payload") as unpack,
                self.assertRaisesRegex(release.VerificationError, "publisher signature"),
            ):
                release.verify(self.archive, "revision", True,
                               signature=self.signature, trusted_keyring=self.keyring)
            unpack.assert_not_called()

    def test_unsigned_rebuild_uses_verified_bytes_if_download_changes(self):
        self.check_rebuild_with_changed_download()

    def test_signed_run_uses_verified_bytes_even_if_download_changes_during_rebuild(self):
        with patch.object(release, "verify_detached_signature") as verify_signature:
            output = self.check_rebuild_with_changed_download(
                signature=self.signature, trusted_keyring=self.keyring,
            )
        verify_signature.assert_called_once_with(self.record, self.signature, self.keyring)
        self.assertIn("publisher signature: PASS", output)
        self.assertNotIn("unsigned", output)

    def check_rebuild_with_changed_download(self, **options):
        def replace_download(*args):
            self.archive.write_bytes(b"different download")

        def check_install(path, *_):
            self.assertEqual(path.read_bytes(), b"candidate")

        with (
            patch.object(release, "archive_payload", return_value=("root", {}, [])),
            patch.object(release, "verify_metadata", return_value=("revision", "version")),
            patch.object(release, "rebuild_twice", side_effect=replace_download),
            patch.object(release, "verify_install_lifecycle", side_effect=check_install) as install,
            redirect_stdout(StringIO()) as output,
        ):
            release.verify(self.archive, "revision", True, expected_sha256=self.digest, **options)
            install.assert_called_once()
            return output.getvalue()

    def test_unsigned_candidate_does_not_claim_a_signature(self):
        with (
            patch.object(release.shutil, "copyfile") as copy,
            patch.object(release, "archive_payload", return_value=("root", {}, [])),
            patch.object(release, "verify_metadata", return_value=("revision", "version")),
            redirect_stdout(StringIO()) as output,
        ):
            release.verify(self.archive, "revision", False)
            copy.assert_not_called()
            self.assertIn("publisher signature: not checked", output.getvalue())
            self.assertIn("unsigned", output.getvalue())

    def test_gpgv_with_existing_ubuntu_signature(self):
        source = Path("/var/lib/apt/lists/archive.ubuntu.com_ubuntu_dists_noble_InRelease")
        keyring = Path("/usr/share/keyrings/ubuntu-archive-keyring.gpg")
        if not all(path.is_file() for path in (source, keyring, Path("/usr/bin/gpgv"))):
            self.skipTest("requires Ubuntu Noble's cached InRelease, archive keyring and gpgv")
        # The cleartext signature excludes the newline immediately before the armor.
        body, marker, signature = source.read_bytes().split(b"\n\n", 1)[1].partition(
            b"\n-----BEGIN PGP SIGNATURE-----"
        )
        self.signature.write_bytes(marker[1:] + signature)
        release.verify_detached_signature(body, self.signature, keyring)
        with self.assertRaisesRegex(release.VerificationError, "publisher signature"):
            release.verify_detached_signature(body + b"x", self.signature, keyring)
        with self.assertRaisesRegex(release.VerificationError, "publisher signature"):
            release.verify_detached_signature(body, self.signature, keyring.with_name("ubuntu-master-keyring.gpg"))
