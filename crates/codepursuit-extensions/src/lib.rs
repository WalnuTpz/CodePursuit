//! Project instructions, Skill documents, and scoped execution extensions.

mod authority;
mod hooks;
mod instructions;
mod lsp;
mod mcp;
mod skills;

pub use authority::{
    GrantScope, StandingGrant, StandingGrantApproval, StandingGrantError, StandingGrantId,
    StandingGrantStore,
};
pub use hooks::{
    AfterEditHook, HOOK_INPUT_MAX_BYTES, HOOK_OPERATION, HOOK_OUTPUT_MAX_BYTES, HOOK_READ_RESOURCE,
    HookEffectExecutor, HookError,
};
pub use instructions::{
    ClaudeCompatibility, InstructionFileKind, InstructionScope, LoadedInstruction,
    PROJECT_INSTRUCTION_MAX_BYTES, WorkspaceTrust, load_project_claude_instructions,
    load_project_instructions,
};
pub use lsp::{
    LSP_DOCUMENT_MAX_BYTES, LSP_MISSING_SERVER_REMEDIATION, LSP_OUTPUT_MAX_BYTES,
    LSP_PROTOCOL_VERSION, LspCapabilities, LspDocument, LspEffectExecutor, LspError, LspPosition,
    LspQuery, LspQueryKind, LspReadiness, LspServer,
};
pub use mcp::{
    CompleteMcpResult, MCP_CLIENT_NAME, MCP_CLIENT_VERSION, MCP_PROTOCOL_VERSION,
    MCP_TOOL_OPERATION, McpBearerCredential, McpClient, McpCompletion, McpEffectExecutor, McpError,
    McpHeaderBinding, McpImplementation, McpProtocolVersion, McpServerDiscovery, McpServerIdentity,
    McpServerIdentityView, McpServerTrust, McpTool, McpToolBinding, McpToolPage,
};
#[cfg(feature = "test-support")]
pub use mcp::{McpTestTlsRootGuard, register_mcp_test_tls_root};
pub use skills::{
    CodingRoleEffort, CodingRolePreferences, CommandSkillConversion, LoadedSkill,
    LoadedSkillResource, PERSONAL_SKILLS_DIRECTORY, SKILL_INSTRUCTION_MAX_BYTES,
    SKILL_RESOURCE_MAX_BYTES, SKILLS_DIRECTORY, SkillCatalog, SkillDescriptor,
    SkillDirectoryValidation, SkillSource, coding_role_preferences, convert_opencode_command,
    discover_merged_skills, discover_personal_skills, discover_workspace_skills, load_merged_skill,
    load_personal_skill, load_workspace_skill, merge_skill_catalogs, read_skill_resource,
    valid_skill_name, validate_skill_directory_import,
};

use codepursuit_core::WorkspaceRelativePathV1;
use codepursuit_platform::{ManagedWorkspace, WorkspaceFsError};
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionLoadError {
    Workspace(WorkspaceFsError),
    ContentTooLarge {
        source: WorkspaceRelativePathV1,
        maximum: usize,
    },
    InvalidUtf8 {
        source: WorkspaceRelativePathV1,
    },
    InvalidSkill {
        source: WorkspaceRelativePathV1,
        reason: String,
    },
    SkillResource {
        source: WorkspaceRelativePathV1,
        reason: String,
    },
    InvalidSkillName {
        name: String,
    },
    SkillNotFound {
        name: String,
    },
    PersonalRoot {
        reason: String,
    },
}

impl fmt::Display for ExtensionLoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace(error) => write!(formatter, "Workspace access failed: {error}"),
            Self::ContentTooLarge { source, maximum } => write!(
                formatter,
                "Workspace text {} exceeds the {maximum}-byte bound",
                source.as_str()
            ),
            Self::InvalidUtf8 { source } => write!(
                formatter,
                "Workspace text {} is not valid UTF-8",
                source.as_str()
            ),
            Self::InvalidSkill { source, reason } => write!(
                formatter,
                "Skill document {} is invalid: {reason}",
                source.as_str()
            ),
            Self::SkillResource { source, reason } => write!(
                formatter,
                "Skill resource {} could not be read: {reason}",
                source.as_str()
            ),
            Self::InvalidSkillName { name } => {
                write!(
                    formatter,
                    "Skill name {name:?} is not valid lowercase kebab-case"
                )
            }
            Self::SkillNotFound { name } => write!(formatter, "Skill {name:?} was not found"),
            Self::PersonalRoot { reason } => {
                write!(formatter, "Personal Skill root could not be read: {reason}")
            }
        }
    }
}

impl Error for ExtensionLoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Workspace(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WorkspaceFsError> for ExtensionLoadError {
    fn from(error: WorkspaceFsError) -> Self {
        Self::Workspace(error)
    }
}

pub(crate) fn read_optional_workspace_text(
    workspace: &ManagedWorkspace,
    source: &WorkspaceRelativePathV1,
    maximum: usize,
) -> Result<Option<String>, ExtensionLoadError> {
    let Some(loaded) = workspace.read_optional_bounded(source, maximum)? else {
        return Ok(None);
    };
    if loaded.was_truncated() {
        return Err(ExtensionLoadError::ContentTooLarge {
            source: source.clone(),
            maximum,
        });
    }
    String::from_utf8(loaded.bytes().to_vec())
        .map(Some)
        .map_err(|_| ExtensionLoadError::InvalidUtf8 {
            source: source.clone(),
        })
}
