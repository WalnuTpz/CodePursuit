use super::*;
use codepursuit::WORKSPACE_PATCH_OPERATION;
use codepursuit_core::{
    CasSensitivity, ContextCompiler, InputAttachment, InputAttachmentPath,
    ProviderDispatchNotStarted, ProviderFailureClass, ProviderTerminal, ReducerAction,
    ReducerCommand, ResponseRejection, SafeProviderError, SemanticLedgerEntry, TurnInputSource,
    TurnTerminalState, UserInput, reduce,
};
use codepursuit_protocol::{
    CommandId, ReviewOutcomeCommittedPayload, ReviewStartedPayload, WorkspaceId,
};
use codepursuit_storage::{BackgroundResearchTaskSpec, MutationBlobInput};
use serde_json::json;
use std::io::Write;
use std::process::{Command, Stdio};

#[path = "../support/scripted_tools.rs"]
#[allow(dead_code)]
mod scripted_tools;

const SESSION: &str = "diagnostic-export";
const OBJECTIVE: &str = "PrivateChildObjective";
const CHILD_RESULT: &str = "PrivateChildResult";
const QUESTION: &str = "C6PrivateQuestion";
const ANSWER: &str = "C6PrivateAnswer";
const FILE: &str = "C6PrivateFile.rs";
const PATCH: &str = "C6PrivateEdit";
const ATTACHMENT: &str = "C6PrivateNotes.txt";
const QUOTED: &str = "C6QuotedLine";
const UNQUOTED: &str = "C6UnquotedLine";
const RAW_CODE: &str = "tenant_429_private";
const RAW_MESSAGE: &str = "C6PrivateProviderMessage";

fn record_session(
    database: &Path,
    authorization: AuthorizationDecision,
    approval: ApprovalDecision,
) -> String {
    let session = SessionId::new(SESSION).unwrap();
    let mut journal = SqliteRuntimeJournal::create(database, session).unwrap();
    let cas = database.with_added_extension("cas");
    journal.bind_cas_root(&cas).unwrap();
    let bytes = format!("{QUOTED}\n{UNQUOTED}").into_bytes();
    let notes = MutationBlobInput::new(bytes, "text/plain", CasSensitivity::Workspace).unwrap();
    let blob = journal.publish_input_attachment(&cas, &notes).unwrap();
    let digest = blob.digest().to_lower_hex();
    let path = InputAttachmentPath::new(ATTACHMENT).unwrap();
    let attachment = InputAttachment::new(path, blob).unwrap();
    let reader = journal.attachment_reader(&cas).unwrap().unwrap();
    let compiler = ContextCompiler::default().with_attachment_reader(reader);
    let mut driver = RuntimeDriver::with_context_compiler(compiler);

    let patch = json!({
        "schema_version": 1, "path": FILE,
        "edits": [{"old_text": "before", "new_text": PATCH}]
    });
    let mut planner = FakeToolPlanner::single(
        WORKSPACE_PATCH_OPERATION,
        patch.to_string(),
        vec![format!("workspace:{FILE}:write")],
        Vec::new(),
        EffectId::new("edit").unwrap(),
        EffectRecovery::SafeRetry,
    );
    let edit = ModelAttemptId::new("share-attempt-1").unwrap();
    let answer = ModelAttemptId::new("share-attempt-2").unwrap();
    let failure = ModelAttemptId::new("share-attempt-3").unwrap();
    let error =
        SafeProviderError::new(ProviderFailureClass::RateLimit, RAW_CODE, RAW_MESSAGE).unwrap();
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: edit.clone(),
            },
            events: scripted_tools::tool_batch_events(
                &edit,
                vec![(
                    ToolCallId::new("patch").unwrap(),
                    WORKSPACE_PATCH_OPERATION.to_owned(),
                    patch,
                )],
            ),
        },
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: answer.clone(),
            },
            events: scripted_tools::text_response_events(
                &answer,
                AssistantItemId::new("answer").unwrap(),
                format!("{ANSWER} quotes {QUOTED}"),
            ),
        },
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: failure.clone(),
            },
            events: vec![
                FixtureProviderEvent::TransportEnded {
                    attempt_id: failure.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: failure,
                    terminal: ProviderTerminal::failed(error),
                },
            ],
        },
    ]);
    let question = UserInput {
        text: QUESTION.to_owned(),
        attachments: vec![attachment],
    };
    let mut ids = DeterministicIds::new("share").unwrap();
    for (turn, input, expected) in [
        ("edit", question, TurnTerminalState::Committed),
        ("follow-up", "check again".into(), TurnTerminalState::Failed),
    ] {
        let terminal = driver
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut RecordingAuthorizer::new(authorization),
                &mut ScriptedApproval::new(approval),
                &mut MixedSensitivityExecutor { calls: 0 },
                &mut ids,
                TurnId::new(turn).unwrap(),
                input,
            )
            .unwrap();
        assert_eq!(terminal, expected);
    }
    journal
        .prepare_background_research_task(&BackgroundResearchTaskSpec {
            task_id: "task-private".to_owned(),
            child_session_id: "research-private".to_owned(),
            turn_id: "edit".to_owned(),
            attempt_id: "share-attempt-1".to_owned(),
            tool_call_id: "child".to_owned(),
            effect_id: "read".to_owned(),
            intent_digest: "fixture".to_owned(),
            objective: OBJECTIVE.to_owned(),
            model: "private-model".to_owned(),
            effort: None,
        })
        .unwrap();
    journal
        .mark_nonterminal_background_research_tasks_unknown(CHILD_RESULT)
        .unwrap();
    digest
}

