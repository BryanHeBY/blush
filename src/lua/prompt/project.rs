//! Finds project markers for the prompt's background directory probe.

use std::{collections::HashSet, path::Path, time::Duration};

const MAX_ENTRIES: usize = 4096;
pub(super) const TTL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Directory {
    pub files: HashSet<String>,
    pub folders: HashSet<String>,
    pub extensions: HashSet<String>,
    pub readable: bool,
    pub truncated: bool,
}

pub(super) fn scan(path: &Path) -> Directory {
    let mut result = Directory::default();
    let Ok(mut entries) = path.read_dir() else {
        return result;
    };
    result.readable = true;
    for entry in entries.by_ref().take(MAX_ENTRIES).flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            result.folders.insert(name);
        } else {
            for (index, _) in name.match_indices('.').filter(|(index, _)| *index != 0) {
                if index + 1 < name.len() {
                    result.extensions.insert(name[index + 1..].into());
                }
            }
            result.files.insert(name);
        }
    }
    result.truncated = entries.next().is_some();
    result
}
