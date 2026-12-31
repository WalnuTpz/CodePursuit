use super::*;
use codepursuit_core::{ReducerEvent, TurnTerminalState};

const COMMAND: &str = r"printf 'ran\n' >> shell-runs && printf +";
const OUTPUT_ERROR: &str = "test terminal closed while displaying shell output";

struct LockOnOutput {
    shell: LocalShellAdapter,
    writer: rusqlite::Connection,
    fail_output: bool,
}

impl OwnerAdapter for LockOnOutput {
    type Input = ();
    type Metadata = ();

    fn initial_state(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.shell.initial_state(runtime)
    }

    fn input_closed(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        self.shell.input_closed(runtime)
    }

    fn action(&mut self, input: (), runtime: &mut SessionRuntime) -> io::Result<OwnerAction<()>> {
        self.shell.action(input, runtime)
    }

    fn accepted(&mut self, metadata: &()) -> io::Result<()> {
        self.shell.accepted(metadata)
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        cursor: EventSequence,
    ) -> io::Result<OwnerControl> {
        self.shell.state_changed(runtime, cursor)
    }

    fn problem(&mut self, _: &mut SessionRuntime, problem: &InterfaceProblem) -> io::Result<()> {
        panic!("unexpected shell problem: {}", problem.message)
    }

    fn wants_process_output(&self) -> bool {
        true
    }

    fn process_output(&mut self, output: ProcessLiveOutput) -> io::Result<()> {
        // The shell signals only after the append. The owner drains output
        // before committing the result even if the child has already exited.
        assert!(matches!(output.owner, ProcessOutputOwner::LocalShell(_)));
        assert_eq!(output.stdout, "+");
        self.writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        if self.fail_output {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, OUTPUT_ERROR));
        }
        Ok(())
    }
}

#[test]
fn busy_shell_settlement_recovers_once_without_rerunning_the_command() {
    check_busy_shell_settlement(false);
}

#[test]
fn busy_shell_settlement_preserves_output_and_sqlite_errors() {
    check_busy_shell_settlement(true);
}

fn check_busy_shell_settlement(fail_output: bool) {
    let (directory, session_id, workspace_id, descriptor, initial) = runtime_fixture(
        "busy-shell-settlement",
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
    );
    let root = A121Root(directory);
    let database = root.0.join("runtime.db");
    let marker = root.0.join("shell-runs");
    let mut runtime = initial;
    let (mut provider, sends, preparations, _) = test_provider();
    let mut adapter = LockOnOutput {
        shell: shell_adapter(
            Some(TestAction::Shell(COMMAND.to_owned())),
            true,
            false,
            Arc::clone(&sends),
        ),
        writer: rusqlite::Connection::open(&database).unwrap(),
        fail_output,
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    sender.send(OwnerEvent::Input(())).unwrap();
    let error = serve_owner(
        &mut runtime,
        &mut provider,
        &mut adapter,
        &sender,
        &receiver,
    )
    .expect_err("the second writer must block shell settlement");
    adapter.writer.execute_batch("ROLLBACK").unwrap();
    drop(adapter);
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran\n");
    let shell = runtime.current_local_shell().unwrap();
    assert!(shell.outcome().is_none());
    let started = shell.started().clone();
    assert_eq!(started.command, COMMAND);
    drop(runtime);

    for already_recovered in [false, true] {
        let mut reopened = SessionRuntime::open(
            &database,
            &root.0,
            session_id.clone(),
            workspace_id.clone(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let shell = reopened.current_local_shell().unwrap();
        assert_eq!(shell.started(), &started);
        assert_eq!(shell.outcome().is_some(), already_recovered);

        let mut adapter = shell_adapter(None, false, false, Arc::clone(&sends));
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(
            &mut reopened,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        let events = reopened
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .map(|record| record.event())
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                &ReducerEvent::LocalShellStarted {
                    shell: started.clone(),
                },
                &ReducerEvent::LocalShellOutcomeCommitted {
                    shell: LocalShellOutcomeCommittedPayload {
                        turn_id: started.turn_id.clone(),
                        outcome: EffectOutcome::OutcomeUnknown,
                        result: None,
                    },
                },
                &ReducerEvent::RecoveryRequired,
            ]
        );
        assert_eq!(
            reopened.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::RecoveryRequired)
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran\n");
    }
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    assert_eq!(preparations.load(Ordering::SeqCst), 0);
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("database is locked")
            && (!fail_output || diagnostic.contains(OUTPUT_ERROR)),
        "missing shell settlement diagnostics: {diagnostic}"
    );
}
