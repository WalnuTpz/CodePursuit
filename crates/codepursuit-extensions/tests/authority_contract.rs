use codepursuit_core::{
    ApprovalPort, ApprovalResolution, EffectRecovery, PlannedEffect, ToolIntent, ToolPrincipal,
    ToolPrincipalKind,
};
use codepursuit_extensions::{GrantScope, StandingGrant, StandingGrantId, StandingGrantStore};
use codepursuit_protocol::{ApprovalDecision, ApprovalId, EffectId, ToolCallId, WorkspaceId};

fn principal(kind: ToolPrincipalKind, id: &str, workspace: &str) -> ToolPrincipal {
    ToolPrincipal::new(kind, id, WorkspaceId::new(workspace.to_owned()).unwrap()).unwrap()
}

fn intent(
    call: &str,
    principal: ToolPrincipal,
    operation: &str,
    resources: &[&str],
    egress: &[&str],
) -> ToolIntent {
    ToolIntent::new(
        ToolCallId::new(call.to_owned()).unwrap(),
        principal,
        operation,
        "{}",
        resources.iter().map(|value| (*value).to_owned()).collect(),
        egress.iter().map(|value| (*value).to_owned()).collect(),
        vec![PlannedEffect::new(
            EffectId::new(format!("effect-{call}")).unwrap(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap()
}

fn resolution(decision: ApprovalDecision) -> ApprovalResolution {
    ApprovalResolution {
        decision,
        rejection_note: None,
    }
}

#[test]
fn standing_grants_bind_principal_scope_expiry_and_revocation() {
    let runtime = principal(ToolPrincipalKind::Builtin, "runtime", "workspace-a");
    let grant_id = StandingGrantId::new("grant-read").unwrap();
    let mut store = StandingGrantStore::default();
    store
        .add(StandingGrant::new(
            grant_id.clone(),
            runtime.clone(),
            GrantScope::new(
                ["workspace.read".to_owned()],
                ["src/lib.rs".to_owned()],
                ["provider.example".to_owned()],
            )
            .unwrap(),
            1_000,
        ))
        .unwrap();
    let allowed = intent(
        "allowed",
        runtime.clone(),
        "workspace.read",
        &["src/lib.rs"],
        &["provider.example"],
    );
    let approval_id = ApprovalId::new("approval-1".to_owned()).unwrap();
    assert_eq!(
        store
            .approval_at(999)
            .decide(&approval_id, &allowed)
            .unwrap(),
        Some(resolution(ApprovalDecision::StandingGrant))
    );

    for denied in [
        intent(
            "wrong-operation",
            runtime.clone(),
            "workspace.write",
            &["src/lib.rs"],
            &["provider.example"],
        ),
        intent(
            "wrong-path",
            runtime.clone(),
            "workspace.read",
            &["src/main.rs"],
            &["provider.example"],
        ),
        intent(
            "wrong-egress",
            runtime.clone(),
            "workspace.read",
            &["src/lib.rs"],
            &["other.example"],
        ),
        intent(
            "wrong-principal",
            principal(ToolPrincipalKind::Builtin, "runtime", "workspace-b"),
            "workspace.read",
            &["src/lib.rs"],
            &["provider.example"],
        ),
    ] {
        assert_eq!(
            store
                .approval_at(999)
                .decide(&approval_id, &denied)
                .unwrap(),
            Some(resolution(ApprovalDecision::Deny))
        );
    }
    assert_eq!(
        store
            .approval_at(1_000)
            .decide(&approval_id, &allowed)
            .unwrap(),
        Some(resolution(ApprovalDecision::Deny))
    );
    assert!(store.revoke(&grant_id));
    assert!(store.grants()[0].is_revoked());
    assert_eq!(
        store
            .approval_at(500)
            .decide(&approval_id, &allowed)
            .unwrap(),
        Some(resolution(ApprovalDecision::Deny))
    );
}
