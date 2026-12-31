use crate::{ExtensionLoadError, read_optional_workspace_text};
use codepursuit_core::{
    ContextError, ContextInstruction, ContextSensitivity, MAX_CONTEXT_FRAGMENT_BYTES,
    WorkspaceInstructionScope, WorkspaceRelativePathV1,
};
use codepursuit_platform::ManagedWorkspace;
use std::collections::BTreeSet;

pub const PROJECT_INSTRUCTION_MAX_BYTES: usize = MAX_CONTEXT_FRAGMENT_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceTrust {
    Trusted,
    Untrusted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeCompatibility {
    Disabled,
    Enabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionFileKind {
    Agents,
    ClaudeCompatibility,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum InstructionScope {
    WorkspaceRoot,
    Directory(WorkspaceRelativePathV1),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedInstruction {
    source: WorkspaceRelativePathV1,
    scope: InstructionScope,
    kind: InstructionFileKind,
    text: String,
}

impl LoadedInstruction {
    pub fn source(&self) -> &WorkspaceRelativePathV1 {
        &self.source
    }

    pub fn scope(&self) -> &InstructionScope {
        &self.scope
    }

    pub fn kind(&self) -> InstructionFileKind {
        self.kind
    }

    pub fn sensitivity(&self) -> ContextSensitivity {
        ContextSensitivity::Workspace
    }

    pub fn maximum_bytes(&self) -> usize {
        PROJECT_INSTRUCTION_MAX_BYTES
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn to_context_instruction(
        &self,
        priority: u16,
    ) -> Result<ContextInstruction, ContextError> {
        let scope = match &self.scope {
            InstructionScope::WorkspaceRoot => WorkspaceInstructionScope::Root,
            InstructionScope::Directory(path) => WorkspaceInstructionScope::Directory(path.clone()),
        };
        ContextInstruction::new(
            self.source.clone(),
            scope,
            priority,
            self.sensitivity(),
            self.text.clone(),
        )
    }

    pub fn to_personal_context_instruction(
        &self,
        priority: u16,
    ) -> Result<ContextInstruction, ContextError> {
        ContextInstruction::new_personal(
            self.source.as_str(),
            priority,
            self.sensitivity(),
            self.text.clone(),
        )
    }
}

/// Loads the root-to-leaf instruction chain for a Workspace directory.
///
/// `None` selects the Workspace root. Returned order is the override order:
/// root before descendants, and `AGENTS.md` before an opted-in `CLAUDE.md` at
/// the same scope.
pub fn load_project_instructions(
    workspace: &ManagedWorkspace,
    trust: WorkspaceTrust,
    target_directory: Option<&WorkspaceRelativePathV1>,
    claude_compatibility: ClaudeCompatibility,
    exclusions: &BTreeSet<WorkspaceRelativePathV1>,
) -> Result<Vec<LoadedInstruction>, ExtensionLoadError> {
    if trust == WorkspaceTrust::Untrusted {
        return Ok(Vec::new());
    }

    let directories = directory_chain(target_directory);
    let mut loaded = Vec::new();
    for directory in directories {
        load_directory_instructions(
            workspace,
            directory.as_ref(),
            claude_compatibility,
            exclusions,
            &mut loaded,
        )?;
    }
    Ok(loaded)
}

/// Loads only the opt-in CLAUDE.md compatibility files for one directory chain.
/// Keeping this separate lets status views report a broken CLAUDE.md without
/// discarding otherwise valid AGENTS.md instructions.
pub fn load_project_claude_instructions(
    workspace: &ManagedWorkspace,
    trust: WorkspaceTrust,
    target_directory: Option<&WorkspaceRelativePathV1>,
    exclusions: &BTreeSet<WorkspaceRelativePathV1>,
) -> Result<Vec<LoadedInstruction>, ExtensionLoadError> {
    if trust == WorkspaceTrust::Untrusted {
        return Ok(Vec::new());
    }
    let mut loaded = Vec::new();
    for directory in directory_chain(target_directory) {
        let source = join(directory.as_ref(), "CLAUDE.md");
        if exclusions.contains(&source) {
            continue;
        }
        let Some(text) =
            read_optional_workspace_text(workspace, &source, PROJECT_INSTRUCTION_MAX_BYTES)?
        else {
            continue;
        };
        let scope = match directory {
            Some(directory) => InstructionScope::Directory(directory),
            None => InstructionScope::WorkspaceRoot,
        };
        loaded.push(LoadedInstruction {
            source,
            scope,
            kind: InstructionFileKind::ClaudeCompatibility,
            text,
        });
    }
    Ok(loaded)
}

fn directory_chain(
    target: Option<&WorkspaceRelativePathV1>,
) -> Vec<Option<WorkspaceRelativePathV1>> {
    let mut directories = vec![None];
    let Some(target) = target else {
        return directories;
    };
    let mut current = String::new();
    for component in target.as_str().split('/') {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(component);
        directories
            .push(Some(WorkspaceRelativePathV1::new(current.clone()).expect(
                "a prefix of a canonical Workspace path is canonical",
            )));
    }
    directories
}

fn load_directory_instructions(
    workspace: &ManagedWorkspace,
    directory: Option<&WorkspaceRelativePathV1>,
    claude_compatibility: ClaudeCompatibility,
    exclusions: &BTreeSet<WorkspaceRelativePathV1>,
    loaded: &mut Vec<LoadedInstruction>,
) -> Result<(), ExtensionLoadError> {
    for (file_name, kind, enabled) in [
        ("AGENTS.md", InstructionFileKind::Agents, true),
        (
            "CLAUDE.md",
            InstructionFileKind::ClaudeCompatibility,
            claude_compatibility == ClaudeCompatibility::Enabled,
        ),
    ] {
        if !enabled {
            continue;
        }
        let source = join(directory, file_name);
        if exclusions.contains(&source) {
            continue;
        }
        let Some(text) =
            read_optional_workspace_text(workspace, &source, PROJECT_INSTRUCTION_MAX_BYTES)?
        else {
            continue;
        };

        let scope = match directory {
            Some(directory) => InstructionScope::Directory(directory.clone()),
            None => InstructionScope::WorkspaceRoot,
        };
        loaded.push(LoadedInstruction {
            source,
            scope,
            kind,
            text,
        });
    }
    Ok(())
}

fn join(directory: Option<&WorkspaceRelativePathV1>, file_name: &str) -> WorkspaceRelativePathV1 {
    let value = match directory {
        Some(directory) => format!("{}/{file_name}", directory.as_str()),
        None => file_name.to_owned(),
    };
    WorkspaceRelativePathV1::new(value)
        .expect("a known instruction name under a canonical Workspace path is canonical")
}
