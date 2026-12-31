//! A stalled MCP discovery must not consume the startup window of its peers.
#[path = "support/scripted_tools.rs"]
mod scripted_tools;
use codepursuit::{Product, ProductConfig};
use codepursuit_core::WorkspaceRelativePathV1;
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::{EffectOutcome, SessionId, WorkspaceId};
use scripted_tools::{ScriptedProvider, outcome_texts, run};
use serde_json::json;
use std::fs;
use std::os::unix::net::UnixDatagram;
use std::time::Duration;

const PEER: &str = r#"
import json, runpy, socket, sys, time
from pathlib import Path

mode = sys.argv[1]
if mode == "slow":
    request = json.loads(sys.stdin.readline())
    limit = time.monotonic() + 5
    while not Path("ready").exists() and time.monotonic() < limit:
        time.sleep(0.01)
    message = "peers started" if Path("ready").exists() else "peers blocked"
    print(json.dumps({"jsonrpc":"2.0", "id":request["id"],
                      "error":{"code":-32603, "message":message}}), flush=True)
    sys.exit(0)
with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notice:
    notice.sendto(mode.encode(), "startup.sock")
if mode == "lsp":
    runpy.run_path("server.py")
    sys.exit(0)
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "server/discover":
        result = {"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}
    elif request["method"] == "tools/list":
        result = {"tools":[{"name":"inspect", "inputSchema":{"type":"object"}}]}
    else:
        assert request["method"] == "tools/call"
        result = {"content":[{"type":"text","text":"MCP peer answered"}]}
    result["resultType"] = "complete"
    print(json.dumps({"jsonrpc":"2.0", "id":request["id"], "result":result}), flush=True)
"#;

#[test]
fn slow_mcp_allows_healthy_peers_and_reopen_checks_new_utf16_positions() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("peer.py"), PEER).unwrap();
    fs::write(
        work.join("server.py"),
        include_str!("support/lsp_fixture.py"),
    )
    .unwrap();
    fs::write(work.join("lib.py"), "def answer(): return 42\n").unwrap();
    let file = work.join("main.py");
    fs::write(&file, "from lib import answer\r\nprint('😀', answer())\r\n").unwrap();
    let notices = UnixDatagram::bind(work.join("startup.sock")).unwrap();
    notices
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    let config = || {
        ProductConfig::from_json(&json!({
        "schema_version":2, "database_path":root.path().join("session.db"),
        "workspace_root":work, "workspace_id":"work", "session_id":"parent",
        "provider":{"kind":"custom", "api_surface":"chat_completions",
            "origin":"http://127.0.0.1:1", "base_path":"/v1", "destination_fingerprint":"local",
            "api_revision":"chat-completions-v1", "model":"fixture", "transport_options_fingerprint":"test"},
        "builtin_policy":"read_only", "approval_policy":"allow_once", "instruction_policy":"disabled",
        "egress":{"expires_at_unix_ms":u64::MAX},
        "mcp_servers":[{"id":"slow", "command":["python3","peer.py","slow"]},
            {"id":"healthy", "command":["python3","peer.py","mcp"]}],
        "lsp_servers":[{"id":"python","language_id":"python",
            "command":["python3","peer.py","lsp","--checked-cross-module"]}]
    }).to_string()).unwrap()
    };
    let workspace = ManagedWorkspace::open(&work, WorkspaceId::new("work").unwrap()).unwrap();
    let position = |column| {
        let version = workspace
            .read_file_metadata(&WorkspaceRelativePathV1::new("main.py").unwrap())
            .unwrap();
        json!({"path":"main.py","line":1,"character":column,"read_version":version.read_version()})
    };
    let mut product = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut messages = Vec::new();
            for _ in 0..2 {
                let mut buf = [0; 3];
                assert_eq!(notices.recv(&mut buf).unwrap(), 3);
                messages.push(buf);
            }
            messages.sort();
            assert_eq!(messages, [*b"lsp", *b"mcp"]);
            fs::write(work.join("ready"), "").unwrap();
        });
        Product::open_or_create(config(), ProcessCancellation::default(), |_| {}).unwrap()
    });
    let original = position(13);
    let mut provider = ScriptedProvider {
        calls: [
            ("workspace.read", json!({"path":"main.py"})),
            ("mcp.healthy.inspect", json!({})),
            ("lsp.python.hover", original.clone()),
        ]
        .into(),
        ..Default::default()
    };
    let (_, diagnostics) = run(product.parts_mut().0, &mut provider);
    assert!(diagnostics.contains("peers started"), "{diagnostics}");
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 3, "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .all(|(kind, _)| *kind == EffectOutcome::Applied),
        "{outcomes:?}"
    );
    assert!(outcomes[0].1.contains("from lib import answer"));
    assert!(outcomes[1].1.contains("MCP peer answered"));
    assert!(outcomes[2].1.contains("示例说明"));
    drop(product);

    fs::write(
        &file,
        "from lib import answer\r\nprint('😀😀', answer())\r\n",
    )
    .unwrap();
    let mut reopened = Product::open_existing(
        config(),
        SessionId::new("parent").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    provider.calls.extend([
        ("lsp.python.references", original),
        ("lsp.python.references", position(8)),
        ("lsp.python.references", position(15)),
    ]);
    let runtime = reopened.parts_mut().0;
    run(runtime, &mut provider);
    let view = serde_json::to_string(&runtime.product_view()).unwrap();
    assert!(view.contains("read_version does not match"), "{view}");
    assert!(view.contains("inside a UTF-16 surrogate pair"), "{view}");
    let outcomes = outcome_texts(&provider);
    let (kind, text) = outcomes.last().unwrap();
    assert_eq!(*kind, EffectOutcome::Applied, "{text}");
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        value["result"][2]["range"]["start"],
        json!({"line":1,"character":14})
    );
    assert_eq!(
        value["document"]["read_version"],
        position(15)["read_version"]
    );
}
