use crate::SessionRuntime;
use codepursuit_extensions::{CodingRolePreferences, SkillSource};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SkillEntry {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) source: SkillSource,
    pub(super) path: String,
    pub(super) local_path: String,
    pub(super) automatic_enabled: bool,
    pub(super) disable_model_invocation: bool,
    pub(super) invocation_note: Option<String>,
    pub(super) shadows_personal: bool,
    pub(super) coding: Option<CodingRolePreferences>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SkillsSnapshot {
    pub(super) skills: Vec<SkillEntry>,
    pub(super) selected: usize,
    pub(super) query: String,
    pub(super) issues: Vec<String>,
    pub(super) truncated: bool,
    pub(super) shadowed_names: Vec<String>,
    pub(super) policy: String,
}

pub(super) enum SkillsKeyAction {
    Ignore,
    Close,
    Select(String),
    Preview(String),
}

#[derive(Debug, Default)]
pub(super) struct SkillsState {
    open: bool,
    catalog: Vec<SkillEntry>,
    issues: Vec<String>,
    truncated: bool,
    shadowed_names: Vec<String>,
    policy: String,
    query: String,
    selected: usize,
}

impl SkillsState {
    pub(super) fn open(&mut self, runtime: &SessionRuntime) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.catalog.clear();
        self.issues.clear();
        self.truncated = false;
        self.shadowed_names.clear();
        let status = runtime.instruction_status();
        self.policy = status.policy.to_owned();
        match runtime.discover_skills() {
            Ok(catalog) => {
                let codepursuit_extensions::SkillCatalog {
                    skills,
                    issues,
                    truncated,
                    shadowed_names,
                } = catalog;
                self.catalog = skills
                    .into_iter()
                    .map(|skill| SkillEntry {
                        name: skill.name,
                        description: skill.description,
                        source: skill.source,
                        path: skill.path.as_str().to_owned(),
                        local_path: skill.local_path.display().to_string(),
                        coding: skill.coding,
                        automatic_enabled: crate::skills::automatic_skill_enabled(
                            &self.policy,
                            &skill.source,
                            skill.disable_model_invocation,
                        ),
                        disable_model_invocation: skill.disable_model_invocation,
                        invocation_note: skill.invocation_note,
                        shadows_personal: skill.shadowed_personal_path.is_some(),
                    })
                    .collect();
                self.issues = issues;
                self.truncated = truncated;
                self.shadowed_names = shadowed_names;
            }
            Err(error) => self.issues.push(error.to_string()),
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn snapshot(&self) -> Option<SkillsSnapshot> {
        self.open.then(|| {
            let skills = self.matches();
            SkillsSnapshot {
                selected: self.selected.min(skills.len().saturating_sub(1)),
                skills,
                query: self.query.clone(),
                issues: self.issues.clone(),
                truncated: self.truncated,
                shadowed_names: self.shadowed_names.clone(),
                policy: self.policy.clone(),
            }
        })
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> SkillsKeyAction {
        if !self.open {
            return SkillsKeyAction::Ignore;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.open = false;
            return SkillsKeyAction::Close;
        }
        match key.code {
            KeyCode::Esc => {
                self.open = false;
                SkillsKeyAction::Close
            }
            KeyCode::Enter => {
                let skills = self.matches();
                let Some(skill) = skills.get(self.selected) else {
                    return SkillsKeyAction::Ignore;
                };
                self.open = false;
                SkillsKeyAction::Select(skill.name.clone())
            }
            KeyCode::F(3) => self
                .matches()
                .get(self.selected)
                .map_or(SkillsKeyAction::Ignore, |skill| {
                    SkillsKeyAction::Preview(skill.name.clone())
                }),
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                SkillsKeyAction::Ignore
            }
            KeyCode::Down => {
                let count = self.matches().len();
                if count > 0 {
                    self.selected = self.selected.saturating_add(1).min(count - 1);
                }
                SkillsKeyAction::Ignore
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(6);
                SkillsKeyAction::Ignore
            }
            KeyCode::PageDown => {
                let count = self.matches().len();
                if count > 0 {
                    self.selected = self.selected.saturating_add(6).min(count - 1);
                }
                SkillsKeyAction::Ignore
            }
            KeyCode::Home => {
                self.selected = 0;
                SkillsKeyAction::Ignore
            }
            KeyCode::End => {
                self.selected = self.matches().len().saturating_sub(1);
                SkillsKeyAction::Ignore
            }
            KeyCode::Backspace => {
                self.query
                    .truncate(previous_boundary(&self.query, self.query.len()));
                self.selected = 0;
                SkillsKeyAction::Ignore
            }
            KeyCode::Char(character)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                if !character.is_control() {
                    self.query.push(character);
                    self.selected = 0;
                }
                SkillsKeyAction::Ignore
            }
            _ => SkillsKeyAction::Ignore,
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if !self.open {
            return;
        }
        self.query
            .extend(text.chars().filter(|character| !character.is_control()));
        self.selected = 0;
    }

    fn matches(&self) -> Vec<SkillEntry> {
        let query = self.query.to_lowercase();
        self.catalog
            .iter()
            .filter(|skill| {
                query.is_empty()
                    || skill.name.to_lowercase().contains(&query)
                    || skill.description.to_lowercase().contains(&query)
            })
            .cloned()
            .collect()
    }
}

fn previous_boundary(input: &str, cursor: usize) -> usize {
    input[..cursor]
        .char_indices()
        .next_back()
        .map_or(0, |(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> SkillsState {
        SkillsState {
            open: true,
            catalog: vec![
                SkillEntry {
                    name: "alpha".to_owned(),
                    description: "first workflow".to_owned(),
                    source: SkillSource::Workspace,
                    path: ".agents/skills/alpha/SKILL.md".to_owned(),
                    local_path: "/workspace/.agents/skills/alpha/SKILL.md".to_owned(),
                    automatic_enabled: true,
                    disable_model_invocation: false,
                    invocation_note: None,
                    shadows_personal: false,
                    coding: None,
                },
                SkillEntry {
                    name: "beta".to_owned(),
                    description: "second process".to_owned(),
                    source: SkillSource::Personal,
                    path: "skills/beta/SKILL.md".to_owned(),
                    local_path: "/home/user/.config/codepursuit/skills/beta/SKILL.md".to_owned(),
                    automatic_enabled: false,
                    disable_model_invocation: true,
                    invocation_note: None,
                    shadows_personal: false,
                    coding: None,
                },
            ],
            policy: "agents".to_owned(),
            ..SkillsState::default()
        }
    }

    #[test]
    fn search_filters_name_and_description_and_resets_selection() {
        let mut state = state();
        state.selected = 1;
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)),
            SkillsKeyAction::Ignore
        ));
        assert_eq!(state.snapshot().unwrap().skills.len(), 1);
        assert_eq!(state.snapshot().unwrap().skills[0].name, "alpha");
        assert_eq!(state.snapshot().unwrap().selected, 0);
    }

    #[test]
    fn escape_closes_without_losing_the_catalog_draft_state() {
        let mut state = state();
        state.query = "alp".to_owned();
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            SkillsKeyAction::Close
        ));
        assert!(!state.is_open());
        assert_eq!(state.query, "alp");
    }

    #[test]
    fn enter_returns_the_selected_manual_only_name_without_running_it() {
        let mut state = state();
        state.selected = 1;
        assert!(state.snapshot().unwrap().skills[1].disable_model_invocation);
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            SkillsKeyAction::Select(name) if name == "beta"
        ));
        assert!(!state.is_open());
    }

    #[test]
    fn picker_discovers_and_selects_manual_only_skill() {
        let directory = tempfile::tempdir().unwrap();
        for (name, manual_only) in [("manual-review", true), ("auto-review", false)] {
            let path = directory
                .path()
                .join(format!(".agents/skills/{name}/SKILL.md"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                path,
                format!(
                    "---\nname: {name}\ndescription: Review\ndisable-model-invocation: {manual_only}\n---\nReview instructions\n"
                ),
            )
            .unwrap();
        }
        let config =
            crate::ProductConfig::from_json(include_str!("../../examples/config.v2.json")).unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let runtime = SessionRuntime::create(
            directory.path().join("runtime.db"),
            directory.path(),
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::ReadOnly,
            crate::SessionApproval::Deny,
            crate::WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        let mut state = SkillsState::default();
        state.open(&runtime);
        let snapshot = state.snapshot().unwrap();
        let manual = snapshot
            .skills
            .iter()
            .find(|skill| skill.name == "manual-review")
            .unwrap();
        assert!(manual.disable_model_invocation);
        assert!(!manual.automatic_enabled);
        let automatic = snapshot
            .skills
            .iter()
            .find(|skill| skill.name == "auto-review")
            .unwrap();
        assert!(!automatic.disable_model_invocation);
        assert!(automatic.automatic_enabled);

        for character in "manual-review".chars() {
            assert!(matches!(
                state.key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)),
                SkillsKeyAction::Ignore
            ));
        }
        assert_eq!(state.snapshot().unwrap().skills.len(), 1);
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            SkillsKeyAction::Select(name) if name == "manual-review"
        ));
    }
}