fn fixture() -> (TestDirectory, PathBuf, String) {
    with_decisions(AuthorizationDecision::Allowed, ApprovalDecision::AllowOnce)
}

fn with_decisions(
    authorization: AuthorizationDecision,
    approval: ApprovalDecision,
) -> (TestDirectory, PathBuf, String) {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let digest = record_session(&database, authorization, approval);
    let config = directory.path().join("config.json");
    let settings = json!({
        "schema_version": 2, "database_path": database, "workspace_root": directory.path(),
        "session_id": SESSION, "workspace_id": "fixture-workspace",
        "provider": {
            "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "fixture", "account_profile": "fixture",
            "api_revision": "2026-10-22", "model": "fixture-model",
            "transport_options_fingerprint": "fixture", "api_surface": "chat_completions"
        },
        "builtin_policy": "read_only", "approval_policy": "deny",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    });
    std::fs::write(&config, settings.to_string()).unwrap();
    (directory, config, digest)
}

fn diagnostic_json(config: &Path) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["export", "--config"])
        .arg(config)
        .args(["--diagnostic", "--json", SESSION])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn diagnostic_after_attempt(
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    finish: Option<(ReducerAction, Vec<SemanticLedgerEntry>)>,
) -> Value {
    let (root, config, _) = fixture();
    let mut journal = SqliteRuntimeJournal::open(
        root.path().join("runtime.db"),
        SessionId::new(SESSION).unwrap(),
    )
    .unwrap();
    let input = SemanticLedgerEntry::UserInputAccepted {
        turn_id: turn_id.clone(),
        source: TurnInputSource::User,
        input: QUESTION.to_owned(),
        attachments: vec![],
    };
    let start = [
        (ReducerAction::StartTurn { turn_id }, vec![input]),
        (ReducerAction::StartModelAttempt { attempt_id }, vec![]),
    ];
    for (action, ledger) in start.into_iter().chain(finish) {
        let expected_revision = journal.projection().revision();
        let command = CommandId::new(format!("local-{}", expected_revision.0)).unwrap();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision,
                action,
            },
        )
        .unwrap();
        journal
            .commit(command, expected_revision, reduction, ledger)
            .unwrap();
    }
    drop(journal);
    diagnostic_json(&config)
}

