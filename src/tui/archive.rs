//! ZIP paths are display and lookup keys only. Never extract an archive tree.
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

use zip::ZipArchive;

#[derive(Debug)]
pub(super) struct Member {
    pub name: String,
    // Excel reloads the workbook when switching sheets. Text is loaded eagerly.
    pub _workbook: Option<tempfile::TempPath>,
}

pub(super) fn is_zip(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn open(path: &Path) -> Result<ZipArchive<BufReader<File>>, String> {
    if !path.metadata().is_ok_and(|m| m.is_file()) {
        return Err("Expected a regular ZIP file".into());
    }
    let file = File::open(path).map_err(|e| e.to_string())?;
    ZipArchive::new(BufReader::new(file)).map_err(|e| format!("Cannot read ZIP: {e}"))
}

fn safe_name(name: &str) -> Option<&str> {
    let name = name.trim_start_matches("./").trim_end_matches('/');
    (!name.contains('\\')
        && !name.chars().any(crate::is_unsafe_terminal_char)
        && name.as_bytes().get(1) != Some(&b':')
        && name.split('/').all(|part| !matches!(part, "" | "." | "..")))
    .then_some(name)
}

/// Collapse implied subdirectories, even if the ZIP lacks directory entries.
/// None means directory. Read only the central directory until selection.
pub(super) fn list(path: &Path, prefix: &str) -> Result<Vec<(String, Option<u64>)>, String> {
    let archive = open(path)?;
    let mut entries = BTreeMap::new();
    for index in 0..archive.len() {
        let file = archive.by_index_data(index).map_err(|e| e.to_string())?;
        if file.is_symlink() {
            continue;
        }
        let Ok(raw) = file.name() else { continue };
        let Some(rest) = safe_name(&raw).and_then(|name| name.strip_prefix(prefix)) else {
            continue;
        };
        let name = rest.split('/').next().unwrap_or_default();
        let dir = file.is_dir() || rest.contains('/');
        let size = (!dir).then(|| file.size());
        if let Some(old) = entries.insert(name.to_owned(), size)
            && (old.is_some() || size.is_some())
        {
            return Err(format!("Ambiguous ZIP entry: {prefix}{name}"));
        }
    }
    Ok(entries.into_iter().collect())
}

/// Stream one selected file into a private temporary file. Only a short
/// format suffix is retained so the regular file loaders can be reused.
pub(super) fn materialize(path: &Path, member: &str) -> Result<tempfile::TempPath, String> {
    let mut archive = open(path)?;
    let mut found = None;
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index).map_err(|e| e.to_string())?;
        let Ok(raw) = entry.name() else { continue };
        if safe_name(&raw) != Some(member) {
            continue;
        }
        if entry.is_symlink() || entry.is_dir() || found.replace(index).is_some() {
            return Err("Expected a unique regular ZIP entry".into());
        }
        if entry.encrypted() {
            return Err("Encrypted ZIP entries are not supported".into());
        }
    }
    let index = found.ok_or("ZIP entry unavailable · F5 to refresh")?;
    let file = archive
        .by_index(index)
        .map_err(|e| format!("Cannot open ZIP entry: {e}"))?;
    let size = file.size();
    let limit = crate::compress::max_decompress_bytes() as u64;
    if size > limit {
        return Err(format!(
            "ZIP entry exceeds the {limit} byte limit (--max-bytes)"
        ));
    }
    let leaf = member.rsplit('/').next().unwrap_or_default();
    let mut suffix = String::new();
    let lower = leaf.to_ascii_lowercase();
    let base = crate::compress::strip_compression_ext(&lower);
    if let Some(ext) = Path::new(base).extension().and_then(|s| s.to_str())
        && ext.len() <= 16
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        suffix.push('.');
        suffix.push_str(ext);
    }
    suffix.push_str(&lower[base.len()..]);
    let mut out = tempfile::Builder::new()
        .prefix("vitab-zip-")
        .suffix(&suffix)
        .tempfile()
        .map_err(|e| e.to_string())?;
    let count = io::copy(&mut file.take(size.saturating_add(1)), &mut out)
        .map_err(|e| format!("Cannot read ZIP entry: {e}"))?;
    if count != size {
        return Err("ZIP entry size does not match its directory".into());
    }
    Ok(out.into_temp_path())
}
