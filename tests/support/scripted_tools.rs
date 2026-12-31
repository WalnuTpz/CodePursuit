use codepursuit::{CancellableProviderPort, CliOptions, RunExit, SessionRuntime, serve_cli};
use codepursuit_core::{
    ContextFragmentContent, ProviderCancellationOutcome, ProviderEvent, ProviderPort,
    ProviderRequest, ProviderTerminal, RuntimePortError,
};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{
    AssistantItemId, CanonicalToolOutcome, EffectOutcome, ModelAttemptId, ToolCallId,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::Cursor;

pub fn tool_batch_events(
    attempt_id: &ModelAttemptId,
    calls: Vec<(ToolCallId, String, serde_json::Value)>,
) -> Vec<ProviderEvent> {
    let mut tool_call_ids = Vec::with_capacity(calls.len());
    let mut events = Vec::with_capacity(calls.len() * 3 + 3);
    for (tool_call_id, name, arguments) in calls {
        events.extend([
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name,
            },
            ProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_string(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_string(),
            },
        ]);
        tool_call_ids.push(tool_call_id);
    }
    events.extend([
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids,
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ]);
    events
}

pub fn text_response_events(
    attempt_id: &ModelAttemptId,
    assistant_item_id: AssistantItemId,
    text: String,
) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
            fragment: text,
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![assistant_item_id],
            tool_call_ids: Vec::new(),
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ]
}

#[derive(Default)]
pub struct ScriptedProvider {
    pub calls: VecDeque<(&'static str, Value)>,
    pub requests: Vec<ProviderRequest>,
    pub final_text: Option<&'static str>,
    pub tool_directory: Vec<codepursuit_providers::ProviderToolDefinition>,
}

impl ProviderPort for ScriptedProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        self.requests.push(request);
        if let Some((name, arguments)) = self.calls.pop_front() {
            let tool_call_id = ToolCallId::new(format!("call-{}", self.requests.len())).unwrap();
            Ok(tool_batch_events(
                &attempt_id,
                vec![(tool_call_id, name.to_owned(), arguments)],
            ))
        } else {
            let assistant_item_id =
                AssistantItemId::new(format!("answer-{}", self.requests.len())).unwrap();
            Ok(text_response_events(
                &attempt_id,
                assistant_item_id,
                self.final_text.unwrap_or("local task complete").to_owned(),
            ))
        }
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for ScriptedProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.tool_directory = tools;
        Ok(())
    }
}

pub fn run(runtime: &mut SessionRuntime, provider: &mut ScriptedProvider) -> (String, String) {
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let result = serve_cli(
        runtime,
        provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: Some("inspect both project files".to_owned()),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,

            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        result,
        RunExit::Success,
        "{}\n{}",
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(&diagnostics)
    );
    (
        String::from_utf8(output).unwrap(),
        String::from_utf8(diagnostics).unwrap(),
    )
}

pub fn outcome_texts(provider: &ScriptedProvider) -> Vec<(EffectOutcome, String)> {
    let request = provider.requests.last().unwrap();
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                outcome: CanonicalToolOutcome::Effect(effect),
                ..
            } => effect
                .result
                .as_ref()
                .map(|result| (effect.outcome, result.content().as_str().to_owned())),
            _ => None,
        })
        .collect()
}
