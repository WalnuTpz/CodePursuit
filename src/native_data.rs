use super::*;
use codepursuit::{CodingHistory, RestoreProject};

#[derive(Default)]
pub(super) struct ProjectOptions {
    project: Option<PathBuf>,
    linked: Option<PathBuf>,
    session: Option<SessionId>,
    fork: Option<SessionId>,
}

fn value<T>(
    arguments: &mut impl Iterator<Item = OsString>,
    option: &OsString,
    current: &Option<T>,
) -> Result<OsString, String> {
    if current.is_some() {
        return Err(format!("Specify {} only once", display_argument(option)));
    }
    arguments
        .next()
        .filter(|arg| !arg.is_empty() && !arg.as_encoded_bytes().starts_with(b"--"))
        .ok_or_else(|| format!("{} requires a value", display_argument(option)))
}

impl ProjectOptions {
    pub(super) fn parse(
        &mut self,
        option: &OsString,
        arguments: &mut impl Iterator<Item = OsString>,
    ) -> Result<(), String> {
        if option == "--project-copy" || option == "--linked-copy" {
            let slot = if option == "--project-copy" {
                &mut self.project
            } else {
                &mut self.linked
            };
            *slot = Some(value(arguments, option, slot)?.into());
        } else if option == "--session" || option == "--as" {
            let slot = if option == "--session" {
                &mut self.session
            } else {
                &mut self.fork
            };
            let id = value(arguments, option, slot)?
                .into_string()
                .map_err(|_| "restore Session ID is not UTF-8".to_owned())?;
            *slot = Some(SessionId::new(id).map_err(|error| error.to_string())?);
        } else {
            return Err(format!(
                "unexpected restore argument {}",
                display_argument(option)
            ));
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Option<RestoreProject>, String> {
        match (self.project, self.linked, self.session, self.fork) {
            (None, None, None, None) => Ok(None),
            (Some(project_copy), linked_copy, Some(session), Some(fork)) if session != fork => {
                Ok(Some(RestoreProject { session, fork, project_copy, linked_copy }))
            }
            _ => Err("To continue in a copy, use --project-copy <directory> --session <source-id> --as <new-id> together. Choose a new Session ID.".to_owned()),
        }
    }
}

#[derive(Default)]
pub(super) struct CodingOptions {
    child: Option<SessionId>,
    mutation: Option<String>,
    save: Option<PathBuf>,
}

pub(super) struct CodingSelection {
    child: SessionId,
    save: Option<(String, PathBuf)>,
}

impl CodingOptions {
    pub(super) fn parse(
        &mut self,
        option: &OsString,
        arguments: &mut impl Iterator<Item = OsString>,
    ) -> Result<(), String> {
        if option == "--coding" {
            let id = value(arguments, option, &self.child)?;
            self.child = Some(parse_coding_child_session_id(id).map_err(|_| {
                "changes --coding requires coding-{24 lowercase hexadecimal characters}".to_owned()
            })?);
        } else if option == "--save" {
            self.save = Some(value(arguments, option, &self.save)?.into());
        } else {
            self.mutation = Some(
                value(arguments, option, &self.mutation)?
                    .into_string()
                    .map_err(|_| "changes mutation ID is not UTF-8".to_owned())?,
            );
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        history: bool,
        workspace: bool,
        path: bool,
    ) -> Result<Option<CodingSelection>, String> {
        let Some(child) = self.child else {
            if self.mutation.is_some() || self.save.is_some() {
                return Err("changes --save and --mutation require --history --coding".to_owned());
            }
            return Ok(None);
        };
        if !history || workspace {
            return Err("Use --coding with --history and omit --workspace".to_owned());
        }
        let save = match (self.mutation, self.save) {
            (None, None) => None,
            (Some(id), Some(target)) if path => Some((id, target)),
            _ => {
                return Err(
                    "Use --path <file> --mutation <id> --save <new-file> together".to_owned(),
                );
            }
        };
        Ok(Some(CodingSelection { child, save }))
    }
}

impl CodingSelection {
    pub(super) fn run(
        self,
        config: &ProductConfig,
        parent: &SessionId,
        path: Option<&str>,
        json: bool,
    ) -> ExitCode {
        let child = match CodingHistory::open(config, parent, &self.child) {
            Ok(child) => child,
            Err(error) => return command_error("changes", &error),
        };
        let journal = child.journal();
        let workspace = child.workspace_id();
        let Some(path) = path else {
            let paths = journal
                .projection()
                .managed_mutations()
                .iter()
                .filter(|m| m.workspace_id() == workspace)
                .flat_map(|m| std::iter::once(m.relative_target()).chain(m.move_destination()))
                .map(|p| p.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            let result = if json {
                write_json(
                    &json!({"session_id": self.child, "workspace_id": workspace, "paths": paths}),
                )
            } else {
                let mut out = io::stdout().lock();
                writeln!(
                    out,
                    "Recorded paths in {}. Use --path to select a file.",
                    self.child.as_str()
                )
                .and_then(|_| {
                    paths
                        .iter()
                        .try_for_each(|p| writeln!(out, "  {}", terminal_text(p)))
                })
            };
            return output_result("changes", result);
        };
        if let Some((mutation, destination)) = self.save {
            if let Err(error) = child.save(path, &mutation, &destination) {
                return command_error("changes", &error);
            }
            let saved = destination.to_string_lossy();
            return output_result(
                "changes",
                if json {
                    write_json(
                        &json!({"session_id": self.child, "mutation_id": mutation, "saved": saved}),
                    )
                } else {
                    writeln!(
                        io::stdout().lock(),
                        "Saved {} to {}",
                        terminal_text(path),
                        terminal_text(&saved)
                    )
                },
            );
        }
        let history = match managed_mutation_history(journal.projection(), workspace, path, |r| {
            child.read_blob(r)
        }) {
            Ok(history) => history,
            Err(error) => return command_error("changes", &error),
        };
        show_history(journal, workspace, path, &history, json)
    }
}

pub(super) fn show_history(
    journal: &SqliteRuntimeJournal,
    workspace_id: &WorkspaceId,
    path: &str,
    history: &[ManagedHistoryEntry],
    json: bool,
) -> ExitCode {
    let session_id = journal.projection().session_id();
    let verifications = recorded_verifications(&ProductView::from_journal(journal));
    let result = if json {
        write_json(&ManagedHistoryOutput {
            session_id,
            workspace_id,
            path,
            managed_history: history,
            verifications: &verifications,
        })
    } else {
        write_managed_history(
            &mut io::stdout().lock(),
            session_id.as_str(),
            workspace_id,
            path,
            history,
            &verifications,
        )
    };
    output_result("changes", result)
}
