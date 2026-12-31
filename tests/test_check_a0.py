"""Exercise the boundary check with Cargo's actual package IDs and dependency kinds."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


CHECK = Path(__file__).resolve().parents[1] / "scripts/check_a0.py"


class ProductionGraphTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name)
        self.root = self.base / "app"
        (self.root / "scripts").mkdir(parents=True)
        shutil.copyfile(CHECK, self.root / "scripts/check_a0.py")
        self.package("app", "codepursuit", """
            [workspace]
            members = ["core", "protocol", "testkit"]
            resolver = "3"

            [dependencies]
            codepursuit-core = { path = "core" }
            ratatui = { path = "../ui" }

            [dev-dependencies]
            codepursuit-testkit = { path = "testkit" }
        """)
        self.package("app/core", "codepursuit-core")
        self.package("app/protocol", "codepursuit-protocol")
        self.package("app/testkit", "codepursuit-testkit")
        self.package("ui", "ratatui")

    def package(self, path, name, manifest="", version="1.0.0"):
        directory = self.base / path
        directory.mkdir(exist_ok=True)
        (directory / "lib.rs").touch()
        (directory / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "{version}"\nedition = "2024"\n'
            '[lib]\npath = "lib.rs"\n' + manifest
        )

    def check(self, *violations):
        env = dict(os.environ, CARGO_NET_OFFLINE="true")
        subprocess.run(["cargo", "generate-lockfile", "--quiet"], cwd=self.root, env=env, check=True)
        result = subprocess.run(
            [sys.executable, "scripts/check_a0.py"], cwd=self.root, env=env,
            capture_output=True, text=True,
        )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, int(bool(violations)), output)
        for path in violations:
            self.assertIn(path, output)

    def test_core_rejects_renamed_optional_build_and_target_dependencies(self):
        self.package("provider", "codepursuit-providers")
        self.package("host", "codepursuit-platform")
        self.package("app/core", "codepursuit-core", """
            [dependencies]
            backend = { package = "codepursuit-providers", path = "../../provider", optional = true }

            [target.'cfg(windows)'.dependencies]
            host = { package = "codepursuit-platform", path = "../../host" }

            [build-dependencies]
            ratatui = { path = "../../ui" }

            [dev-dependencies]
            ratatui = { path = "../../ui" }
        """)
        self.check(
            "codepursuit-core -> codepursuit-providers",
            "codepursuit-core -> codepursuit-platform",
            "codepursuit-core -> ratatui",
        )

    def test_core_rejects_sqlite_through_protocol_and_a_nonmember(self):
        self.package("app/core", "codepursuit-core", """
            [dependencies]
            codepursuit-protocol = { path = "../protocol" }
        """)
        self.package("app/protocol", "codepursuit-protocol", """
            [dependencies]
            codec = { path = "../../codec" }
        """)
        self.package("codec", "codec", """
            [dependencies]
            db = { package = "rusqlite", path = "../db" }
        """)
        self.package("db", "rusqlite")
        self.check("codepursuit-core -> codepursuit-protocol -> codec -> rusqlite")

    def test_external_helper_cannot_pull_testkit_into_production(self):
        self.package("app/core", "codepursuit-core", """
            [dependencies]
            helper = { path = "../../helper" }
        """)
        self.package("helper", "helper", """
            [dependencies]
            fixtures = { package = "codepursuit-testkit", path = "../app/testkit" }
        """)
        self.check("codepursuit-core -> helper -> codepursuit-testkit")

    def test_dev_only_edges_and_a_different_version_used_by_the_ui_are_allowed(self):
        self.package("app/core", "codepursuit-core", """
            [dependencies]
            helper = { path = "../../one" }

            [dev-dependencies]
            ratatui = { path = "../../ui" }
        """)
        self.package("one", "helper")
        self.package("ui", "ratatui", """
            [dependencies]
            helper = { path = "../two" }
        """)
        self.package("two", "helper", """
            [dependencies]
            crossterm = { path = "../terminal" }
        """, version="2.0.0")
        self.package("terminal", "crossterm")
        self.check()

    def test_reports_each_member_that_imports_testkit_in_production(self):
        for member in ("core", "protocol"):
            self.package(f"app/{member}", f"codepursuit-{member}", """
                [build-dependencies]
                fixtures = { package = "codepursuit-testkit", path = "../testkit" }
            """)
        self.check(
            "codepursuit-core -> codepursuit-testkit",
            "codepursuit-protocol -> codepursuit-testkit",
        )
