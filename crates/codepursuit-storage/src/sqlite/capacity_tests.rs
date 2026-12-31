use super::*;

#[test]
fn sqlite_full_keeps_the_queue_until_one_successful_acceptance() {
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("runtime.db");
    let session = SessionId::new("capacity").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    let queued = journal
        .enqueue_follow_up(
            "keep this input\n".repeat(4096),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let command = CommandId::new("accept").unwrap();
    let turn = TurnId::new("one").unwrap();
    let accept = |journal: &mut SqliteRuntimeJournal| {
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: Revision(0),
                action: ReducerAction::StartTurn {
                    turn_id: turn.clone(),
                },
            },
        )
        .unwrap();
        journal.commit_start_turn(
            command.clone(),
            Revision(0),
            reduction,
            vec![SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn.clone(),
                source: TurnInputSource::User,
                input: queued.input.clone(),
                attachments: Vec::new(),
            }],
            Some(&InputConsumption::Queue {
                queue_id: queued.queue_id.clone(),
            }),
        )
    };

    // Restrict only this connection. The actual ledger write needs more
    // pages than the database currently owns.
    let pages: u32 = journal
        .connection
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    journal
        .connection
        .pragma_update(None, "max_page_count", pages)
        .unwrap();
    let failure = accept(&mut journal).unwrap_err();
    assert!(
        failure.to_string().contains("database or disk is full"),
        "{failure}"
    );
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&database, session.clone()).unwrap();
    assert_eq!(reopened.projection().revision(), Revision(0));
    assert!(reopened.records().is_empty());
    assert_eq!(
        reopened.follow_up_queue().unwrap(),
        std::slice::from_ref(&queued)
    );
    assert!(!reopened.queued_input_accepted(&queued.queue_id).unwrap());
    assert_eq!(accept(&mut reopened).unwrap(), JournalCommit::Committed);
    drop(reopened);

    let confirmed = SqliteRuntimeJournal::open(&database, session).unwrap();
    assert_eq!(confirmed.records().len(), 1);
    assert!(confirmed.follow_up_queue().unwrap().is_empty());
    assert!(
        confirmed
            .user_input_accepted(&command, &turn, Some(&queued.queue_id))
            .unwrap()
    );
}
