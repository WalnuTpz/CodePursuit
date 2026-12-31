use crate::default_config::{self, ProjectDiscoveryIssue};
use crate::{SessionListEntryOutput, terminal_text};
#[cfg(test)]
use codepursuit::ProductConfig;
use codepursuit::{
    ProjectCatalogSource, ProjectPickerResult, ProjectSessionKey, SelectedProjectSession,
};
#[cfg(test)]
use codepursuit_protocol::SessionId;
use codepursuit_storage::{SessionCatalogEntry, SqliteRuntimeJournal};
use serde::Serialize;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const PROJECT_CATALOG_SCHEMA_VERSION: u16 = 1;

pub(super) struct ProjectCatalog {
    projects: Vec<Project>,
    issues: Vec<ProjectDiscoveryIssue>,
}

struct Project {
    config_path: PathBuf,
    workspace_root: PathBuf,
    sessions: Vec<SessionCatalogEntry>,
}

/// Discovery and parsed configurations are retained while the picker owns the
/// database snapshots. The index always addresses this original array.
pub(super) struct ProjectPickerCatalog {
    projects: Vec<default_config::DiscoveredProject>,
    issues: Vec<ProjectDiscoveryIssue>,
}

pub(super) enum ProjectSelection {
    Selected(Box<SelectedProjectSession>),
    Cancelled,
    Empty { issues: Vec<String> },
}

impl ProjectPickerCatalog {
    pub(super) fn discover() -> io::Result<Self> {
        let discovery = default_config::discover_projects()?;
        Ok(Self {
            projects: discovery.projects,
            issues: discovery.issues,
        })
    }

    pub(super) fn issue_strings(&self) -> Vec<String> {
        self.issues
            .iter()
            .map(|issue| {
                format!(
                    "{}: {}",
                    terminal_text(&issue.config_path.display().to_string()),
                    issue.message
                )
            })
            .collect()
    }

    pub(super) fn write_issues(&self) -> io::Result<()> {
        let mut output = io::stderr().lock();
        for issue in self.issue_strings() {
            writeln!(output, "codepursuit: project discovery: {issue}")?;
        }
        Ok(())
    }

    pub(super) fn select(self) -> io::Result<ProjectSelection> {
        let issues = self.issue_strings();
        let sources = self
            .projects
            .iter()
            .map(|project| ProjectCatalogSource {
                database_path: project.config.database_path().to_path_buf(),
                workspace_root: project.workspace_root.clone(),
                config_path: project.config_path.clone(),
            })
            .collect::<Vec<_>>();
        match codepursuit::select_project_session_paged(&sources, &issues)? {
            ProjectPickerResult::Selected(key) => Ok(ProjectSelection::Selected(Box::new(
                self.into_selection(key)?,
            ))),
            ProjectPickerResult::Cancelled => Ok(ProjectSelection::Cancelled),
            ProjectPickerResult::Empty { issues } => Ok(ProjectSelection::Empty { issues }),
        }
    }

    fn into_selection(self, key: ProjectSessionKey) -> io::Result<SelectedProjectSession> {
        let project = self
            .projects
            .into_iter()
            .nth(key.source_index)
            .ok_or_else(|| io::Error::other("selected project source is unavailable"))?;
        Ok(SelectedProjectSession {
            config_path: project.config_path,
            config: project.config,
            session_id: key.session_id,
        })
    }
}

impl ProjectCatalog {
    pub(super) fn load() -> io::Result<Self> {
        let discovery = default_config::discover_projects()?;
        let mut catalog = Self {
            projects: Vec::new(),
            issues: discovery.issues,
        };
        for project in discovery.projects {
            match read_sessions(project.config.database_path()) {
                Ok(mut sessions) => {
                    sessions.sort_by(|left, right| {
                        right
                            .last_activity_milliseconds()
                            .cmp(&left.last_activity_milliseconds())
                            .then_with(|| {
                                left.session_id().as_str().cmp(right.session_id().as_str())
                            })
                    });
                    catalog.projects.push(Project {
                        config_path: project.config_path,
                        workspace_root: project.workspace_root,
                        sessions,
                    });
                }
                Err(message) => catalog.issues.push(ProjectDiscoveryIssue {
                    config_path: project.config_path,
                    message,
                }),
            }
        }
        catalog
            .issues
            .sort_by(|left, right| left.config_path.cmp(&right.config_path));
        Ok(catalog)
    }

