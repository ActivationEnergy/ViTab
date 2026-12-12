use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::MAX_COMMAND_HISTORY;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Command,
    Search,
}

pub(super) fn default_dir() -> Option<PathBuf> {
    let nonempty_env = |name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    if let Some(xdg) = nonempty_env("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("vitab"));
    }
    nonempty_env("HOME").map(|home| PathBuf::from(home).join(".config").join("vitab"))
}

fn read(path: &Path, kind: Kind) -> io::Result<Vec<String>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut history = Vec::new();
    for line in raw.lines() {
        let entry = match kind {
            Kind::Command => line.trim().trim_start_matches(':').trim(),
            Kind::Search => line,
        };
        if !entry.is_empty() {
            remember(&mut history, entry);
        }
    }
    Ok(history)
}

pub(super) fn load(path: &Path, kind: Kind) -> Vec<String> {
    read(path, kind).unwrap_or_default()
}

pub(super) fn remember(history: &mut Vec<String>, entry: &str) {
    if let Some(pos) = history.iter().position(|item| item == entry) {
        history.remove(pos);
    }
    history.push(entry.to_owned());
    let overflow = history.len().saturating_sub(MAX_COMMAND_HISTORY);
    history.drain(..overflow);
}

pub(super) fn save(path: &Path, kind: Kind, entry: &str) -> io::Result<Vec<String>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Lock a stable sibling inode across read, merge, and rename. Locking the data file would
    // let a competing writer lock the new inode between the rename and the first writer closing.
    let lock: File = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut history = read(path, kind)?;
    let line = entry.replace(['\r', '\n'], " ");
    remember(&mut history, &line);
    let (mut file, temp) = crate::writer::create_sibling_temp_file(path, true)?;
    let write = (|| {
        for item in &history {
            writeln!(file, "{item}")?;
        }
        Ok::<_, io::Error>(())
    })();
    drop(file);
    if let Err(err) = write.and_then(|()| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_updates_merge_and_search_entries_keep_significant_spaces() {
        let dir = std::env::temp_dir().join(format!("vitab_history_merge_{}", std::process::id()));
        let path = dir.join("search_history");
        let working = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (working, path) = (&working, &path);
                scope.spawn(move || {
                    working.wait();
                    save(path, Kind::Search, &format!("  :query{i} ")).unwrap();
                });
            }
        });
        let mut history = load(&path, Kind::Search);
        history.sort_unstable();
        let expected: Vec<_> = (0..8).map(|i| format!("  :query{i} ")).collect();
        assert_eq!(history, expected);
        fs::remove_dir_all(dir).unwrap();
    }
}
