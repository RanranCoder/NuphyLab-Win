//! Folder transfer cache with ZIP reuse, disk accounting and expiry.
//! Mac `PocketFolderTransfer` parity adapted to plain local paths: the cache
//! holds one `pocket-<token>/` job directory per preparation containing the
//! archive plus a `.pocket-transfer.json` marker. Unchanged sources reuse an
//! existing archive (retention restarts); archives expire after seven days
//! unless the pocket store, the smart-clipboard history or the current file
//! clipboard still reference them. Unknown folders are only counted.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::zip;
use super::store::uuid_v4;

pub const MARKER_NAME: &str = ".pocket-transfer.json";
pub const LEGACY_PREFIX: &str = "pocket-";
pub const LEGACY_SUFFIX: &str = ".zip";
/// Bounds the marker itself and the unowned residue walk (Mac parity).
const MAXIMUM_MARKER_BYTES: i64 = 4096;
const MAXIMUM_VISITED: usize = 20_000;

pub struct Limits {
    pub maximum_entries: usize,
    pub maximum_bytes: i64,
    pub maximum_cache_bytes: i64,
    pub retention_days: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            maximum_entries: 10_000,
            maximum_bytes: 1024 * 1024 * 1024,
            maximum_cache_bytes: 4 * 1024 * 1024 * 1024,
            retention_days: 7,
        }
    }
}

fn zh_en(zh: &str, en: &str) -> String {
    format!("{zh} / {en}")
}

pub fn limit_message() -> String {
    zh_en("文件夹超过 10,000 项或 1 GB，请缩小范围。", "Folder exceeds 10,000 entries or 1 GB. Choose fewer files.")
}

pub fn cache_full_message() -> String {
    zh_en("文件夹传输缓存已满，可在键盘口袋查看占用空间。", "Folder transfer cache is full. Check storage in Keyboard Pocket.")
}

pub fn unsafe_cache_message() -> String {
    zh_en("临时文件夹不可用，原内容已保留。", "Temporary transfer folder is unavailable. Originals were kept.")
}

