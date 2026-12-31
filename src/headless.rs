use crate::interface::{
    COMMAND_PREVIEW_APPROVAL, COMMAND_READ_ITEM, ExternalApprovalBinding, InterfaceError,
    InterfaceProblem, MAX_DURABLE_BATCH_EVENTS, MAX_INTERFACE_JSONL_BYTES,
    durable_batch_and_last_event, parse_envelope, problem_jsonl, serve_command_envelope,
    serve_query_envelope, snapshot_jsonl_for_view,
};
use crate::owner::{
    BoundedLine, CancellableProviderPort, OwnerAction, OwnerAdapter, OwnerControl, OwnerEvent,
    guidance_unapplied_problem, read_bounded_line, serve_owner,
};
use crate::session::SessionRuntime;
use crate::session::{BuiltinToolPolicy, SessionApproval};
use codepursuit_core::PendingTurnGuidance;
use codepursuit_protocol::EventSequence;
use std::io::{self, BufRead, Write};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn serve_headless<P, R>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: R,
    output: &mut dyn Write,
) -> io::Result<()>
where
    P: CancellableProviderPort,
    R: BufRead + Send + 'static,
{
    serve_headless_inner(runtime, provider, input, output, None, false)
}

pub fn serve_headless_with_approval_binding<P, R>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: R,
    output: &mut dyn Write,
    approval_binding: &ExternalApprovalBinding,
) -> io::Result<()>
where
    P: CancellableProviderPort,
    R: BufRead + Send + 'static,
{
    serve_headless_inner(
        runtime,
        provider,
        input,
        output,
        Some(approval_binding),
        false,
    )
}

pub fn serve_headless_with_local_approvals<P, R>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: R,
    output: &mut dyn Write,
) -> io::Result<()>
where
    P: CancellableProviderPort,
    R: BufRead + Send + 'static,
{
    if !matches!(
        runtime.permission_mode(),
        SessionApproval::Ask | SessionApproval::Auto | SessionApproval::Interactive
    ) || matches!(
        runtime.builtin_tool_policy(),
        BuiltinToolPolicy::Research | BuiltinToolPolicy::CodingChild
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local approvals require an Ask, Auto, or Interactive main Session",
        ));
    }
    serve_headless_inner(runtime, provider, input, output, None, true)
}

fn serve_headless_inner<P, R>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: R,
    output: &mut dyn Write,
    approval_binding: Option<&ExternalApprovalBinding>,
    local_approval_authority: bool,
) -> io::Result<()>
where
    P: CancellableProviderPort,
    R: BufRead + Send + 'static,
{
    let (sender, receiver) = mpsc::sync_channel(1);
    let reader_sender = sender.clone();
    let reader = thread::spawn(move || read_input(input, reader_sender));
    let product_view = runtime.product_view();
    let mut adapter = HeadlessAdapter {
        output,
        approval_binding,
        local_approval_authority,
        product_view,
    };
    let result = serve_owner(runtime, provider, &mut adapter, &sender, &receiver);
    drop(reader);
    result
}

enum HeadlessInput {
    Line(Vec<u8>),
    TooLarge,
}

struct HeadlessAdapter<'a> {
    output: &'a mut dyn Write,
    approval_binding: Option<&'a ExternalApprovalBinding>,
    local_approval_authority: bool,
    product_view: crate::ProductView,
}