    pub(super) fn is_incomplete(&self) -> bool {
        !self.issues.is_empty()
    }

    pub(super) fn write_json(&self) -> io::Result<()> {
        crate::write_json(&ProjectListOutput {
            schema_version: PROJECT_CATALOG_SCHEMA_VERSION,
            projects: self
                .projects
                .iter()
                .map(|project| ProjectOutput {
                    config_path: &project.config_path,
                    workspace_root: &project.workspace_root,
                    sessions: project
                        .sessions
                        .iter()
                        .map(ProjectSessionOutput::from)
                        .collect(),
                })
                .collect(),
            issues: &self.issues,
        })
    }

    pub(super) fn write_text(&self) -> io::Result<()> {
        let mut output = io::stdout().lock();
        for project in &self.projects {
            writeln!(
                output,
                "Workspace: {}\nConfig: {}",
                terminal_text(&project.workspace_root.display().to_string()),
                terminal_text(&project.config_path.display().to_string()),
            )?;
            if project.sessions.is_empty() {
                writeln!(output, "No Sessions")?;
                continue;
            }
            writeln!(
                output,
                "SESSION\tREVISION\tCURSOR\tPARENT\tMODEL\tLAST_ACTIVITY_MS\tDESCRIPTION"
            )?;
            for session in &project.sessions {
                let parent = session
                    .lineage()
                    .map(|lineage| {
                        format!(
                            "{}@{}",
                            terminal_text(lineage.parent_session_id().as_str()),
                            terminal_text(lineage.parent_checkpoint_id().as_str()),
                        )
                    })
                    .unwrap_or_else(|| "-".to_owned());
                writeln!(
                    output,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    terminal_text(session.session_id().as_str()),
                    session.revision().0,
                    session.cursor().0,
                    parent,
                    terminal_text(session.model().unwrap_or("-")),
                    session
                        .last_activity_milliseconds()
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "-".to_owned()),
                    terminal_text(&codepursuit::session_description(session)),
                )?;
            }
        }
        if self.projects.is_empty() {
            writeln!(output, "No discovered Workspace Sessions")?;
        }
        Ok(())
    }

    pub(super) fn write_issues(&self) -> io::Result<()> {
        let mut output = io::stderr().lock();
        for issue in &self.issues {
            writeln!(
                output,
                "codepursuit: project discovery: {}: {}",
                terminal_text(&issue.config_path.display().to_string()),
                issue.message,
            )?;
        }
        Ok(())
    }
}

fn read_sessions(database_path: &Path) -> Result<Vec<SessionCatalogEntry>, &'static str> {
    match fs::symlink_metadata(database_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("Session database could not be inspected"),
        Ok(_) => {}
    }
    if !fs::metadata(database_path)
        .map_err(|_| "Session database could not be inspected")?
        .is_file()
    {
        return Err("Session database is not a regular file");
    }
    SqliteRuntimeJournal::list_sessions(database_path)
        .map_err(|_| "Session database catalog could not be read")
}

#[derive(Serialize)]
struct ProjectListOutput<'a> {
    schema_version: u16,
    projects: Vec<ProjectOutput<'a>>,
    issues: &'a [ProjectDiscoveryIssue],
}

#[derive(Serialize)]
struct ProjectOutput<'a> {
    config_path: &'a Path,
    workspace_root: &'a Path,
    sessions: Vec<ProjectSessionOutput<'a>>,
}

#[derive(Serialize)]
struct ProjectSessionOutput<'a> {
    #[serde(flatten)]
    session: SessionListEntryOutput<'a>,
    first_input_preview: Option<&'a str>,
    model: Option<&'a str>,
    last_activity_milliseconds: Option<i64>,
}