pub fn changed_message() -> String {
    zh_en("文件夹在打包时发生变化，请重试。", "The folder changed while preparing. Try again.")
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct Signature {
    pub size: i64,
    pub mtime: i64,
    #[serde(rename = "mtimeNanos")]
    pub mtime_nanos: u32,
}

impl Signature {
    fn of(meta: &std::fs::Metadata) -> Signature {
        let (mtime, mtime_nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
            .unwrap_or((0, 0));
        Signature { size: meta.len() as i64, mtime, mtime_nanos }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Marker {
    version: i32,
    token: String,
    #[serde(rename = "createdAt")]
    created_at: i64,
    archive: String,
    #[serde(rename = "sourceKey")]
    source_key: String,
    #[serde(rename = "archiveSignature")]
    archive_signature: Option<Signature>,
    shared: Option<bool>,
}

#[derive(Debug)]
pub struct Prepared {
    pub archive: PathBuf,
    pub job: PathBuf,
    pub token: String,
}

struct Snapshot {
    entries: BTreeMap<String, Signature>,
    bytes: i64,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Lexical, case-insensitive path key for containment comparisons.
fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn metadata_of(path: &Path) -> Result<std::fs::Metadata, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| unsafe_cache_message())?;
    if meta.file_type().is_symlink() {
        return Err(zh_en("链接内容不受支持。", "Linked content is not supported."));
    }
    if !meta.is_dir() && !meta.is_file() {
        return Err(unsafe_cache_message());
    }
    Ok(meta)
}

fn walk_snapshot(paths: &[PathBuf], limits: &Limits, entries: &mut BTreeMap<String, Signature>, bytes: &mut i64) -> Result<(), String> {
    fn record(path: &Path, limits: &Limits, entries: &mut BTreeMap<String, Signature>, bytes: &mut i64) -> Result<(), String> {
        let key = path_key(path);
        if entries.contains_key(&key) {
            return Ok(());
        }
        let meta = metadata_of(path)?;
        if entries.len() >= limits.maximum_entries {
            return Err(limit_message());
        }
        if meta.is_file() {
            let size = meta.len() as i64;
            if size > limits.maximum_bytes.saturating_sub(*bytes) {
                return Err(limit_message());
            }
            *bytes += size;
        }
        entries.insert(key, Signature::of(&meta));
        Ok(())
    }
    for path in paths {
        record(path, limits, entries, bytes)?;
        if metadata_of(path)?.is_dir() {
            let mut stack = vec![path.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let children = std::fs::read_dir(&dir).map_err(|_| unsafe_cache_message())?;
                for child in children.filter_map(|c| c.ok()) {
                    let child = child.path();
                    record(&child, limits, entries, bytes)?;
                    if metadata_of(&child)?.is_dir() {
                        stack.push(child);
                    }
                }
            }
        }
    }
    Ok(())
}

fn snapshot(paths: &[PathBuf], limits: &Limits) -> Result<Snapshot, String> {
    let mut entries = BTreeMap::new();
    let mut bytes = 0i64;
    walk_snapshot(paths, limits, &mut entries, &mut bytes)?;
    Ok(Snapshot { entries, bytes })
}

fn source_key(top_paths: &[PathBuf], entries: &BTreeMap<String, Signature>) -> String {
    let mut hash = Sha256::new();
    let mut append = |value: &str| hash.update(value.as_bytes());
    for path in top_paths {
        append(&path_key(path));
        append("\u{0}");
    }
    append("");
    for (key, signature) in entries {
        append(key);
        append("\u{0}");
        append(&format!("{},{},{}", signature.size, signature.mtime, signature.mtime_nanos));
        append("\u{0}");
    }
    format!("{:x}", hash.finalize())
}

fn owned_archive(job: &Path) -> Option<(Marker, i64)> {
    let name = job.file_name()?.to_string_lossy().to_string();
    let token = name.strip_prefix(LEGACY_PREFIX)?;
    if token.is_empty() || name != format!("{LEGACY_PREFIX}{token}") {
        return None;
    }
    if !job.is_dir() {
        return None;
    }
    let marker_path = job.join(MARKER_NAME);
    let marker_meta = std::fs::symlink_metadata(&marker_path).ok()?;
    if !marker_meta.is_file() || marker_meta.len() as i64 > MAXIMUM_MARKER_BYTES {
        return None;
    }
    let marker: Marker = serde_json::from_slice(&std::fs::read(&marker_path).ok()?).ok()?;
    if marker.version != 1 || marker.token != token || marker.archive.is_empty() {
        return None;
    }
    if marker.archive.contains('\\') || marker.archive.contains('/') || marker.archive != format!("{LEGACY_PREFIX}{token}{LEGACY_SUFFIX}") {
        return None;
    }
    let archive_path = job.join(&marker.archive);
    let archive_meta = std::fs::symlink_metadata(&archive_path).ok()?;
    if !archive_meta.is_file() {
        return None;
    }
    // The job directory must hold exactly the marker and the archive: a
    // user-edited folder is not ours to remove (Mac contents-of-directory parity).
    let contents: std::collections::HashSet<String> = match std::fs::read_dir(job) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect(),
        Err(_) => return None,
    };
    let expected: std::collections::HashSet<String> = [MARKER_NAME.to_string(), marker.archive.clone()].into();
    if contents != expected {
        return None;
    }
    let archive_mtime = archive_meta.modified().ok()?;
    let marker_mtime = marker_meta.modified().ok()?;
    if archive_mtime > marker_mtime {
        return None;
    }
    if let Some(signature) = &marker.archive_signature {
        if *signature != Signature::of(&archive_meta) {
            return None;
        }
    }
    let bytes = archive_meta.len() as i64 + marker_meta.len() as i64;
    Some((marker, bytes))
}

fn remove_archive(job: &Path, marker: &Marker) -> Result<(), String> {
    // Re-validate ownership so a user addition racing this operation survives.
    let Some((current, _)) = owned_archive(job) else { return Ok(()) };
    if current.token != marker.token || current.archive != marker.archive || current.created_at != marker.created_at || current.shared != marker.shared {
        return Ok(());
    }
    let _ = std::fs::remove_file(job.join(&marker.archive));
    let _ = std::fs::remove_file(job.join(MARKER_NAME));
    let _ = std::fs::remove_dir(job);
    Ok(())
}

fn unowned_bytes(root: &Path, visited: &mut usize) -> Result<i64, String> {
    let mut bytes = 0i64;
    let meta = metadata_of(root)?;
    *visited += 1;
    if *visited > MAXIMUM_VISITED {
        return Err(cache_full_message());
    }
    if meta.is_file() {
        bytes += meta.len() as i64;
    }
    if meta.is_dir() {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let children = std::fs::read_dir(&dir).map_err(|_| unsafe_cache_message())?;
            for child in children.filter_map(|c| c.ok()) {
                let path = child.path();
                *visited += 1;
                if *visited > MAXIMUM_VISITED {
                    return Err(cache_full_message());
                }
                let meta = metadata_of(&path)?;
                if meta.is_file() {
                    bytes += meta.len() as i64;
                } else if meta.is_dir() {
                    stack.push(path);
                }
            }
        }
    }
    Ok(bytes)
}

fn collect_file_refs(value: &Value, out: &mut Vec<String>) {
    fn from_item(item: &Value, out: &mut Vec<String>) {
        if let Some(files) = item.get("files").and_then(Value::as_array) {
            for file in files {
                if let Some(text) = file.as_str() {
                    out.push(text.to_owned());
                }
            }
        }
    }
    if let Some(slots) = value.get("slots").and_then(Value::as_array) {
        for item in slots {
            if let Some(obj) = item.as_object() {
                from_item(&Value::Object(obj.clone()), out);
            }
        }
    }
    if let Some(history) = value.get("history").and_then(Value::as_array) {
        for snapshot in history {
            if let Some(items) = snapshot.as_array() {
                for item in items {
                    if let Some(obj) = item.as_object() {
                        from_item(&Value::Object(obj.clone()), out);
                    }
                }
            }
        }
    }
    // Smart-clipboard history entries carry `files` at the top level.
    if let Some(files) = value.get("files") {
        from_item(&Value::Object([("files".to_string(), files.clone())].into_iter().collect()), out);
    }
}

use serde_json::Value;

/// Job directories whose archives are still referenced: pocket slots/undo
/// history, smart-clipboard history and the current file clipboard. Any
/// unreadable store leaves potentially referenced jobs alone (None defers
/// all deletions).
fn protected_jobs(pocket_root: &Path, clipboard_files: Option<&[String]>) -> Option<std::collections::HashSet<String>> {
    let cache = path_key(&pocket_root.join("transfer"));
    let mut references: Vec<String> = clipboard_files.unwrap_or(&[]).to_vec();
    let store = pocket_root.join("pockets.json");
    if store.is_file() {
        let text = std::fs::read_to_string(&store).ok()?;
        if text.len() > 64 * 1024 * 1024 {
            return None;
        }
        let state: Value = serde_json::from_str(&text).ok()?;
        if state.get("version").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        collect_file_refs(&state, &mut references);
    }
    let history = pocket_root.parent()?.join("assist").join("clipboard-history.json");
    if history.is_file() {
        let text = std::fs::read_to_string(&history).ok()?;
        let state: Value = serde_json::from_str(&text).ok()?;
        if let Some(entries) = state.as_array() {
            for entry in entries {
                if let Some(obj) = entry.as_object() {
                    collect_file_refs(&Value::Object(obj.clone()), &mut references);
                }
            }
        }
    }
    let mut jobs = std::collections::HashSet::new();
    for reference in references {
        let key = path_key(Path::new(&reference));
        if key == cache {
            return None;
        }
        let prefix = format!("{cache}\\");
        if key.starts_with(&prefix) {
            if let Some(job) = key[prefix.len()..].split('\\').next() {
                if !job.is_empty() {
                    jobs.insert(job.to_owned());
                }
            }
        } else if cache.starts_with(&format!("{key}\\")) {
            // A reference to an ancestor of the cache is unknown territory.
            return None;
        }
    }
    Some(jobs)
}

struct Inspection {
    bytes: i64,
    reusable: Option<(PathBuf, Marker)>,
}

fn inspect(cache: &Path, now: i64, key: Option<&str>, clipboard_files: Option<&[String]>, limits: &Limits) -> Result<Inspection, String> {
    let mut bytes = 0i64;
    let mut visited = 0usize;
    let mut reusable: Option<(PathBuf, Marker)> = None;
    let mut read_references = false;
    let mut protected: Option<std::collections::HashSet<String>> = None;
    let entries = std::fs::read_dir(cache).map_err(|_| unsafe_cache_message())?;
    for entry in entries.filter_map(|e| e.ok()) {
        let job = entry.path();
        visited += 1;
        if visited > MAXIMUM_VISITED {
            return Err(cache_full_message());
        }
        let job_name = job.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let size = if let Some((marker, owned_bytes)) = owned_archive(&job) {
            let age = now.saturating_sub(marker.created_at);
            if age > limits.retention_days * 86_400 {
                if !read_references {
                    protected = protected_jobs(cache.parent().unwrap_or(cache), clipboard_files);
                    read_references = true;
                }
                if let Some(protected) = &protected {
                    if !protected.contains(&job_name) {
                        let _ = remove_archive(&job, &marker);
                        if !job.exists() {
                            continue;
                        }
                    }
                }
            }
            if age >= 0 && key.is_some_and(|key| marker.source_key == key) && marker.archive_signature.is_some()
                && reusable.as_ref().is_none_or(|(_, previous)| marker.created_at > previous.created_at)
            {
                reusable = Some((job.clone(), marker));
            }
            owned_bytes
        } else if job.is_file() && job_name.starts_with(LEGACY_PREFIX) && job_name.ends_with(LEGACY_SUFFIX) {
            // Pre-marker layout (single flat ZIP): expired by modification time
            // like the original Windows implementation. The current file
            // clipboard reference still protects it.
            let meta = std::fs::symlink_metadata(&job).map_err(|_| unsafe_cache_message())?;
            let age = now.saturating_sub(meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0));
            if age > limits.retention_days * 86_400 {
                if !read_references {
                    protected = protected_jobs(cache.parent().unwrap_or(cache), clipboard_files);
                    read_references = true;
                }
                if let Some(protected) = &protected {
                    let referenced = clipboard_files.unwrap_or(&[]).iter().any(|file| path_key(Path::new(file)) == job_name || path_key(Path::new(file)).ends_with(&format!("\\{job_name}")));
                    if !protected.contains(&job_name) && !referenced {
                        let _ = std::fs::remove_file(&job);
                        if !job.exists() {
                            continue;
                        }
                    }
                }
            }
            meta.len() as i64
        } else {
            unowned_bytes(&job, &mut visited)?
        };
        bytes = bytes.saturating_add(size);
    }
    Ok(Inspection { bytes, reusable })
}

