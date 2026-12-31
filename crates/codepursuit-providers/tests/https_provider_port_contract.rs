use codepursuit_core::{
    AccountProfileIdentity, ContextCompiler, ProviderApiSurfaceV1, ProviderCancellationOutcome,
    ProviderEndpointV1, ProviderKind, ProviderModelIdentity, ProviderPort, ProviderRequest,
    ProviderTargetV1, ProviderTransportOptionsFingerprint, RuntimePortErrorKind,
};
use codepursuit_protocol::{ContextEpoch, ModelAttemptId, WorkspaceId};
use codepursuit_providers::{
    CredentialBroker, CredentialLease, HttpProviderPort, HttpTransport, OpenAiResponsesAdapter,
    WorkspaceEgressGrant,
};

fn target() -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new("openai").unwrap(),
        ProviderEndpointV1::new("https://provider.invalid", "/v1", "provider-destination-v1")
            .unwrap(),
        AccountProfileIdentity::profile("provider-profile").unwrap(),
        ProviderApiSurfaceV1::new("responses", "2026-08-24").unwrap(),
        ProviderModelIdentity::new("provider-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("transport-v1").unwrap(),
    )
}

fn request(attempt: &str) -> ProviderRequest {
    ProviderRequest::Start {
        attempt_id: ModelAttemptId::new(attempt).unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    }
}

struct MissingCredential;

impl CredentialBroker for MissingCredential {
    fn lease(&mut self, _target: &ProviderTargetV1) -> Option<CredentialLease> {
        None
    }
}

#[test]
fn predispatch_failures_are_ordinary_and_cancel_does_not_poison_the_next_send() {
    let workspace_id = WorkspaceId::new("provider-workspace").unwrap();
    let target = target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX);
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
        HttpTransport::new(&target).unwrap(),
        grant,
        Box::new(MissingCredential),
    );
    assert_eq!(
        port.cancel(&ModelAttemptId::new("cancelled-attempt").unwrap())
            .unwrap(),
        ProviderCancellationOutcome::LocalTransportAborted
    );
    let prepared = port.prepare_dispatch();
    prepared.cancel();
    let cancelled = port.send(request("cancelled-before-send")).unwrap_err();
    assert_eq!(
        cancelled.kind(),
        &RuntimePortErrorKind::ProviderDispatchNotStarted
    );
    assert_eq!(
        cancelled.detail(),
        "Provider request was cancelled before dispatch"
    );
    let error = port.send(request("fresh-attempt")).unwrap_err();
    assert_eq!(
        error.kind(),
        &RuntimePortErrorKind::ProviderDispatchNotStarted
    );
    assert_eq!(error.detail(), "Provider credential is unavailable");
}
