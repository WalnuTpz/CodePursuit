use super::ReadCoverage;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::BTreeMap;

#[cfg_attr(test, derive(Clone))]
#[derive(Default)]
pub(super) struct Files {
    paths: BTreeMap<String, BTreeMap<String, FileVersion>>,
    pages_observed: usize,
}

#[cfg_attr(test, derive(Clone))]
struct FileVersion {
    read: ReadCoverage,
    last_page: usize,
}

impl Files {
    pub(super) fn new(paths: &[String]) -> Self {
        Self {
            paths: paths
                .iter()
                .cloned()
                .map(|path| (path, BTreeMap::new()))
                .collect(),
            pages_observed: 0,
        }
    }

    pub(super) fn contains(&self, path: &str) -> bool {
        self.paths.contains_key(path)
    }

    pub(super) fn observe(&mut self, root: &str, path: &str, text: &str) {
        let Some(header) = read_header(text, root, path) else {
            return;
        };
        self.pages_observed += 1;
        let file = self
            .paths
            .entry(path.to_owned())
            .or_default()
            .entry(header.version.to_owned())
            .and_modify(|file| file.last_page = self.pages_observed)
            .or_insert_with(|| FileVersion {
                read: ReadCoverage::new(header.size),
                last_page: self.pages_observed,
            });
        file.read.read(header.offset, header.end);
    }

    pub(super) fn latest(&self, path: &str) -> Option<(&str, &ReadCoverage)> {
        let (version, file) = self
            .paths
            .get(path)?
            .iter()
            .max_by_key(|(_, file)| file.last_page)?;
        Some((version, &file.read))
    }

    pub(super) fn complete_versions(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.paths.keys().filter_map(|path| {
            let (version, read) = self.latest(path)?;
            read.complete().then(|| (path.clone(), version.to_owned()))
        })
    }

    pub(super) fn len(&self) -> usize {
        self.paths
            .values()
            .map(|versions| versions.len().max(1))
            .sum()
    }

    pub(super) fn into_rows(self) -> impl Iterator<Item = Value> {
        let mut rows = Vec::new();
        for (path, versions) in self.paths {
            if versions.is_empty() {
                rows.push(json!({"path": path, "kind": "no_record"}));
                continue;
            }
            let mut versions: Vec<_> = versions.into_iter().collect();
            versions.sort_unstable_by_key(|(_, file)| Reverse(file.last_page));
            for (version, file) in versions {
                let size = file.read.size;
                let (read_bytes, ranges) = file.read.merged();
                let complete = read_bytes == size;
                let mut row = json!({
                    "path": path,
                    "kind": if complete { "complete" } else { "partial" },
                    "read_version": version,
                    "read_bytes": read_bytes,
                    "size_bytes": size,
                });
                if !complete {
                    row["read_ranges"] = json!(ranges);
                }
                rows.push(row);
            }
        }
        rows.into_iter()
    }
}

struct ReadHeader<'a> {
    version: &'a str,
    offset: u64,
    end: u64,
    size: u64,
}

fn read_header<'a>(text: &'a str, root: &str, path: &str) -> Option<ReadHeader<'a>> {
    // Workspace identifiers and paths are emitted literally, and can contain
    // newlines or header-shaped text. Consume their exact normalized values
    // before looking for the actual header/body delimiter.
    let remainder = text
        .strip_prefix("workspace_id: ")?
        .strip_prefix(root)?
        .strip_prefix("\npath: ")?
        .strip_prefix(path)?
        .strip_prefix('\n')?;
    let (header, _) = remainder.split_once("\n\n")?;
    let field = |name: &str| header.lines().find_map(|line| line.strip_prefix(name));
    let version = field("read_version: ")?;
    let offset = field("byte_offset: ")?.parse::<u64>().ok()?;
    let returned = field("returned_bytes: ")?.parse::<u64>().ok()?;
    let size = field("size_bytes: ")?.parse::<u64>().ok()?;
    Some(ReadHeader {
        version,
        offset,
        end: offset + returned,
        size,
    })
}