/// Prepares the clipboard payload for folder references: reuses an existing
/// archive when the source tree is unchanged, otherwise packs a fresh ZIP
/// into a new job directory. Local-only compatibility preparation.
pub fn prepare(pocket_root: &Path, paths: &[PathBuf], clipboard_files: Option<&[String]>, limits: &Limits) -> Result<Prepared, String> {
    if paths.is_empty() || paths.len() > 128 || limits.maximum_entries == 0 || limits.maximum_bytes <= 0 || limits.maximum_cache_bytes <= 0 {
        return Err(limit_message());
    }
    let cache = pocket_root.join("transfer");
    std::fs::create_dir_all(pocket_root).map_err(|_| unsafe_cache_message())?;
    std::fs::create_dir_all(&cache).map_err(|_| unsafe_cache_message())?;
    let cache_canonical = cache.canonicalize().map_err(|_| unsafe_cache_message())?;
    let cache_key = path_key(&cache_canonical);
    let mut canonical_top: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for path in paths {
        let canonical = path.canonicalize().map_err(|_| unsafe_cache_message())?;
        let key = path_key(&canonical);
        // Both directions matter: do not include our output tree, and do not
        // expire a cached archive that is an input to this job.
        if key == cache_key || key.starts_with(&format!("{cache_key}\\")) {
            return Err(unsafe_cache_message());
        }
        if metadata_of(&canonical)?.is_dir() && cache_key.starts_with(&format!("{key}\\")) {
            return Err(unsafe_cache_message());
        }
        canonical_top.push(canonical);
    }
    let before = snapshot(&canonical_top, limits)?;
    let key = source_key(&canonical_top, &before.entries);
    let scan = inspect(&cache, unix_now(), Some(&key), clipboard_files, limits)?;
    if scan.bytes > limits.maximum_cache_bytes {
        return Err(cache_full_message());
    }
    if let Some((job, marker)) = scan.reusable {
        let archive = cache.join(&job.file_name().unwrap_or_default().to_string_lossy().to_string()).join(&marker.archive);
        let unchanged = snapshot(&canonical_top, limits)?;
        let archive_meta = std::fs::symlink_metadata(&archive).map_err(|_| unsafe_cache_message())?;
        if unchanged.entries != before.entries || marker.archive_signature.is_none_or(|signature| signature != Signature::of(&archive_meta)) {
            return Err(changed_message());
        }
        // Reuse restarts retention and marks the archive as shared with a
        // receiver: another caller may already have exposed these bytes.
        let mut updated = marker.clone();
        updated.created_at = unix_now();
        updated.shared = Some(true);
        let data = serde_json::to_vec(&updated).map_err(|_| unsafe_cache_message())?;
        let marker_path = job.join(MARKER_NAME);
        let existing = std::fs::symlink_metadata(&marker_path).map(|m| m.len() as i64).unwrap_or(0);
        if data.len() as i64 - existing > limits.maximum_cache_bytes.saturating_sub(scan.bytes) {
            return Err(cache_full_message());
        }
        write_marker_atomic(&marker_path, &data)?;
        return Ok(Prepared { archive, job, token: updated.token });
    }
    // Reserve the full expanded size plus ZIP metadata overhead; the actual
    // compressed size is checked again before publishing the result.
    let reservation = before.bytes.saturating_add((before.entries.len() as i64).saturating_mul(2048)).saturating_add(65536);
    if reservation > limits.maximum_cache_bytes.saturating_sub(scan.bytes) {
        return Err(cache_full_message());
    }
    let token = uuid_v4();
    let job = cache.join(format!("{LEGACY_PREFIX}{token}"));
    std::fs::create_dir(&job).map_err(|_| unsafe_cache_message())?;
    let archive_path = job.join(format!("{LEGACY_PREFIX}{token}{LEGACY_SUFFIX}"));
    let packed = (|| -> Result<(), String> {
        let data = zip::build_zip(&canonical_top)?;
        let size = data.len() as i64;
        if size > limits.maximum_cache_bytes.saturating_sub(scan.bytes) {
            return Err(cache_full_message());
        }
        std::fs::write(&archive_path, data).map_err(|_| unsafe_cache_message())?;
        // A same-size edit must not silently reuse the stale archive later.
        let after = snapshot(&canonical_top, limits)?;
        if after.entries != before.entries {
            return Err(changed_message());
        }
        let marker = Marker {
            version: 1,
            token: token.clone(),
            created_at: unix_now(),
            archive: archive_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            source_key: key,
            archive_signature: Some(Signature::of(&std::fs::symlink_metadata(&archive_path).map_err(|_| unsafe_cache_message())?)),
            shared: None,
        };
        let data = serde_json::to_vec(&marker).map_err(|_| unsafe_cache_message())?;
        if data.len() as i64 > limits.maximum_cache_bytes.saturating_sub(scan.bytes.saturating_add(size)) {
            return Err(cache_full_message());
        }
        write_marker_atomic(&job.join(MARKER_NAME), &data)
    })();
    if let Err(message) = packed {
        let _ = std::fs::remove_dir_all(&job);
        return Err(message);
    }
    Ok(Prepared { archive: archive_path, job, token })
}