#[test]
fn diagnostic_reports_local_rejection_of_a_completed_response() {
    let turn_id = TurnId::new("rejected").unwrap();
    let attempt_id = ModelAttemptId::new("rejected").unwrap();
    let rejection = ResponseRejection::ReplayCapacityExceeded {
        actual_bytes: 262_145,
        limit_bytes: 262_144,
    };
    let action = ReducerAction::RecordRejectedProviderBatch {
        attempt_id: attempt_id.clone(),
        usage: vec![],
        diagnostics: vec![],
        terminal: ProviderTerminal::completed(),
        rejection,
    };
    let entry = SemanticLedgerEntry::ProviderResponseRejectionRecorded {
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
        rejection,
    };
    let report = diagnostic_after_attempt(turn_id, attempt_id, Some((action, vec![entry])));
    assert_eq!(
        report["current_turn_attempt"]["terminal_code"],
        "provider.response_rejected"
    );
}

#[test]
fn diagnostic_reports_an_attempt_blocked_before_dispatch() {
    let attempt_id = ModelAttemptId::new("blocked").unwrap();
    let action = ReducerAction::RecordProviderDispatchNotStartedAndFail {
        attempt_id: attempt_id.clone(),
        dispatch_not_started: ProviderDispatchNotStarted::new(RAW_MESSAGE, false).unwrap(),
    };
    let report = diagnostic_after_attempt(
        TurnId::new("blocked").unwrap(),
        attempt_id,
        Some((action, vec![])),
    );
    assert_eq!(
        report["current_turn_attempt"]["terminal_code"],
        "provider.not_dispatched"
    );
    assert!(!report.to_string().contains(RAW_MESSAGE));
}

#[test]
fn diagnostic_excludes_the_internal_rewind_attempt() {
    let report = diagnostic_after_attempt(
        TurnId::new(format!("{SESSION}:rewind:turn")).unwrap(),
        codepursuit::rewind_attempt_id(&SessionId::new(SESSION).unwrap()),
        None,
    );
    assert_eq!(report["model_attempts"], 3);
    assert_eq!(report.get("current_turn_attempt"), Some(&Value::Null));
}

#[test]
fn diagnostic_distinguishes_denials_and_an_unconfirmed_review_after_reopen() {
    for (authorization, approval, denial) in [
        (
            AuthorizationDecision::Denied,
            ApprovalDecision::AllowOnce,
            "tool.authorization_denied",
        ),
        (
            AuthorizationDecision::Allowed,
            ApprovalDecision::Deny,
            "tool.approval_denied",
        ),
    ] {
        let (root, config, _) = with_decisions(authorization, approval);
        let mut journal = SqliteRuntimeJournal::open(
            root.path().join("runtime.db"),
            SessionId::new(SESSION).unwrap(),
        )
        .unwrap();
        let turn_id = TurnId::new("unconfirmed-review").unwrap();
        journal
            .commit_review_started(
                CommandId::new("start-review").unwrap(),
                journal.projection().revision(),
                ReviewStartedPayload {
                    turn_id: turn_id.clone(),
                    workspace_id: WorkspaceId::new("fixture-workspace").unwrap(),
                    target: "working tree".to_owned(),
                    task: "PrivateReview".to_owned(),
                    scope: "working_tree".to_owned(),
                    resolved_base: None,
                    resolved_head: None,
                    branch: None,
                    selected_paths: vec![FILE.to_owned()],
                    child_session_id: SessionId::new("research-private-review").unwrap(),
                    provider: "fixture".to_owned(),
                    model: "fixture-model".to_owned(),
                },
            )
            .unwrap();
        journal
            .commit_review_outcome(
                CommandId::new("end-review").unwrap(),
                journal.projection().revision(),
                ReviewOutcomeCommittedPayload {
                    turn_id,
                    outcome: EffectOutcome::OutcomeUnknown,
                    result: None,
                },
            )
            .unwrap();
        drop(journal);
        let report = diagnostic_json(&config);
        assert_eq!(
            report["codes"],
            json!([
                "provider.rate_limit",
                "review.outcome_unknown",
                denial,
                "turn.failed"
            ])
        );
        assert_eq!(report.get("current_turn_attempt"), Some(&Value::Null));
        assert!(!report.to_string().contains("PrivateReview"));
    }
}

