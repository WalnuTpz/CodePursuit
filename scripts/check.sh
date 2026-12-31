#!/usr/bin/env bash
set -euo pipefail

repository_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repository_root"

filters=()
skip_optional() {
    printf 'SKIP %s (%s)\n' "$1" "$2" >&2
    filters+=(--skip "$1")
}

if [[ -v CODEPURSUIT_REQUIRE_STRONG_SANDBOX ]]; then
    : "${CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT:?Set the Rust sysroot}"
    : "${CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT:?Set the Node.js installation root}"
    : "${CODEPURSUIT_TEST_RUST_ANALYZER_TOOLCHAIN_ROOT:?Set the sysroot with rust-analyzer and rust-src}"
else
    if [[ ! -v CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT || ! -v CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT ]]; then
        skip_optional strong_sandbox_runs_explicit_rust_and_node_toolchains_offline "Rust and Node.js roots required"
    fi
    if [[ ! -v CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT ]]; then
        skip_optional background_coding_observes_parent_node_toolchain_capability "Node.js root not set"
    fi
    if [[ ! -v CODEPURSUIT_TEST_RUST_ANALYZER_TOOLCHAIN_ROOT ]]; then
        skip_optional installed_rust_analyzer "Rust language tools root not set"
    fi
fi
if [[ ! -v CODEPURSUIT_TEST_JEDI_BUNDLE ]]; then
    skip_optional installed_jedi "Jedi bundle not set"
fi
if [[ ! -d /etc/alternatives ]]; then
    skip_optional strong_sandbox_resolves_system_c_compiler_alternative "/etc/alternatives is missing"
fi

python3 scripts/check_a0.py
python3 -B examples/test_review_diff.py
python3 -B examples/vim/test_selection.py -v
python3 -B scripts/run_evals.py validate
python3 -B -m unittest discover -s tests -p 'test_*.py'
if ! command -v node >/dev/null 2>&1; then
    echo "Node.js is required for the VS Code tests; that suite was not run." >&2
    exit 127
fi
node --test editors/vscode/test/*.test.js
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
# libtest prints two "successes:" headers per binary. Captured test output
# between them can include a child test runner's own "test result:" line.
unset RUST_TEST_NOCAPTURE
cargo test --locked --workspace --all-targets -- --show-output "${filters[@]}" | awk '
    BEGIN {
        if ("CODEPURSUIT_REQUIRE_STRONG_SANDBOX" in ENVIRON) {
            required["strong_sandbox_enforces_filesystem_network_environment_and_rlimit"] = 1
            required["strong_sandbox_runs_explicit_rust_and_node_toolchains_offline"] = 1
            required["coding_child::tests::background_coding_observes_parent_node_toolchain_capability"] = 1
            required["installed_rust_analyzer_resolves_cross_module_unicode_positions"] = 1
            required["installed_rust_analyzer_hover_tracks_inferred_type_and_read_version"] = 1
        }
    }
    /^successes:$/ { section++; next }
    section == 1 {
        if (/^---- .* stdout ----$/) name = $2
        if (/^SKIP:/) {
            print "SKIP " name substr($0, 6)
            skipped[name] = 1
        }
        next
    }
    section == 2 && /^    / { if (!($1 in skipped)) delete required[$1]; next }
    /^(failures:|test result:)/ { section = 0 }
    { print }
    END {
        for (name in required) {
            print "Required test did not pass: " name
            failed = 1
        }
        if (failed) exit 1
    }
' || {
    status=("${PIPESTATUS[@]}")
    exit "$((status[0] ? status[0] : status[1]))"
}