fn write_marker_atomic(target: &Path, data: &[u8]) -> Result<(), String> {
    let temp = target.with_extension("tmp");
    std::fs::write(&temp, data).map_err(|_| unsafe_cache_message())?;
    std::fs::rename(&temp, target).map_err(|_| unsafe_cache_message())
}

/// Opening Lab or waking it can expire transfers even when the user never
/// makes another ZIP. Returns the total cache bytes, or None when the cache
/// could not be inspected. Never creates the cache directory.
pub fn maintain(pocket_root: &Path, clipboard_files: Option<&[String]>) -> Option<i64> {
    let cache = pocket_root.join("transfer");
    let Ok(entries) = std::fs::read_dir(&cache) else {
        return Some(0);
    };
    if entries.count() == 0 {
        return Some(0);
    }
    let limits = Limits::default();
    match inspect(&cache, unix_now(), None, clipboard_files, &limits) {
        Ok(result) => Some(result.bytes),
        Err(_) => None,
    }
}

/// Only before the result has been exposed to another app. Successful pastes
/// retain their archive for seven days because receivers read later.
pub fn discard(job: &Path, token: &str) {
    let Some((marker, _)) = owned_archive(job) else { return };
    if marker.token != token || marker.shared == Some(true) {
        return;
    }
    let _ = remove_archive(job, &marker);
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let root = std::env::temp_dir().join(format!("pocket-transfer-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Scratch(root)
        }
        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn rewind_marker(prepared: &Prepared, seconds: i64) {
        let marker_path = prepared.job.join(MARKER_NAME);
        let mut marker: Marker = serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        marker.created_at -= seconds;
        fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();
    }

    fn prepare_default(root: &Path, paths: &[PathBuf], now_off: i64) -> Prepared {
        match prepare(root, paths, None, &Limits::default()) {
            Ok(prepared) => {
                // Rewind the marker for deterministic expiry tests.
                if now_off != 0 {
                    rewind_marker(&prepared, now_off);
                }
                prepared
            }
            Err(message) => panic!("prepare failed: {message}"),
        }
    }

    #[test]
    fn mixed_selection_becomes_one_zip_inside_cache() {
        let scratch = Scratch::new("mixed");
        let root = scratch.path();
        let source = root.join("资料");
        write_file(&source.join("nested/测试.txt"), b"content");
        let other = root.join("extra.txt");
        write_file(&other, b"extra");
        let prepared = prepare_default(&root, &[source.clone(), other.clone()], 0);
        assert!(prepared.archive.to_string_lossy().contains("transfer"), "archive stays in the transfer cache");
        assert_eq!(prepared.archive.extension().and_then(|e| e.to_str()), Some("zip"));
        // Original folder remains exact, no generated artifacts added.
        assert_eq!(fs::read(source.join("nested/测试.txt")).unwrap(), b"content");
        let job_contents: Vec<String> = fs::read_dir(&prepared.job).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(job_contents.len(), 2, "job holds only the marker and the archive");
    }

    #[test]
    fn unchanged_source_reuses_archive_and_restarts_retention() {
        let scratch = Scratch::new("reuse");
        let root = scratch.path();
        let source = root.join("folder");
        write_file(&source.join("a.txt"), b"same");
        let first = prepare_default(&root, &[source.clone()], 0);
        let again = prepare_default(&root, &[source.clone()], 0);
        assert_eq!(first.archive, again.archive, "unchanged folder reused without repacking");
        assert_eq!(fs::read_dir(root.join("transfer")).unwrap().count(), 1, "no second job directory");
        let marker: Marker = serde_json::from_slice(&fs::read(first.job.join(MARKER_NAME)).unwrap()).unwrap();
        assert_eq!(marker.shared, Some(true), "reuse marks the archive as shared");
    }

    #[test]
    fn same_size_edit_creates_new_zip_and_preserves_receiver_bytes() {
        let scratch = Scratch::new("edit");
        let root = scratch.path();
        let source = root.join("folder");
        write_file(&source.join("a.txt"), b"v0001");
        let first = prepare_default(&root, &[source.clone()], 0);
        fs::write(source.join("a.txt"), b"v0002").unwrap();
        let changed = prepare_default(&root, &[source.clone()], 0);
        assert_ne!(first.archive, changed.archive);
        assert!(first.archive.exists(), "the receiver's old bytes are preserved");
        assert!(!fs::read(changed.archive).unwrap().is_empty());
    }

    #[test]
    fn discard_removes_only_own_unpublished_result() {
        let scratch = Scratch::new("discard");
        let root = scratch.path();
        let one = root.join("one");
        let two = root.join("two");
        write_file(&one.join("a.txt"), b"a");
        write_file(&two.join("b.txt"), b"b");
        let first = prepare_default(&root, &[one], 0);
        let second = prepare_default(&root, &[two.clone()], 0);
        assert_ne!(first.archive, second.archive);
        discard(&first.job, &first.token);
        assert!(!first.archive.exists(), "discard removes its own unpublished result");
        assert!(second.archive.exists(), "other archives are untouched");
        // A shared (reused) archive is never discarded.
        let reused = prepare_default(&root, &[two], 0);
        assert_eq!(reused.archive, second.archive);
        discard(&reused.job, &reused.token);
        assert!(second.archive.exists(), "shared archive survives discard");
    }

    #[test]
    fn expiry_removes_old_owned_but_preserves_references_and_unknowns() {
        let scratch = Scratch::new("expiry");
        let root = scratch.path();
        // Owned old → deleted; fresh → kept; unowned junk → kept; edited owned → kept.
        let old_source = root.join("old");
        write_file(&old_source.join("a.txt"), b"a");
        let old = prepare_default(&root, &[old_source], 8 * 86_400);
        let fresh_source = root.join("fresh");
        write_file(&fresh_source.join("b.txt"), b"b");
        let fresh = prepare_default(&root, &[fresh_source], 0);
        let junk = root.join("transfer").join("pocket-not-ours");
        write_file(&junk.join("unknown.txt"), b"user data");
        let edited_source = root.join("edited");
        write_file(&edited_source.join("c.txt"), b"c");
        let edited = prepare_default(&root, &[edited_source], 8 * 86_400);
        write_file(&edited.job.join("user-added.txt"), b"user edit");
        let bytes = maintain(&root, None).unwrap();
        assert!(!old.archive.exists(), "owned archive expires after seven days");
        assert!(fresh.archive.exists(), "newly exposed archive stays available");
        assert!(fs::read(junk.join("unknown.txt")).is_ok(), "unowned cache contents never cleaned");
        assert!(edited.archive.exists() && edited.job.join("user-added.txt").exists(), "modified owned folder is not automatically removed");
        assert!(bytes > 0);
    }

    #[test]
    fn pocket_and_clipboard_references_defer_expiration() {
        let scratch = Scratch::new("refs");
        let root = scratch.path();
        // Production layout: <data>/keyboard-pocket with assist/ next to it.
        let pocket = root.join("keyboard-pocket");
        let assist = root.join("assist");
        let source = root.join("referenced");
        write_file(&source.join("keep.txt"), b"keep");
        let old = prepare_default(&pocket, &[source], 0);
        let unreferenced_source = root.join("orphan");
        write_file(&unreferenced_source.join("gone.txt"), b"gone");
        let orphan = prepare_default(&pocket, &[unreferenced_source], 0);
        // Rewind both markers only after every prepare: an interim inspect
        // without references would already expire the old job.
        rewind_marker(&old, 8 * 86_400);
        rewind_marker(&orphan, 8 * 86_400);
        // Slot reference through pockets.json.
        let item = serde_json::json!({
            "id": "ref", "kind": "files", "title": "r", "createdAt": "2026-01-01",
            "files": [old.archive.to_string_lossy()]
        });
        let state = serde_json::json!({"version": 1, "slots": [null, item, null, null, null, null, null, null, null], "history": []});
        fs::write(pocket.join("pockets.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        let bytes = maintain(&pocket, None).unwrap();
        assert!(old.archive.exists(), "pocket slot reference survives expiry");
        assert!(!orphan.archive.exists(), "unused ZIP expires without another transfer");
        assert!(bytes > 0);
        // Smart-clipboard history reference (assist/clipboard-history.json).
        let history = serde_json::json!([{"id": "h", "kind": "files", "text": "", "app": "app.exe", "at": 0, "pinned": false, "files": [old.archive.to_string_lossy()]}]);
        fs::create_dir_all(&assist).unwrap();
        fs::write(assist.join("clipboard-history.json"), serde_json::to_vec(&history).unwrap()).unwrap();
        let state = serde_json::json!({"version": 1, "slots": [null,null,null,null,null,null,null,null,null], "history": []});
        fs::write(pocket.join("pockets.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        let bytes = maintain(&pocket, None).unwrap();
        assert!(old.archive.exists(), "smart-clipboard file reference survives expiry");
        assert!(bytes > 0);
        // Current file clipboard reference passed by the caller.
        fs::remove_file(assist.join("clipboard-history.json")).unwrap();
        let bytes = maintain(&pocket, Some(&[old.archive.to_string_lossy().to_string()])).unwrap();
        assert!(old.archive.exists(), "current file clipboard reference survives expiry");
        assert!(bytes > 0);
    }

    #[test]
    fn sources_inside_cache_are_rejected() {
        let scratch = Scratch::new("unsafe");
        let root = scratch.path();
        // Production layout: <data>/keyboard-pocket with the cache inside.
        let pocket = root.join("keyboard-pocket");
        let source = root.join("folder");
        write_file(&source.join("a.txt"), b"a");
        let first = prepare_default(&pocket, &[source], 0);
        // Including our own output tree is rejected.
        let result = prepare(&pocket, &[first.job.clone()], None, &Limits::default());
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), unsafe_cache_message());
        // A source folder that contains the cache is equally unsafe; the
        // containment check runs before any directory walk.
        let result = prepare(&pocket, &[root], None, &Limits::default());
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), unsafe_cache_message());
        assert!(first.archive.exists(), "rejected overlapping input archive remains intact");
    }

    #[test]
    fn cache_full_and_entry_limits_report_clear_errors() {
        let scratch = Scratch::new("limits");
        let root = scratch.path();
        let source = root.join("folder");
        write_file(&source.join("a.txt"), b"payload");
        let tiny = Limits { maximum_cache_bytes: 1024, ..Limits::default() };
        let result = prepare(&root, &[source.clone()], None, &tiny);
        assert!(result.is_err(), "reservation over the budget is rejected");
        assert_eq!(result.unwrap_err(), cache_full_message());
        let narrow = Limits { maximum_entries: 1, ..Limits::default() };
        let multi = root.join("multi");
        write_file(&multi.join("x.txt"), b"x");
        write_file(&multi.join("y.txt"), b"y");
        let result = prepare(&root, &[multi], None, &narrow);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), limit_message());
    }

    #[test]
    fn maintain_on_new_install_reports_zero_without_creating_cache() {
        let scratch = Scratch::new("clean");
        let root = scratch.path();
        let bytes = maintain(&root, None).unwrap();
        assert_eq!(bytes, 0);
        assert!(!root.join("transfer").exists(), "a new installation creates no transfer cache during maintenance");
    }

    #[test]
    fn legacy_flat_zips_expire_like_original_layout() {
        let scratch = Scratch::new("legacy");
        let root = scratch.path();
        let cache = root.join("transfer");
        fs::create_dir_all(&cache).unwrap();
        let old = cache.join("pocket-legacy-old.zip");
        write_file(&old, b"old bytes");
        let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 86_400);
        let file = fs::File::options().write(true).open(&old).unwrap();
        file.set_modified(stale).unwrap();
        drop(file);
        let fresh = cache.join("pocket-legacy-fresh.zip");
        write_file(&fresh, b"fresh bytes");
        let bytes = maintain(&root, None).unwrap();
        assert!(!old.exists(), "legacy ZIP expires after seven days");
        assert!(fresh.exists(), "fresh legacy ZIP stays available");
        assert!(bytes > 0);
        // A ZIP currently in the clipboard is protected even when stale.
        write_file(&old, b"old bytes");
        let file = fs::File::options().write(true).open(&old).unwrap();
        file.set_modified(stale).unwrap();
        drop(file);
        let bytes = maintain(&root, Some(&[old.to_string_lossy().to_string()])).unwrap();
        assert!(old.exists(), "current clipboard reference protects a stale legacy ZIP");
        assert!(bytes > 0);
    }
}
