use super::ReadCoverage;
use crate::git_diff::{DiffPageHeader, empty_tree_oid};
use codepursuit_protocol::ReviewStartedPayload;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

#[cfg_attr(test, derive(Clone))]
#[derive(Default)]
pub(super) struct Patches {
    // The Workspace has already been matched against the review. The returned
    // version binds the actual root and diff contents; keep paths separate too.
    rows: BTreeMap<(Option<String>, String), Patch>,
    pages_observed: usize,
}

#[cfg_attr(test, derive(Clone))]
struct Patch {
    read: ReadCoverage,
    utf8_replacements: u64,
    last_page: usize,
    staged: Option<bool>,
    pages: BTreeMap<u64, String>,
}

pub(super) enum Version {
    File(String),
    Aggregate(String),
}

impl Patch {
    fn members(&self) -> BTreeSet<String> {
        // Reconstruct lines at their actual offsets. A page may begin halfway
        // through a header, or just after the '+' of an added line.
        let mut body = String::new();
        for (&offset, page) in &self.pages {
            let Some(overlap) = body.len().checked_sub(offset as usize) else {
                return BTreeSet::new();
            };
            if overlap < page.len() {
                body.push_str(&page[overlap..]);
            }
        }
        if body.len() as u64 != self.read.size {
            return BTreeSet::new();
        }
        body.lines().filter_map(member).collect()
    }
}

// Live review runs Git with --no-renames, so both sides have the same
// literal name and quoting. Splitting at the midpoint preserves spaces.
fn member(line: &str) -> Option<String> {
    let pair = line.strip_prefix("diff --git ")?;
    let (left, right) = pair.split_at_checked(pair.len() / 2)?;
    let right = right.strip_prefix(' ')?;
    let quoted = left.starts_with('"');
    fn unquote(s: &str) -> Option<&str> {
        s.strip_prefix('"')?.strip_suffix('"')
    }
    let (left, right) = if quoted {
        (unquote(left)?, unquote(right)?)
    } else {
        (left, right)
    };
    let name = if left == right {
        left
    } else {
        let (a, old) = left.split_once('/')?;
        let (b, new) = right.split_once('/')?;
        if old != new || !matches!((a, b), ("a", "b") | ("i", "w") | ("c", "i") | ("c", "w")) {
            return None;
        }
        old
    };
    if !quoted {
        return Some(name.to_owned());
    }
    let mut decoded = Vec::new();
    let mut bytes = name.bytes();
    while let Some(b) = bytes.next() {
        decoded.push(if b == b'\\' {
            match bytes.next()? {
                b'a' => 7,
                b'b' => 8,
                b't' => 9,
                b'n' => 10,
                b'v' => 11,
                b'f' => 12,
                b'r' => 13,
                c @ (b'"' | b'\\') => c,
                c @ b'0'..=b'3' => {
                    let digits = [c, bytes.next()?, bytes.next()?];
                    u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 8).ok()?
                }
                _ => return None,
            }
        } else {
            b
        });
    }
    String::from_utf8(decoded).ok()
}

impl Patches {
    pub(super) fn observe(&mut self, review: &ReviewStartedPayload, arguments: &Value, text: &str) {
        let Some(header) = DiffPageHeader::parse(text, review.workspace_id.as_str()) else {
            return;
        };
        let matches_review = if let Some(head) = review.resolved_head.as_deref() {
            let baseline = review
                .resolved_base
                .as_deref()
                .unwrap_or_else(|| empty_tree_oid(head));
            header.field("head") == Some(head) && header.field("baseline") == Some(baseline)
        } else if header.field("head").is_none() {
            match review.scope.as_str() {
                "worktree" => {
                    arguments["staged"].as_bool() == Some(false)
                        && header.field("baseline").is_none()
                }
                "staged" => {
                    arguments["staged"].as_bool() == Some(true)
                        && header.field("baseline").is_none()
                }
                "uncommitted" => {
                    arguments["staged"].as_bool().is_some() && header.field("baseline").is_none()
                }
                "base" => review
                    .resolved_base
                    .as_deref()
                    .is_some_and(|base| header.field("baseline") == Some(base)),
                _ => false,
            }
        } else {
            false
        };
        if !matches_review {
            return;
        }
        let Some(version) = header.field("diff_version") else {
            return;
        };
        let path = arguments["path"].as_str();
        // A literal path can select both a deleted file and its new descendants.
        let inspect_members = review.resolved_head.is_none()
            && !super::manifest::uses_manifest(&review.task)
            && review
                .selected_paths
                .iter()
                .any(|file| crate::review::review_path_selected(file, path));
        let staged = if review.scope == "uncommitted" {
            arguments["staged"].as_bool()
        } else {
            None
        };
        self.pages_observed += 1;
        let patch = self
            .rows
            .entry((path.map(str::to_owned), version.to_owned()))
            .and_modify(|patch| patch.last_page = self.pages_observed)
            .or_insert_with(|| Patch {
                read: ReadCoverage::new(header.size),
                utf8_replacements: header.utf8_replacements,
                last_page: self.pages_observed,
                staged,
                pages: BTreeMap::new(),
            });
        if inspect_members
            && let Some((_, streams)) = text
                .strip_prefix("workspace_id: ")
                .and_then(|s| s.strip_prefix(review.workspace_id.as_str()))
                .and_then(|s| s.split_once("\n\nstdout:\n"))
            && let Some(page) = streams.get(..header.returned as usize)
        {
            let saved = patch.pages.entry(header.offset).or_default();
            if saved.len() < page.len() {
                *saved = page.to_owned();
            }
        }
        patch
            .read
            .read(header.offset, header.offset + header.returned);
    }

