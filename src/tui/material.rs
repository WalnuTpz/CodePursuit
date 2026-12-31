use super::*;
use crate::input::{MaterialCommand, MaterialRange};
use crate::session::{MaterialDeleteOutcome, MaterialSaveOutcome};

impl TuiAdapter {
    fn material_attachments(&self) -> &[InputAttachmentSelection] {
        match &self.recovery_panel {
            Some(input_recovery::RecoveryPanel::Edit(editor)) => &editor.attachments,
            _ => &self.attachments,
        }
    }

    pub(super) fn selected_material_bytes(&self) -> usize {
        self.material_attachments()
            .iter()
            .filter_map(InputAttachmentSelection::material_source)
            .map(|(_, range)| range.end - range.start)
            .sum()
    }

    fn select_material(
        &mut self,
        runtime: &SessionRuntime,
        id: &str,
        range: Option<MaterialRange>,
    ) -> Result<(), crate::session::SessionRuntimeError> {
        self.update_material_selections(|attachments| {
            runtime.select_input_material(id, range, attachments)
        })
    }

    fn update_material_selections(
        &mut self,
        operation: impl FnOnce(
            &mut Vec<InputAttachmentSelection>,
        ) -> Result<(), crate::session::SessionRuntimeError>,
    ) -> Result<(), crate::session::SessionRuntimeError> {
        if let Some(input_recovery::RecoveryPanel::Edit(editor)) = &mut self.recovery_panel {
            let before = editor.attachments.clone();
            operation(&mut editor.attachments)?;
            if editor.attachments != before {
                editor.changed();
            }
            Ok(())
        } else {
            let before = self.attachments.clone();
            operation(&mut self.attachments)?;
            if self.attachments != before {
                self.ordinary_attachments_changed();
            }
            Ok(())
        }
    }

    pub(super) fn persist_material_candidate(&mut self, runtime: &mut SessionRuntime) {
        let Some(text) = self.pending_material.take() else {
            return;
        };
        if runtime.pending_input_material().is_some() {
            self.show_notice(
                "Save or discard the existing unsaved material before adding another.".to_owned(),
            );
            return;
        }
        match runtime.create_input_material(&text) {
            Ok(outcome) => self.material_save_outcome(runtime, outcome, Some(text)),
            Err(error) => {
                self.pending_material = Some(text);
                self.show_notice(format!("Material was not saved: {error}"));
            }
        }
    }

    fn material_save_outcome(
        &mut self,
        runtime: &SessionRuntime,
        outcome: MaterialSaveOutcome,
        text: Option<String>,
    ) {
        match outcome {
            MaterialSaveOutcome::Saved(material) => {
                let id = material.material_id;
                let text = match text {
                    Some(text) => Ok(text),
                    None => runtime.input_material_text(&id),
                };
                match text {
                    Ok(text) => {
                        self.source = Some(source::SourcePanel::material(
                            id.clone(),
                            Arc::<str>::from(text),
                            self.selected_material_bytes(),
                        ));
                        self.show_notice(format!(
                            "Material saved: {id}. Existing selections kept; select text to add."
                        ));
                    }
                    Err(error) => self.show_notice(format!(
                        "Material {id} was saved but could not be opened: {error}"
                    )),
                }
            }
            MaterialSaveOutcome::Pending {
                material_id,
                outcome_unknown,
                reason,
            } => self.show_notice(format!(
                "Material {material_id} is unsaved{}: {reason}. Open /material to retry or discard.",
                if outcome_unknown { " (outcome unknown)" } else { "" }
            )),
        }
    }

    pub(super) fn open_material_list(&mut self, runtime: &SessionRuntime) {
        match runtime.input_materials() {
            Ok(materials) => {
                let selections =
                    crate::input::indexed_material_selections(self.material_attachments())
                        .map(|(_, index, selection)| {
                            (
                                selection
                                    .path()
                                    .material_id()
                                    .expect("material selection has an ID")
                                    .to_owned(),
                                index,
                                crate::input::material_selection_range_label(selection, &materials),
                            )
                        })
                        .collect();
                let pending = runtime
                    .pending_input_material()
                    .map(|candidate| format!("{}: {}", candidate.material_id, candidate.reason))
                    .or_else(|| {
                        self.pending_material
                            .as_ref()
                            .map(|text| format!("unsaved material: {} bytes", text.len()))
                    });
                self.source = Some(source::SourcePanel::material_list(
                    materials,
                    selections,
                    self.selected_material_bytes(),
                    pending,
                ));
            }
            Err(error) => self.show_notice(format!("Could not list materials: {error}")),
        }
    }

    pub(super) fn open_material(&mut self, runtime: &SessionRuntime, id: &str) {
        let result = (|| {
            let materials = runtime
                .input_materials()
                .map_err(|error| error.to_string())?;
            let exact = materials.iter().find(|material| material.material_id == id);
            let material = if let Some(material) = exact {
                material
            } else {
                let mut matches = materials
                    .iter()
                    .filter(|material| material.material_id.starts_with(id));
                let material = matches
                    .next()
                    .ok_or_else(|| format!("material {id} was not found"))?;
                if matches.next().is_some() {
                    return Err(format!("material ID {id} is ambiguous"));
                }
                material
            };
            let text = runtime
                .input_material_text(&material.material_id)
                .map_err(|error| error.to_string())?;
            Ok((material.material_id.clone(), text))
        })();
        match result {
            Ok((id, text)) => {
                self.source = Some(source::SourcePanel::material(
                    id,
                    Arc::<str>::from(text),
                    self.selected_material_bytes(),
                ));
                self.clear_notice();
            }
            Err(error) => self.show_notice(format!("Could not open material: {error}")),
        }
    }