impl OwnerAdapter for HeadlessAdapter<'_> {
    type Input = HeadlessInput;
    type Metadata = String;

    fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        Ok(OwnerControl::Continue)
    }

    fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        Ok(())
    }

    fn action(
        &mut self,
        input: Self::Input,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<Self::Metadata>> {
        let line = match input {
            HeadlessInput::TooLarge => {
                write_interface_problem(runtime, self.output, &InterfaceError::MessageTooLarge)?;
                self.output.flush()?;
                return Ok(OwnerAction::Ignore);
            }
            HeadlessInput::Line(line) => line,
        };
        if !line.ends_with(b"\n") {
            write_interface_problem(
                runtime,
                self.output,
                &InterfaceError::Json("input ended before the JSONL newline".to_owned()),
            )?;
            self.output.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        let line = match std::str::from_utf8(&line) {
            Ok(line) => line,
            Err(_) => {
                write_interface_problem(
                    runtime,
                    self.output,
                    &InterfaceError::Json("interface line is not valid UTF-8".to_owned()),
                )?;
                self.output.flush()?;
                return Ok(OwnerAction::Ignore);
            }
        };
        let envelope = match parse_envelope(line) {
            Ok(envelope) => envelope,
            Err(error) => {
                write_interface_problem(runtime, self.output, &error)?;
                self.output.flush()?;
                return Ok(OwnerAction::Ignore);
            }
        };
        if matches!(
            envelope.kind.as_str(),
            COMMAND_PREVIEW_APPROVAL | COMMAND_READ_ITEM
        ) {
            match serve_query_envelope(
                envelope,
                runtime.projection(),
                runtime.cursor(),
                &self.product_view,
                runtime,
            ) {
                Ok(reply) => self.output.write_all(reply.as_bytes())?,
                Err(error) => write_interface_problem(runtime, self.output, &error)?,
            }
            self.output.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        let command_result = serve_command_envelope(
            envelope,
            runtime.projection(),
            runtime.cursor(),
            self.approval_binding,
            self.local_approval_authority,
            unix_milliseconds()?,
        );
        match command_result {
            Ok(Some(served)) => Ok(OwnerAction::Command {
                command: served.command,
                cursor: served.cursor,
                metadata: served.acknowledgement_jsonl,
            }),
            Ok(None) => Ok(OwnerAction::Ignore),
            Err(error) => {
                write_interface_problem(runtime, self.output, &error)?;
                self.output.flush()?;
                Ok(OwnerAction::Ignore)
            }
        }
    }

    fn accepted(&mut self, acknowledgement: &Self::Metadata) -> io::Result<()> {
        self.output.write_all(acknowledgement.as_bytes())?;
        self.output.flush()
    }

    fn turn_guidance_unapplied(
        &mut self,
        runtime: &mut SessionRuntime,
        guidance: &PendingTurnGuidance,
    ) -> io::Result<()> {
        write_problem(runtime, self.output, &guidance_unapplied_problem(guidance))?;
        self.output.flush()
    }

    fn background_tasks_changed(&mut self) {
        // Reconciliation can settle a task just before a query at the same cursor.
        self.product_view.runtime.background_task_history = None;
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        cursor: EventSequence,
    ) -> io::Result<OwnerControl> {
        runtime.update_product_view(&mut self.product_view);
        write_current_state(runtime, &mut self.product_view, self.output, cursor)?;
        Ok(OwnerControl::Continue)
    }

    fn problem(
        &mut self,
        runtime: &mut SessionRuntime,
        problem: &InterfaceProblem,
    ) -> io::Result<()> {
        write_problem(runtime, self.output, problem)?;
        self.output.flush()
    }
}

fn read_input<R: BufRead>(mut input: R, sender: SyncSender<OwnerEvent<HeadlessInput>>) {
    let mut line = Vec::with_capacity(MAX_INTERFACE_JSONL_BYTES);
    loop {
        let event = match read_bounded_line(&mut input, &mut line, MAX_INTERFACE_JSONL_BYTES) {
            Ok(BoundedLine::Eof) => OwnerEvent::Eof,
            Ok(BoundedLine::TooLarge) => OwnerEvent::Input(HeadlessInput::TooLarge),
            Ok(BoundedLine::Line) => {
                OwnerEvent::Input(HeadlessInput::Line(std::mem::take(&mut line)))
            }
            Err(error) => OwnerEvent::InputError(error),
        };
        let finished = matches!(event, OwnerEvent::Eof | OwnerEvent::InputError(_));
        if sender.send(event).is_err() || finished {
            return;
        }
        if line.capacity() < MAX_INTERFACE_JSONL_BYTES {
            line.reserve(MAX_INTERFACE_JSONL_BYTES - line.capacity());
        }
    }
}

fn unix_milliseconds() -> io::Result<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis()
        .try_into()
        .map_err(io::Error::other)
}

fn write_current_state(
    runtime: &SessionRuntime,
    view: &mut crate::ProductView,
    output: &mut dyn Write,
    mut cursor: EventSequence,
) -> io::Result<()> {
    let last_event = loop {
        let (batch, last_event) =
            durable_batch_and_last_event(runtime.records(), cursor, MAX_DURABLE_BATCH_EVENTS)
                .map_err(io::Error::other)?;
        output.write_all(batch.jsonl.as_bytes())?;
        cursor = batch.cursor;
        if !batch.has_more {
            break last_event;
        }
    };
    let snapshot = snapshot_jsonl_for_view(view, last_event).map_err(io::Error::other)?;
    output.write_all(snapshot.as_bytes())?;
    output.flush()
}

fn write_interface_problem(
    runtime: &SessionRuntime,
    output: &mut dyn Write,
    error: &InterfaceError,
) -> io::Result<()> {
    write_problem(runtime, output, &error.problem())
}

fn write_problem(
    runtime: &SessionRuntime,
    output: &mut dyn Write,
    problem: &InterfaceProblem,
) -> io::Result<()> {
    let encoded = problem_jsonl(
        runtime.projection().session_id().clone(),
        runtime
            .projection()
            .current_turn()
            .map(|turn| turn.id().clone()),
        runtime.cursor(),
        problem,
    )
    .or_else(|_| {
        problem_jsonl(
            runtime.projection().session_id().clone(),
            None,
            runtime.cursor(),
            &InterfaceProblem {
                code: "interface.problem_encoding_failed".to_owned(),
                message: "interface problem could not be encoded within the protocol bound"
                    .to_owned(),
                cause_class: crate::InterfaceCauseClass::MalformedInput,
                remediation: "send a smaller current-v1 command".to_owned(),
            },
        )
    })
    .expect("the fixed problem envelope fits the interface bound");
    output.write_all(encoded.as_bytes())
}
