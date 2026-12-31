use codepursuit_core::WorkspaceRelativePathV1;
use serde::de::Error as _;
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstructionSource {
    Personal,
    Workspace,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InstructionExclusions {
    personal: BTreeSet<WorkspaceRelativePathV1>,
    workspace: BTreeSet<WorkspaceRelativePathV1>,
}

impl InstructionExclusions {
    pub(crate) fn from_descriptor(snapshot: &str) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        struct Descriptor {
            #[serde(default)]
            instruction_exclusions: InstructionExclusions,
        }

        serde_json::from_str::<Descriptor>(snapshot).map(|value| value.instruction_exclusions)
    }

    pub(crate) fn paths(&self, source: InstructionSource) -> &BTreeSet<WorkspaceRelativePathV1> {
        match source {
            InstructionSource::Personal => &self.personal,
            InstructionSource::Workspace => &self.workspace,
        }
    }

    pub(crate) fn contains(
        &self,
        source: InstructionSource,
        path: &WorkspaceRelativePathV1,
    ) -> bool {
        self.paths(source).contains(path)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.personal.is_empty() && self.workspace.is_empty()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireExclusion {
    source: InstructionSource,
    path: String,
}

#[derive(Serialize)]
struct WireExclusionRef<'a> {
    source: InstructionSource,
    path: &'a str,
}

impl<'de> Deserialize<'de> for InstructionExclusions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<WireExclusion>::deserialize(deserializer)?;
        let mut result = Self::default();
        for entry in entries {
            let path = WorkspaceRelativePathV1::new(entry.path).map_err(D::Error::custom)?;
            match entry.source {
                InstructionSource::Personal if path.as_str() == "AGENTS.md" => {
                    result.personal.insert(path);
                }
                InstructionSource::Workspace
                    if matches!(
                        path.as_str().rsplit('/').next(),
                        Some("AGENTS.md" | "CLAUDE.md")
                    ) =>
                {
                    result.workspace.insert(path);
                }
                InstructionSource::Personal => {
                    return Err(D::Error::custom(
                        "personal instruction exclusion must be AGENTS.md",
                    ));
                }
                InstructionSource::Workspace => {
                    return Err(D::Error::custom(
                        "workspace instruction exclusion must name AGENTS.md or CLAUDE.md",
                    ));
                }
            }
        }
        Ok(result)
    }
}

impl Serialize for InstructionExclusions {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.personal.len() + self.workspace.len()))?;
        for source in [InstructionSource::Personal, InstructionSource::Workspace] {
            for path in self.paths(source) {
                seq.serialize_element(&WireExclusionRef {
                    source,
                    path: path.as_str(),
                })?;
            }
        }
        seq.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_exclusions_sort_deduplicate_and_keep_sources_separate() {
        let entries = json!([
            {"source": "workspace", "path": "vendor/CLAUDE.md"},
            {"source": "workspace", "path": "AGENTS.md"},
            {"source": "personal", "path": "AGENTS.md"},
            {"source": "workspace", "path": "vendor/CLAUDE.md"}
        ]);
        let exclusions: InstructionExclusions = serde_json::from_value(entries).unwrap();
        assert_eq!(
            serde_json::to_value(&exclusions).unwrap(),
            json!([
                {"source": "personal", "path": "AGENTS.md"},
                {"source": "workspace", "path": "AGENTS.md"},
                {"source": "workspace", "path": "vendor/CLAUDE.md"}
            ])
        );
        assert!(exclusions.contains(
            InstructionSource::Personal,
            &WorkspaceRelativePathV1::new("AGENTS.md").unwrap()
        ));
        assert!(!exclusions.contains(
            InstructionSource::Personal,
            &WorkspaceRelativePathV1::new("vendor/CLAUDE.md").unwrap()
        ));
        assert!(
            InstructionExclusions::from_descriptor(r#"{"other":1}"#)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            InstructionExclusions::from_descriptor(r#"{"other":1,"instruction_exclusions":[]}"#)
                .unwrap(),
            InstructionExclusions::default()
        );
    }

    #[test]
    fn rejects_invalid_exclusion_input() {
        for entry in [
            json!({"source": "other", "path": "AGENTS.md"}),
            json!({"source": "workspace", "path": "../AGENTS.md"}),
            json!({"source": "workspace", "path": "/AGENTS.md"}),
            json!({"source": "workspace", "path": "a//AGENTS.md"}),
            json!({"source": "workspace", "path": "a/other.md"}),
            json!({"source": "personal", "path": "x/AGENTS.md"}),
            json!({"source": "personal", "path": "CLAUDE.md"}),
            json!({"source": "workspace", "path": "AGENTS.md", "extra": true}),
        ] {
            assert!(serde_json::from_value::<InstructionExclusions>(json!([entry])).is_err());
        }
        assert!(
            InstructionExclusions::from_descriptor(r#"{"instruction_exclusions":null}"#).is_err()
        );
    }
}