    pub(super) fn edit_material(
        &mut self,
        runtime: &mut SessionRuntime,
        id: &str,
    ) -> io::Result<()> {
        if let Some(original) = self.material_edit_original(runtime, id) {
            self.external_edit(
                runtime,
                &original,
                MAX_INPUT_MATERIAL_BYTES,
                |ui, runtime, edited| {
                    ui.apply_material_edit(runtime, &original, edited);
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn material_edit_original(
        &mut self,
        runtime: &SessionRuntime,
        id: &str,
    ) -> Option<String> {
        if self.pending_material.is_some() || runtime.pending_input_material().is_some() {
            self.show_notice(
                "Save or discard the unsaved material before editing a copy.".to_owned(),
            );
            return None;
        }
        match runtime.input_material_text(id) {
            Ok(text) => Some(text),
            Err(error) => {
                self.show_notice(format!("Could not open material for editing: {error}"));
                None
            }
        }
    }

    pub(super) fn apply_material_edit(
        &mut self,
        runtime: &mut SessionRuntime,
        original: &str,
        edited: String,
    ) {
        if edited == original {
            self.show_notice("Material unchanged.".to_owned());
        } else if edited.is_empty() {
            self.show_notice("Material cannot be empty.".to_owned());
        } else {
            self.stage_material_candidate(&edited);
            if self.pending_material.is_some() {
                self.persist_material_candidate(runtime);
            }
        }
    }

    pub(super) fn material_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: MaterialCommand,
    ) -> io::Result<()> {
        match command {
            MaterialCommand::List => self.open_material_list(runtime),
            MaterialCommand::Show(id) => self.open_material(runtime, &id),
            MaterialCommand::Add(path) => match runtime.import_input_material(&path) {
                Ok(outcome) => self.material_save_outcome(runtime, outcome, None),
                Err(error) => self.show_notice(format!("Could not import material: {error}")),
            },
            MaterialCommand::Select { id, range } => {
                match self.select_material(runtime, &id, range) {
                    Ok(()) => self.show_notice(format!(
                        "Selected material: {} bytes in this input.",
                        self.selected_material_bytes()
                    )),
                    Err(error) => self.show_notice(format!("Could not select material: {error}")),
                }
            }
            MaterialCommand::Replace { id, index, range } => {
                match self.update_material_selections(|attachments| {
                    runtime.change_input_material_selection(&id, index, Some(range), attachments)
                }) {
                    Ok(()) => self.show_notice(format!(
                        "Replaced material selection: {} bytes in this input.",
                        self.selected_material_bytes()
                    )),
                    Err(error) => {
                        self.show_notice(format!("Could not replace material selection: {error}"))
                    }
                }
            }
            MaterialCommand::Unselect { id, index } => {
                match self.update_material_selections(|attachments| {
                    runtime.change_input_material_selection(&id, index, None, attachments)
                }) {
                    Ok(()) => self.show_notice(format!(
                        "Removed material selection: {} bytes in this input.",
                        self.selected_material_bytes()
                    )),
                    Err(error) => {
                        self.show_notice(format!("Could not remove material selection: {error}"))
                    }
                }
            }
            MaterialCommand::Delete(id) => {
                if let Err(error) = self.select_material(runtime, &id, None) {
                    self.show_notice(format!("Could not clear material selection: {error}"));
                    return Ok(());
                }
                let Some(snapshot) = self.input_snapshot() else {
                    self.show_notice(
                        "Cannot delete material before the input draft is loaded.".to_owned(),
                    );
                    return Ok(());
                };
                match runtime.delete_input_material(&id, &snapshot) {
                    Ok(MaterialDeleteOutcome::Deleted) => {
                        self.input_snapshot_saved(runtime)?;
                        self.show_notice(format!("Material {id} deleted."));
                    }
                    Ok(MaterialDeleteOutcome::SelectionSaved {
                        outcome_unknown,
                        reason,
                    }) => {
                        self.input_snapshot_saved(runtime)?;
                        self.show_notice(format!(
                            "Selection was saved; material deletion{}: {reason}",
                            if outcome_unknown {
                                " is unconfirmed"
                            } else {
                                " failed"
                            }
                        ));
                    }
                    Err(error) => {
                        let reason = format!("Material was not deleted: {error}");
                        if let Some(input_recovery::RecoveryPanel::Edit(editor)) =
                            &self.recovery_panel
                        {
                            self.fail_recovery_save(editor.edit_version, reason.clone(), &error);
                        }
                        self.show_notice(reason);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn retry_material(&mut self, runtime: &mut SessionRuntime) {
        if runtime.pending_input_material().is_some() {
            match runtime.retry_pending_input_material() {
                Ok(outcome) => self.material_save_outcome(runtime, outcome, None),
                Err(error) => self.show_notice(format!("Could not retry material: {error}")),
            }
        } else if self.pending_material.is_some() {
            self.persist_material_candidate(runtime);
        }
    }

    pub(super) fn discard_material_candidate(&mut self, runtime: &mut SessionRuntime) {
        if runtime.pending_input_material().is_some() {
            match runtime.discard_pending_input_material() {
                Ok(()) => self.show_notice("Unsaved material discarded.".to_owned()),
                Err(error) => self.show_notice(format!("Could not discard material: {error}")),
            }
        } else if self.pending_material.take().is_some() {
            self.show_notice("Unsaved material discarded.".to_owned());
        }
    }
}
