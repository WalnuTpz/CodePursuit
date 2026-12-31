use codepursuit_core::{
    ApprovalPort, ApprovalResolution, RuntimePortError, ToolIntent, ToolPrincipal,
};
use codepursuit_protocol::{ApprovalDecision, ApprovalId};
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingGrantId(String);

impl StandingGrantId {
    pub fn new(value: impl Into<String>) -> Result<Self, StandingGrantError> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(StandingGrantError::EmptyId);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantScope {
    operations: BTreeSet<String>,
    resources: BTreeSet<String>,
    egress_destinations: BTreeSet<String>,
}

impl GrantScope {
    pub fn new(
        operations: impl IntoIterator<Item = String>,
        resources: impl IntoIterator<Item = String>,
        egress_destinations: impl IntoIterator<Item = String>,
    ) -> Result<Self, StandingGrantError> {
        let scope = Self {
            operations: operations.into_iter().collect(),
            resources: resources.into_iter().collect(),
            egress_destinations: egress_destinations.into_iter().collect(),
        };
        if scope
            .operations
            .iter()
            .chain(&scope.resources)
            .chain(&scope.egress_destinations)
            .any(|value| value.trim().is_empty())
        {
            return Err(StandingGrantError::EmptyScopeValue);
        }
        Ok(scope)
    }

    pub fn operations(&self) -> &BTreeSet<String> {
        &self.operations
    }

    pub fn resources(&self) -> &BTreeSet<String> {
        &self.resources
    }

    pub fn egress_destinations(&self) -> &BTreeSet<String> {
        &self.egress_destinations
    }

    fn covers(&self, intent: &ToolIntent) -> bool {
        self.operations.contains(intent.normalized_operation())
            && intent
                .resources()
                .iter()
                .all(|resource| self.resources.contains(resource))
            && intent
                .egress_destinations()
                .iter()
                .all(|destination| self.egress_destinations.contains(destination))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingGrant {
    id: StandingGrantId,
    principal: ToolPrincipal,
    scope: GrantScope,
    expires_at_unix_ms: u64,
    revoked: bool,
}

impl StandingGrant {
    pub fn new(
        id: StandingGrantId,
        principal: ToolPrincipal,
        scope: GrantScope,
        expires_at_unix_ms: u64,
    ) -> Self {
        Self {
            id,
            principal,
            scope,
            expires_at_unix_ms,
            revoked: false,
        }
    }

    pub fn id(&self) -> &StandingGrantId {
        &self.id
    }

    pub fn principal(&self) -> &ToolPrincipal {
        &self.principal
    }

    pub fn scope(&self) -> &GrantScope {
        &self.scope
    }

    pub fn expires_at_unix_ms(&self) -> u64 {
        self.expires_at_unix_ms
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked
    }

    pub fn revoke(&mut self) {
        self.revoked = true;
    }

    fn covers(&self, intent: &ToolIntent, now_unix_ms: u64) -> bool {
        !self.revoked
            && now_unix_ms < self.expires_at_unix_ms
            && self.principal == *intent.principal()
            && self.scope.covers(intent)
    }
}

#[derive(Debug, Default)]
pub struct StandingGrantStore {
    grants: Vec<StandingGrant>,
}

impl StandingGrantStore {
    pub fn add(&mut self, grant: StandingGrant) -> Result<(), StandingGrantError> {
        if self.grants.iter().any(|existing| existing.id == grant.id) {
            return Err(StandingGrantError::DuplicateId);
        }
        self.grants.push(grant);
        Ok(())
    }

    pub fn grants(&self) -> &[StandingGrant] {
        &self.grants
    }

    pub fn revoke(&mut self, id: &StandingGrantId) -> bool {
        let Some(grant) = self.grants.iter_mut().find(|grant| grant.id == *id) else {
            return false;
        };
        grant.revoke();
        true
    }

    pub fn matching_grant(&self, intent: &ToolIntent, now_unix_ms: u64) -> Option<&StandingGrant> {
        self.grants
            .iter()
            .find(|grant| grant.covers(intent, now_unix_ms))
    }

    pub fn approval_at(&self, now_unix_ms: u64) -> StandingGrantApproval<'_> {
        StandingGrantApproval {
            store: self,
            now_unix_ms,
        }
    }
}

pub struct StandingGrantApproval<'a> {
    store: &'a StandingGrantStore,
    now_unix_ms: u64,
}

impl ApprovalPort for StandingGrantApproval<'_> {
    fn decide(
        &mut self,
        _approval_id: &ApprovalId,
        intent: &ToolIntent,
    ) -> Result<Option<ApprovalResolution>, RuntimePortError> {
        let decision = if self
            .store
            .matching_grant(intent, self.now_unix_ms)
            .is_some()
        {
            ApprovalDecision::StandingGrant
        } else {
            ApprovalDecision::Deny
        };
        Ok(Some(ApprovalResolution {
            decision,
            rejection_note: None,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandingGrantError {
    EmptyId,
    EmptyScopeValue,
    DuplicateId,
}

impl fmt::Display for StandingGrantError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyId => write!(formatter, "standing grant ID must not be empty"),
            Self::EmptyScopeValue => {
                write!(formatter, "standing grant scope contains an empty value")
            }
            Self::DuplicateId => write!(formatter, "standing grant ID already exists"),
        }
    }
}

impl Error for StandingGrantError {}