    pub(super) fn ranges(&self, path: Option<&str>, version: &str) -> &[(u64, u64)] {
        self.rows
            .get(&(path.map(str::to_owned), version.to_owned()))
            .map_or(&[], |patch| patch.read.ranges.as_slice())
    }

    pub(super) fn complete_versions(&self, selected: &[String]) -> BTreeMap<String, Version> {
        // A newer query can narrow or broaden an older one. A partial read of a
        // new version must not fall back to an earlier complete comparison.
        let mut rows = self.rows.iter().collect::<Vec<_>>();
        rows.sort_unstable_by_key(|(_, patch)| patch.last_page);
        let mut latest = BTreeMap::new();
        for ((query, version), patch) in rows {
            let complete = patch.read.complete();
            let members = complete.then(|| patch.members());
            for path in selected
                .iter()
                .filter(|path| crate::review::review_path_selected(path, query.as_deref()))
            {
                let key = (path, patch.staged.unwrap_or(false));
                if !complete {
                    latest.insert(key, None);
                } else if patch.read.size == 0 {
                    latest.remove(&key);
                } else if query.as_ref() == Some(path)
                    && members
                        .as_ref()
                        .is_some_and(|names| names.len() == 1 && names.contains(path))
                {
                    latest.insert(key, Some(Version::File(version.clone())));
                } else if members.as_ref().is_some_and(|names| names.contains(path)) {
                    latest.insert(key, Some(Version::Aggregate(version.clone())));
                } else {
                    latest.remove(&key);
                }
            }
        }
        // Do not collapse a staged and an unstaged patch into one version.
        selected
            .iter()
            .filter_map(|path| {
                let version = match (latest.remove(&(path, true)), latest.remove(&(path, false))) {
                    (Some(Some(v)), None) | (None, Some(Some(v))) => v,
                    _ => return None,
                };
                Some((path.clone(), version))
            })
            .collect()
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn observed(&self, staged: bool) -> bool {
        self.rows.values().any(|patch| patch.staged == Some(staged))
    }

    pub(super) fn into_rows(self) -> impl Iterator<Item = Value> {
        self.rows.into_iter().map(patch_row)
    }

    pub(super) fn into_recent_rows(self) -> impl Iterator<Item = Value> {
        let mut rows: Vec<_> = self.rows.into_iter().collect();
        rows.sort_unstable_by_key(|(_, patch)| Reverse(patch.last_page));
        rows.into_iter().map(patch_row)
    }
}

fn patch_row(((path, version), patch): ((Option<String>, String), Patch)) -> Value {
    let size = patch.read.size;
    let (read_bytes, ranges) = patch.read.merged();
    let complete = read_bytes == size;
    let mut row = json!({
        "path": path,
        "diff_version": version,
        "kind": if complete { "complete" } else { "partial" },
        "read_bytes": read_bytes,
        "size_bytes": size,
        "utf8_replacements": patch.utf8_replacements,
    });
    if let Some(staged) = patch.staged {
        row["staged"] = json!(staged);
    }
    if !complete {
        row["read_ranges"] = json!(ranges);
    }
    row
}
