use super::*;
use std::collections::BTreeSet;

pub(super) struct CodingReferences {
    pub(super) bindings: Vec<ChildRootBinding>,
    pub(super) handles: Arc<Vec<ReferenceDirectory>>,
}

impl CodingChildRegistry {
    pub(super) fn select_references(
        &self,
        ids: &[String],
        expected: Option<&[ChildRootBinding]>,
    ) -> Result<CodingReferences, RuntimePortError> {
        let mut seen = BTreeSet::new();
        let mut handles = Vec::with_capacity(ids.len());
        for id in ids {
            if !seen.insert(id) {
                return Err(planning_error(format!("duplicate reference ID: {id}")));
            }
            handles.push(
                self.references
                    .iter()
                    .find(|reference| reference.id() == id)
                    .cloned()
                    .ok_or_else(|| {
                        planning_error(format!("reference ID is not available: {id}"))
                    })?,
            );
        }
        let bindings = handles
            .iter()
            .map(|reference| ChildRootBinding {
                id: reference.id().to_owned(),
                root_identity: reference.root_identity().as_bytes().to_vec(),
            })
            .collect::<Vec<_>>();
        if expected.is_some_and(|original| original != bindings.as_slice()) {
            return Err(planning_error(format!(
                "coding reference root identity no longer matches its original grant: {}",
                ids.join(", ")
            )));
        }
        // Check that the opened names are still available before task allocation.
        codepursuit_platform::reject_workspace_overlaps(&[], &handles).map_err(|error| {
            planning_error(format!(
                "selected coding references are unavailable ({}): {error}",
                ids.join(", ")
            ))
        })?;
        Ok(CodingReferences {
            bindings,
            handles: Arc::new(handles),
        })
    }

    pub(super) fn original_references(
        &self,
        descriptor: &SessionDescriptor,
    ) -> Result<CodingReferences, RuntimePortError> {
        let grant: serde_json::Value =
            serde_json::from_str(descriptor.configuration_snapshot()).map_err(planning_error)?;
        let original: Vec<ChildRootBinding> = match grant.get("references") {
            Some(value) => serde_json::from_value(value.clone()).map_err(planning_error)?,
            None => Vec::new(),
        };
        let ids = original
            .iter()
            .map(|root| root.id.clone())
            .collect::<Vec<_>>();
        self.select_references(&ids, Some(&original))
    }
}

pub(super) fn reference_resources(references: &[ReferenceDirectory]) -> Vec<String> {
    references
        .iter()
        .map(|reference| {
            format!(
                "reference:{}: read-only root {:?}; child tools and Strong processes read /references/{}",
                reference.id(),
                reference.root_path(),
                reference.id(),
            )
        })
        .collect()
}

pub(super) fn reject_reference_container_overlap(
    state_root: &std::path::Path,
    references: &[ReferenceDirectory],
) -> Result<(), RuntimePortError> {
    if references.is_empty() {
        return Ok(());
    }
    let container = state_root.with_extension("coding-roots");
    let parent = container
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let container = std::fs::canonicalize(parent).map_err(planning_error)?.join(
        container
            .file_name()
            .ok_or_else(|| planning_error("coding workspace container has no file name"))?,
    );
    for reference in references {
        let root = std::fs::canonicalize(reference.root_path()).map_err(planning_error)?;
        if container.starts_with(root) {
            return Err(planning_error(format!(
                "coding workspace container overlaps read-only reference {}",
                reference.id()
            )));
        }
    }
    Ok(())
}

// Original result readers use the resource disclosure recorded with the intent;
// they do not reopen references that may since have been removed or rebound.
pub(super) fn original_reference_resources(
    resources: &[String],
    bindings: &[ChildRootBinding],
    offset: usize,
) -> Option<Vec<String>> {
    let selected = resources.get(offset..offset.checked_add(bindings.len())?)?;
    for (resource, binding) in selected.iter().zip(bindings) {
        let prefix = format!("reference:{}: read-only root ", binding.id);
        let suffix = format!(
            "; child tools and Strong processes read /references/{}",
            binding.id
        );
        let root = resource.strip_prefix(&prefix)?.strip_suffix(&suffix)?;
        if root.is_empty() {
            return None;
        }
    }
    Some(selected.to_vec())
}