impl<'a> From<&'a SessionCatalogEntry> for ProjectSessionOutput<'a> {
    fn from(entry: &'a SessionCatalogEntry) -> Self {
        Self {
            session: SessionListEntryOutput::from(entry),
            first_input_preview: entry.first_input_preview(),
            model: entry.model(),
            last_activity_milliseconds: entry.last_activity_milliseconds(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        JournalCommit, ReducerAction, ReducerCommand, SemanticLedgerEntry, TurnInputSource, reduce,
    };
    use codepursuit_protocol::{CommandId, TurnId};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn project_json_flattens_optional_name_with_existing_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.db");
        let session_id = SessionId::new("project-name-json").unwrap();
        let journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
        for expected in [None, Some("跨项目会话"), None] {
            journal.set_session_name(expected).unwrap();
            let sessions = SqliteRuntimeJournal::list_sessions(&path).unwrap();
            let output = serde_json::to_value(ProjectSessionOutput::from(&sessions[0])).unwrap();
            assert_eq!(output["session_id"], "project-name-json");
            assert_eq!(
                output.get("name").and_then(|value| value.as_str()),
                expected
            );
            assert_eq!(output.get("name").is_some(), expected.is_some());
            for field in [
                "lineage",
                "first_input_preview",
                "model",
                "last_activity_milliseconds",
            ] {
                assert!(output.get(field).unwrap().is_null());
            }
        }
    }

    #[test]
    fn selection_binds_duplicate_ids_to_retained_config() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-n14-catalog-binding-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&directory).unwrap();
        let session_id = SessionId::new("duplicate-session").unwrap();
        let mut projects = Vec::new();
        for (name, activity) in [
            ("a-unknown", None),
            ("b-earlier", Some(10_i64)),
            ("c-later", Some(20)),
            ("d-same-time", Some(20)),
        ] {
            let workspace_root = directory.join(name);
            fs::create_dir(&workspace_root).unwrap();
            let database_path = workspace_root.join("session.db");
            let config_path = workspace_root.join("config.json");
            let mut journal =
                SqliteRuntimeJournal::create(&database_path, session_id.clone()).unwrap();
            if let Some(activity) = activity {
                let revision = journal.projection().revision();
                let turn_id = TurnId::new("sort-turn").unwrap();
                let reduction = reduce(
                    journal.projection(),
                    ReducerCommand {
                        expected_revision: revision,
                        action: ReducerAction::StartTurn {
                            turn_id: turn_id.clone(),
                        },
                    },
                )
                .unwrap();
                assert_eq!(
                    journal
                        .commit(
                            CommandId::new("sort-command").unwrap(),
                            revision,
                            reduction,
                            vec![SemanticLedgerEntry::UserInputAccepted {
                                turn_id,
                                source: TurnInputSource::User,
                                input: format!("first request for {name}"),
                                attachments: Vec::new(),
                            }]
                        )
                        .unwrap(),
                    JournalCommit::Committed
                );
                drop(journal);
                // Exact timestamps avoid sleeps and make the ordering deterministic.
                let connection = rusqlite::Connection::open(&database_path).unwrap();
                connection
                    .execute(
                        "UPDATE execution_events SET timestamp_milliseconds = ?1",
                        [activity],
                    )
                    .unwrap();
            } else {
                drop(journal);
            }
            let text = json!({
                "schema_version": 2, "database_path": database_path,
                "workspace_root": workspace_root, "session_id": session_id,
                "workspace_id": "n14-selection-workspace",
                "provider": { "kind": "openai", "origin": "https://provider.invalid",
                    "base_path": "/v1", "destination_fingerprint": "n14-selection-destination",
                    "account_profile": "n14-profile", "api_revision": "2026-08-24",
                    "model": name, "transport_options_fingerprint": "n14-selection-transport",
                    "credential_env": "CODEPURSUIT_N14_SELECTION_CREDENTIAL" },
                "builtin_policy": "read_only", "approval_policy": "deny",
                "instruction_policy": "disabled", "egress": { "expires_at_unix_ms": u64::MAX },
            })
            .to_string();
            fs::write(&config_path, &text).unwrap();
            projects.push(default_config::DiscoveredProject {
                config_path,
                workspace_root,
                config: ProductConfig::from_json(&text).unwrap(),
            });
        }
        let selected_config_path = directory.join("d-same-time/config.json");
        // The catalog owns the parsed configuration; selection must not reload or guess by ID.
        fs::write(&selected_config_path, b"changed after discovery").unwrap();
        let picker_catalog = ProjectPickerCatalog {
            projects,
            issues: Vec::new(),
        };
        let selected = picker_catalog
            .into_selection(ProjectSessionKey {
                source_index: 3,
                session_id: session_id.clone(),
            })
            .unwrap();
        assert_eq!(selected.session_id, session_id);
        assert_eq!(selected.config_path, selected_config_path);
        assert_eq!(
            selected.config.workspace_root(),
            directory.join("d-same-time")
        );
        assert_eq!(
            selected.config.database_path(),
            directory.join("d-same-time/session.db")
        );
        assert_eq!(
            selected.config.provider_target().model().as_str(),
            "d-same-time"
        );
        drop(selected);
        fs::remove_dir_all(directory).unwrap();
    }
}