#[test]
fn diagnostic_export_keeps_the_failure_class_without_private_session_content() {
    let (_directory, config, digest) = fixture();
    let export = |flags: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .args(["export", "--config"])
            .arg(&config)
            .args(flags)
            .arg(SESSION)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{flags:?} {stderr}");
        assert!(stderr.is_empty(), "{flags:?} {stderr}");
        String::from_utf8(output.stdout).unwrap()
    };

    let markers = [
        SESSION,
        QUESTION,
        ANSWER,
        FILE,
        PATCH,
        ATTACHMENT,
        QUOTED,
        RAW_CODE,
        RAW_MESSAGE,
        OBJECTIVE,
        CHILD_RESULT,
        digest.as_str(),
    ];
    for flags in [&[][..], &["--json"], &["--markdown"]] {
        let private = export(flags);
        for marker in markers {
            assert!(private.contains(marker), "{flags:?} missing {marker}");
        }
        assert!(!private.contains(UNQUOTED));
        if flags.contains(&"--markdown") {
            assert!(private.contains("Private reading copy"));
            assert!(private.contains("export --diagnostic"));
        } else {
            let archive: Value = serde_json::from_str(&private).unwrap();
            assert_eq!(archive["schema_version"], 2);
        }
    }
    for flags in [
        &["--diagnostic"][..],
        &["--diagnostic", "--json"],
        &["--diagnostic", "--markdown"],
    ] {
        let shared = export(flags);
        for marker in markers.into_iter().chain([
            UNQUOTED,
            SENSITIVE_RESULT,
            "task-private",
            "research-private",
            "private-model",
            "share-attempt-1",
        ]) {
            assert!(!shared.contains(marker), "{flags:?} leaked {marker}");
        }
        if flags.contains(&"--markdown") {
            assert!(
                shared.contains("Current turn attempt · 1 · `provider.rate_limit`"),
                "{shared}"
            );
        } else {
            let report: Value = serde_json::from_str(&shared).unwrap();
            assert_eq!(
                report["current_turn_attempt"],
                json!({"number": 1, "terminal_code": "provider.rate_limit"})
            );
            assert_eq!(report["schema_version"], 2);
            assert_eq!(report["kind"], "session_diagnostic");
            assert_eq!(report["current_turn"], "failed");
            assert_eq!(report["model_attempts"], 3);
            assert_eq!(report["tool_calls"], 1);
            assert_eq!(
                report["codes"],
                json!(["provider.rate_limit", "turn.failed"])
            );
        }
    }
}

#[test]
fn diagnostic_preview_releases_only_the_bytes_that_were_confirmed() {
    let (_directory, config, _) = fixture();
    for format in ["--json", "--markdown"] {
        let command = || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
            cmd.args(["export", "--config"])
                .arg(&config)
                .args(["--diagnostic", format, SESSION]);
            cmd
        };
        let report = command().output().unwrap();
        assert!(report.status.success(), "{report:?}");
        for answer in ["no\n", "", "yesterday\n", "yes\n"] {
            let mut child = command()
                .arg("--preview")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(answer.as_bytes())
                .unwrap();
            let preview = child.wait_with_output().unwrap();
            assert!(preview.status.success(), "{preview:?}");
            assert!(preview.stderr.starts_with(&report.stdout));
            if answer == "yes\n" {
                assert_eq!(preview.stdout, report.stdout);
            } else {
                assert!(preview.stdout.is_empty());
            }
        }
    }
    for flags in [
        &["--preview"][..],
        &["--diagnostic", "--diagnostic"],
        &["--diagnostic", "--preview", "--preview"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .args(["export", "--config"])
            .arg(&config)
            .args(flags)
            .arg(SESSION)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn missing_config_value_cannot_switch_a_diagnostic_to_private_export() {
    let (directory, config, _) = fixture();
    for option in ["--diagnostic", "--preview"] {
        std::fs::copy(&config, directory.path().join(option)).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .current_dir(directory.path())
            .args(["export", "--config", option, SESSION])
            .output()
            .unwrap();
        assert!(result.stdout.is_empty(), "private output after {option}");
        assert_eq!(result.status.code(), Some(2));
    }
}
