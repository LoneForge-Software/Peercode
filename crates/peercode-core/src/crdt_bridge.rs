//! File ↔ CRDT bridge (spec §6).
//!
//! Guarantees that the file on disk and the in-memory Y.Text remain strictly
//! equal:
//!
//! - **CRDT → Disk**: after each CRDT update is applied, files whose content
//!   changed are marked "dirty"; a debounced flush of 200 ms writes the
//!   content (hash skipped if unchanged) via a temporary file + `rename`
//!   (atomic write, spec §6.1).
//! - **Disk → CRDT**: a watcher (notify) detects external modifications; if
//!   the hash differs from the last hash written by the application, the
//!   content is reapplied to the Y.Text with the origin `"disk"` —
//!   transactions of disk origin are ignored on write, which breaks the
//!   loop (spec §6.1).
//!
//! yrs 0.28 API: `Transact` (doc.transact/transact_mut), `ReadTxn`
//! (encode_state_as_update_v1, state_vector), `Decode`/`Encode`
//! (binary v1 updates), `Map`/`Text`/`GetString`, `MapPrelim`/`TextPrelim`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use sha2::{Digest, Sha256};
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{
    GetString, In, Map, MapPrelim, MapRef, Origin, ReadTxn, StateVector, Text, TextPrelim, TextRef,
    Transact, Update,
};

use crate::error::{CoreError, Result};
use crate::{DEBOUNCE_MS, FILES_MAP, ORIGIN_DISK};

/// Project document: a Y.Doc with a root Y.Map `"files"` where each
/// entry is identified by a stable UUID v7 (independent of the path, to
/// support renames, spec §4.1).
///
/// IMPORTANT: the root `MapRef` is obtained **only once** at
/// construction (`get_or_insert_map` opens an internal write
/// transaction) — never while a read transaction is active,
/// otherwise deadlock (see the zz_yrs_repro tests).
pub struct ProjectDoc {
    doc: Doc_,
    files: MapRef,
}

// Alias to keep the code readable (yrs::Doc).
type Doc_ = yrs::Doc;

/// Empty state vector (used to encode the full state of the document).
fn empty_state_vector() -> StateVector {
    StateVector::new(std::collections::HashMap::with_hasher(
        std::hash::BuildHasherDefault::default(),
    ))
}

impl ProjectDoc {
    pub fn new() -> Self {
        let doc = Doc_::new();
        let files = doc.get_or_insert_map(FILES_MAP);
        Self { doc, files }
    }

    /// Reloads a project from a Yjs snapshot (session resume).
    pub fn from_state(state: &[u8]) -> Result<Self> {
        let doc = Doc_::new();
        {
            let mut txn = doc.transact_mut();
            let update =
                Update::decode_v1(state).map_err(|e| CoreError::Yrs(format!("decode: {e}")))?;
            txn.apply_update(update)
                .map_err(|e| CoreError::Yrs(format!("apply: {e}")))?;
        }
        let files = doc.get_or_insert_map(FILES_MAP);
        Ok(Self { doc, files })
    }

    pub fn doc(&self) -> &Doc_ {
        &self.doc
    }

    /// Applies a binary (v1) Yjs update to the document.
    pub fn apply_update(&self, update: &[u8]) -> Result<()> {
        let mut txn = self.doc.transact_mut();
        let update =
            Update::decode_v1(update).map_err(|e| CoreError::Yrs(format!("decode: {e}")))?;
        txn.apply_update(update)
            .map_err(|e| CoreError::Yrs(format!("apply: {e}")))?;
        Ok(())
    }

    /// Full snapshot (Yjs state v1).
    pub fn full_state(&self) -> Vec<u8> {
        let txn = self.doc.transact();
        txn.encode_state_as_update_v1(&empty_state_vector())
    }

    /// Compact `Map<clientID, clock>` state vector (spec §5.3).
    pub fn state_vector(&self) -> Vec<u8> {
        let txn = self.doc.transact();
        txn.state_vector().encode_v1()
    }

    /// Missing delta relative to the state vector of a peer (SyncStep2).
    pub fn diff_from(&self, state_vector: &[u8]) -> Result<Vec<u8>> {
        let sv = StateVector::decode_v1(state_vector)
            .map_err(|e| CoreError::Yrs(format!("state vector: {e}")))?;
        let txn = self.doc.transact();
        Ok(txn.encode_diff_v1(&sv))
    }

    /// Root Y.Map of the files (light clone of the MapRef held at
    /// construction — NEVER creates an internal transaction).
    pub fn files_map(&self) -> MapRef {
        self.files.clone()
    }

    /// Creates a file: generates the UUID v7 (never changed afterwards, even
    /// when renamed) and the empty Y.Text. Returns the UUID.
    pub fn add_file(&self, name: &str, now_ms: u64) -> Result<String> {
        let id = uuid::Uuid::now_v7().to_string();
        let files = self.files_map();
        let mut txn = self.doc.transact_mut();
        // Nested entry: { name, content: Y.Text, createdAt, updatedAt }
        let inner: MapRef = files.insert(&mut txn, id.as_str(), MapPrelim::default());
        inner.insert(&mut txn, "name", In::from(name));
        inner.insert(&mut txn, "content", TextPrelim::new(""));
        inner.insert(&mut txn, "createdAt", In::from(now_ms as f64));
        inner.insert(&mut txn, "updatedAt", In::from(now_ms as f64));
        Ok(id)
    }

    /// List of files: `[(uuid, name)]`.
    pub fn list_files(&self) -> Vec<(String, String)> {
        let txn = self.doc.transact();
        let files = self.files_map();
        files
            .iter(&txn)
            .filter_map(|(key, value)| {
                let name = self.entry_name(&txn, &value)?;
                Some((key.to_string(), name))
            })
            .collect()
    }

    /// Name of an entry of the files Y.Map.
    fn entry_name(&self, txn: &yrs::Transaction, value: &yrs::Out) -> Option<String> {
        let inner = match value {
            yrs::Out::YMap(inner) => inner.clone(),
            _ => return None,
        };
        let name = inner.get(txn, "name")?;
        match name {
            yrs::Out::Any(any) => Some(any.to_string()),
            _ => None,
        }
    }

    /// Renames a file (the UUID stays stable, spec §4.1).
    pub fn rename_file(&self, file_id: &str, new_name: &str, now_ms: u64) -> Result<()> {
        let inner = self.file_entry(file_id)?;
        let mut txn = self.doc.transact_mut();
        inner.insert(&mut txn, "name", In::from(new_name));
        inner.insert(&mut txn, "updatedAt", In::from(now_ms as f64));
        Ok(())
    }

    /// Deletes a file from the document.
    pub fn delete_file(&self, file_id: &str) -> Result<()> {
        let files = self.files_map();
        let mut txn = self.doc.transact_mut();
        files.remove(&mut txn, file_id);
        Ok(())
    }

    /// Returns the Y.Text of a file.
    pub fn text_of(&self, file_id: &str) -> Result<TextRef> {
        let inner = self.file_entry(file_id)?;
        let txn = self.doc.transact();
        let text = match inner.get(&txn, "content") {
            Some(yrs::Out::YText(text)) => text,
            _ => return Err(CoreError::FileNotFound(file_id.to_string())),
        };
        Ok(text)
    }

    /// Textual content of a file.
    pub fn content_of(&self, file_id: &str) -> Result<String> {
        let text = self.text_of(file_id)?;
        let txn = self.doc.transact();
        Ok(text.get_string(&txn))
    }

    /// Entry (nested Y.Map) of a file.
    fn file_entry(&self, file_id: &str) -> Result<MapRef> {
        let txn = self.doc.transact();
        match self.files_map().get(&txn, file_id) {
            Some(yrs::Out::YMap(inner)) => Ok(inner.clone()),
            _ => Err(CoreError::FileNotFound(file_id.to_string())),
        }
    }
}

impl Default for ProjectDoc {
    fn default() -> Self {
        Self::new()
    }
}

/// State of a file tracked by the bridge.
struct FileEntry {
    /// Relative path from the project root.
    rel_path: PathBuf,
    /// Last hash written to disk (by us) or seen at the last change.
    last_written_hash: [u8; 32],
    /// Instant when the CRDT content diverged from disk (200 ms debounce).
    dirty_since: Option<Instant>,
}

/// Full bridge: project document + disk tree + loop-prevention watcher.
pub struct CrdtBridge {
    project: ProjectDoc,
    root_path: PathBuf,
    /// file_id (UUID v7) → tracking state.
    entries: HashMap<String, FileEntry>,
    /// file_id → disk path, for the reverse resolution of the watcher.
    watcher: Option<(RecommendedWatcher, mpsc::Receiver<notify::Event>)>,
    /// Window during which a disk event is considered caused by our own
    /// write (spec §6.1 "Filtering").
    last_self_write: HashMap<PathBuf, Instant>,
    /// Channel of v1-encoded Yjs updates produced by ANY local transaction
    /// (remote edit applied, disk change) — consumed by the upper layers
    /// (gossip, frontend IPC). The sender is held by the update observer of
    /// the Doc.
    update_rx: Option<mpsc::Receiver<Vec<u8>>>,
}

impl CrdtBridge {
    /// Opens a project: imports the existing tree into the Y.Doc with the
    /// origin `"disk"` (initial import, never automatically rewritten).
    pub fn open_project(root_path: &Path, now_ms: u64) -> Result<Self> {
        let project = ProjectDoc::new();
        let entries = HashMap::new();
        let (update_tx, update_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4096);
        let sink = update_tx.clone();
        // Any transaction that modifies the doc produces a v1-encoded update
        // in the channel, for IPC/gossip propagation.
        let _ = project
            .doc()
            .observe_update_v1("bridge", move |_txn, event| {
                let _ = sink.send(event.update.clone());
            });
        let _keep_alive = update_tx;
        let mut bridge = Self {
            project,
            root_path: root_path.to_path_buf(),
            entries,
            watcher: None,
            last_self_write: HashMap::new(),
            update_rx: Some(update_rx),
        };
        for rel in collect_source_files(root_path)? {
            let abs = root_path.join(&rel);
            let content = std::fs::read_to_string(&abs)?;
            let name = rel
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| CoreError::Internal("invalid file name".into()))?
                .to_string();
            let id = bridge.project.add_file(&name, now_ms)?;
            // Initial import: disk origin, no UI/network propagation.
            {
                let text = bridge.project.text_of(&id)?;
                let mut txn = bridge
                    .project
                    .doc()
                    .transact_mut_with(Origin::from(ORIGIN_DISK));
                text.insert(&mut txn, 0, content.as_str());
            }
            bridge.entries.insert(
                id,
                FileEntry {
                    rel_path: rel,
                    last_written_hash: sha256(content.as_bytes()),
                    dirty_since: None,
                },
            );
        }
        Ok(bridge)
    }

    pub fn project(&self) -> &ProjectDoc {
        &self.project
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// Creates a CRDT file + its corresponding disk file.
    pub fn create_file(&mut self, name: &str, rel_path: &Path, now_ms: u64) -> Result<String> {
        let id = self.project.add_file(name, now_ms)?;
        let abs = self.root_path.join(rel_path);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&abs, b"")?;
        self.entries.insert(
            id.clone(),
            FileEntry {
                rel_path: rel_path.to_path_buf(),
                last_written_hash: sha256(b""),
                dirty_since: None,
            },
        );
        Ok(id)
    }

    /// Renames a file: the UUID stays stable (spec §4.1); the CRDT name and
    /// the disk file are renamed together (the CRDT broadcast propagates
    /// the rename to peers).
    pub fn rename_file_disk(&mut self, file_id: &str, new_name: &str, now_ms: u64) -> Result<()> {
        let Some(entry) = self.entries.get(file_id) else {
            return Err(CoreError::FileNotFound(file_id.to_string()));
        };
        let old_abs = self.root_path.join(&entry.rel_path);
        let new_rel = entry.rel_path.with_file_name(new_name);
        let new_abs = self.root_path.join(&new_rel);
        if old_abs.exists() {
            std::fs::rename(&old_abs, &new_abs)?;
            // The watcher sees the rename: filter out the write window.
            self.last_self_write.insert(new_abs.clone(), Instant::now());
        }
        let entry = self.entries.get_mut(file_id).expect("entry verified");
        entry.rel_path = new_rel;
        self.project.rename_file(file_id, new_name, now_ms)
    }

    /// Deletes a file: CRDT entry + disk file.
    pub fn delete_file_disk(&mut self, file_id: &str) -> Result<()> {
        let Some(entry) = self.entries.remove(file_id) else {
            return Err(CoreError::FileNotFound(file_id.to_string()));
        };
        let abs = self.root_path.join(&entry.rel_path);
        if abs.exists() {
            std::fs::remove_file(&abs)?;
        }
        self.project.delete_file(file_id)
    }

    /// Applies a received CRDT update (frontend IPC or network) then marks
    /// the affected files as "dirty". Updates of disk origin are never
    /// marked (loop prevention, spec §6.1).
    pub fn apply_remote_update(&mut self, update: &[u8], origin: &str) -> Result<()> {
        if origin == ORIGIN_DISK {
            return Ok(());
        }
        let before = self.snapshot_hashes();
        self.project.apply_update(update)?;
        for (id, old_hash) in before {
            let new_hash = match self.project.content_of(&id) {
                Ok(c) => sha256(c.as_bytes()),
                Err(_) => continue,
            };
            if old_hash != new_hash {
                if let Some(entry) = self.entries.get_mut(&id) {
                    entry.dirty_since = Some(Instant::now());
                }
            }
        }
        Ok(())
    }

    /// Content hashes of all tracked files.
    fn snapshot_hashes(&self) -> Vec<(String, [u8; 32])> {
        self.entries
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|id| {
                self.project
                    .content_of(&id)
                    .ok()
                    .map(|c| (id, sha256(c.as_bytes())))
            })
            .collect()
    }

    /// Atomic write: temp file + rename (spec §6.1).
    pub fn flush_to_disk(&mut self, file_id: &str) -> Result<()> {
        let content = self.project.content_of(file_id)?;
        let hash = sha256(content.as_bytes());
        let Some(entry) = self.entries.get_mut(file_id) else {
            return Err(CoreError::FileNotFound(file_id.to_string()));
        };
        if hash == entry.last_written_hash {
            entry.dirty_since = None;
            return Ok(()); // nothing to do
        }
        let abs = self.root_path.join(&entry.rel_path);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = abs.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, content.as_bytes())?;
        std::fs::rename(&tmp, &abs)?;
        entry.last_written_hash = hash;
        entry.dirty_since = None;
        self.last_self_write.insert(abs, Instant::now());
        Ok(())
    }

    /// Debounced flush: writes the dirty files whose 200 ms debounce has
    /// elapsed. Returns the number of files written.
    pub fn flush_if_due(&mut self) -> Result<usize> {
        let due: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                e.dirty_since
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(DEBOUNCE_MS))
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut written = 0;
        for id in due {
            self.flush_to_disk(&id)?;
            written += 1;
        }
        Ok(written)
    }

    /// Starts the notify watcher on the project root (recursive).
    pub fn start_watcher(&mut self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                let _ = tx.send(event);
            }
        })
        .map_err(|e| CoreError::Internal(format!("watcher: {e}")))?;
        watcher
            .watch(&self.root_path, RecursiveMode::Recursive)
            .map_err(|e| CoreError::Internal(format!("watch: {e}")))?;
        self.watcher = Some((watcher, rx));
        Ok(())
    }

    /// Processes the accumulated disk events: compares the hash with
    /// `last_written_hash` and applies to the Y.Text with the origin `"disk"`
    /// if the file actually changed (spec §6.1 "Disk → CRDT").
    pub fn poll_disk_events(&mut self) -> Result<Vec<String>> {
        let mut changed = Vec::new();
        let Some((_, rx)) = &self.watcher else {
            return Ok(changed);
        };
        let events: Vec<notify::Event> = rx.try_iter().collect();
        for event in events {
            for path in event.paths {
                if let Some(file_id) = self.resolve_path(&path) {
                    let abs = self.root_path.join(self.entries[&file_id].rel_path.clone());
                    // Filtering: event caused by our own write.
                    if self
                        .last_self_write
                        .get(&abs)
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
                    {
                        continue;
                    }
                    let new_content = match std::fs::read_to_string(&abs) {
                        Ok(c) => c,
                        Err(_) => continue, // binary or deleted
                    };
                    let hash = sha256(new_content.as_bytes());
                    if hash == self.entries[&file_id].last_written_hash {
                        continue; // we are the ones who wrote it
                    }
                    self.apply_disk_content(&file_id, &new_content)?;
                    changed.push(file_id);
                }
            }
        }
        Ok(changed)
    }

    /// Replaces the content of the Y.Text with the origin `"disk"`
    /// (loop-prevention marker: these transactions never re-trigger the
    /// write).
    fn apply_disk_content(&mut self, file_id: &str, content: &str) -> Result<()> {
        let hash = sha256(content.as_bytes());
        let text = self.project.text_of(file_id)?;
        let mut txn = self
            .project
            .doc()
            .transact_mut_with(Origin::from(ORIGIN_DISK));
        let len = text.get_string(&txn).len() as u32; // OffsetKind::Bytes
        text.remove_range(&mut txn, 0, len);
        text.insert(&mut txn, 0, content);
        if let Some(entry) = self.entries.get_mut(file_id) {
            entry.last_written_hash = hash;
            entry.dirty_since = None;
        }
        Ok(())
    }

    /// Resolves a disk path to a tracked file_id.
    fn resolve_path(&self, path: &Path) -> Option<String> {
        let canonical = path.canonicalize().ok()?;
        self.entries
            .iter()
            .find(|(_, e)| {
                self.root_path
                    .join(&e.rel_path)
                    .canonicalize()
                    .ok()
                    .as_deref()
                    == Some(&*canonical)
            })
            .map(|(id, _)| id.clone())
    }

    /// Flushes all files whose debounce has elapsed then processes the disk
    /// events. To be called periodically (dedicated loop, spec §6).
    pub fn tick(&mut self) -> Result<(usize, Vec<String>)> {
        let written = self.flush_if_due()?;
        let external = self.poll_disk_events()?;
        Ok((written, external))
    }

    /// Flushes and returns all Yjs updates accumulated since the last call
    /// (to be drained periodically, then broadcast via gossip/IPC).
    pub fn drain_updates(&mut self) -> Vec<Vec<u8>> {
        match self.update_rx.as_ref() {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        }
    }

    /// SHA-256 of a buffer.
    pub fn sha256(data: &[u8]) -> [u8; 32] {
        sha256(data)
    }
}

/// SHA-256 of a buffer.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Recursively collects the source files (UTF-8) of a project, ignoring
/// `.git`, hidden directories and temporary files.
fn collect_source_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::from("")];
    while let Some(rel) = stack.pop() {
        let abs = root.join(&rel);
        for entry in std::fs::read_dir(&abs)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let child = if rel.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel.join(&name)
            };
            if path.is_dir() {
                if name.starts_with('.') || name == "node_modules" || name == "target" {
                    continue;
                }
                stack.push(child);
            } else if !name.starts_with('.') && !name.ends_with(".tmp") {
                if std::fs::read(&path)
                    .map(|b| std::str::from_utf8(&b).is_ok())
                    .unwrap_or(false)
                {
                    out.push(child);
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ORIGIN_LOCAL_UI;
    use std::time::Duration;

    /// REPRO/REGRESSION: write then read back on a bare yrs Doc, with the
    /// update_v1 observer of the bridge (bounded channel).
    #[test]
    fn yrs_write_then_read() {
        let doc = yrs::Doc::new();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4096);
        let sink = tx.clone();
        let _ = doc.observe_update_v1("bridge", move |_txn, event| {
            let _ = sink.send(event.update.clone());
        });
        let _keep = tx;
        let text = doc.get_or_insert_text("t");
        {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, "abc");
        }
        assert_eq!(rx.try_iter().count(), 1);
        let txn = doc.transact();
        assert_eq!(text.get_string(&txn), "abc");
    }

    /// REPRO/REGRESSION (historical deadlock): nested type
    /// (Map > Text), removal of the entry then read back — the old code
    /// called `get_or_insert_map` during a read transaction and
    /// deadlocked; the MapRef is now held at construction.
    #[test]
    fn yrs_nested_remove_then_read() {
        let doc = yrs::Doc::new();
        let files = doc.get_or_insert_map("files");
        let mut txn = doc.transact_mut();
        let inner: MapRef = files.insert(&mut txn, "id1", MapPrelim::default());
        inner.insert(&mut txn, "name", In::from("trash.txt"));
        inner.insert(&mut txn, "content", TextPrelim::new(""));
        drop(txn);
        let mut txn = doc.transact_mut();
        files.remove(&mut txn, "id1");
        drop(txn);
        let txn = doc.transact();
        assert_eq!(files.iter(&txn).count(), 0);
    }

    /// Inserts text with a given origin (yrs 0.28 form: the method
    /// returns the pre-originated transaction).
    fn insert_text(bridge: &CrdtBridge, text: &TextRef, origin: &str, content: &str) {
        let mut txn = bridge
            .project()
            .doc()
            .transact_mut_with(Origin::from(origin));
        text.insert(&mut txn, 0, content);
    }

    fn temp_project() -> (tempfile::TempDir, CrdtBridge) {
        let dir = tempfile::tempdir().expect("temporary directory");
        let bridge = CrdtBridge::open_project(dir.path(), 0).expect("project open");
        (dir, bridge)
    }

    fn flush_all(bridge: &mut CrdtBridge, file_id: &str) {
        // Bypasses the debounce: marks dirty then simulates time elapsing
        // by calling flush_to_disk directly.
        bridge.flush_to_disk(file_id).expect("flush");
    }

    #[test]
    fn initial_import_and_read() {
        let (dir, mut bridge) = temp_project();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.path().join("notes.md"), "# Notes ü").unwrap();
        // Reopening: both files must be imported.
        drop(bridge);
        let bridge = CrdtBridge::open_project(dir.path(), 0).unwrap();
        let files = bridge.project().list_files();
        assert_eq!(files.len(), 2, "imported files: {files:?}");
        let names: Vec<String> = files.into_iter().map(|(_, n)| n).collect();
        assert!(names.contains(&"main.rs".to_string()));
        assert!(names.contains(&"notes.md".to_string()));
    }

    #[test]
    fn crdt_edit_propagates_to_disk() {
        let (_dir, mut bridge) = temp_project();
        let id = bridge
            .create_file("new.rs", Path::new("src/new.rs"), 0)
            .expect("creation");
        let text = bridge.project().text_of(&id).unwrap();
        insert_text(&bridge, &text, ORIGIN_LOCAL_UI, "hello PeerCode");
        flush_all(&mut bridge, &id);
        let abs = bridge.root_path().join("src/new.rs");
        let on_disk = std::fs::read_to_string(&abs).expect("disk read");
        assert_eq!(on_disk, "hello PeerCode");
    }

    #[test]
    fn disk_edit_propagates_to_crdt_without_loop() {
        let (dir, mut bridge) = temp_project();
        let id = bridge
            .create_file("ext.txt", Path::new("ext.txt"), 0)
            .expect("creation");
        bridge.start_watcher().expect("watcher");
        // EXTERNAL write (not through the bridge) → different hash.
        std::fs::write(dir.path().join("ext.txt"), "modified externally").unwrap();
        // The watcher may take a few ms to detect.
        let mut changed = Vec::new();
        for _ in 0..50 {
            changed = bridge.poll_disk_events().unwrap();
            if !changed.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(changed, vec![id.clone()], "external change detected");
        let content = bridge.project().content_of(&id).unwrap();
        assert_eq!(content, "modified externally");
        // Loop prevention: re-polling must produce nothing.
        assert!(bridge.poll_disk_events().unwrap().is_empty());
    }

    #[test]
    fn own_writes_do_not_loop() {
        let (_dir, mut bridge) = temp_project();
        let id = bridge.create_file("a.txt", Path::new("a.txt"), 0).unwrap();
        let text = bridge.project().text_of(&id).unwrap();
        insert_text(&bridge, &text, ORIGIN_LOCAL_UI, "written by the bridge");
        bridge.flush_to_disk(&id).unwrap();
        bridge.start_watcher().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            bridge.poll_disk_events().unwrap().is_empty(),
            "our writes must not reappear as external changes"
        );
    }

    #[test]
    fn rename_keeps_uuid_and_disk_file() {
        let (_dir, mut bridge) = temp_project();
        let id = bridge
            .create_file("old.txt", Path::new("old.txt"), 0)
            .unwrap();
        bridge.rename_file_disk(&id, "new.txt", 1).unwrap();
        assert!(bridge.root_path().join("new.txt").exists());
        assert!(!bridge.root_path().join("old.txt").exists());
        // UUID unchanged in the CRDT.
        let files = bridge.project().list_files();
        assert!(files.iter().any(|(fid, n)| fid == &id && n == "new.txt"));
    }

    #[test]
    fn delete_removes_crdt_and_disk() {
        let (_dir, mut bridge) = temp_project();
        let id = bridge
            .create_file("trash.txt", Path::new("trash.txt"), 0)
            .unwrap();
        assert!(bridge.root_path().join("trash.txt").exists());
        bridge.delete_file_disk(&id).unwrap();
        assert!(!bridge.root_path().join("trash.txt").exists());
        assert!(bridge.project().list_files().is_empty());
    }

    #[test]
    fn drain_updates_yields_local_updates() {
        let (_dir, mut bridge) = temp_project();
        bridge.create_file("u.txt", Path::new("u.txt"), 0).unwrap();
        let text = bridge.project().text_of("u").unwrap_or_else(|_| {
            let id = bridge.project().list_files()[0].0.clone();
            bridge.project().text_of(&id).unwrap()
        });
        insert_text(&bridge, &text, ORIGIN_LOCAL_UI, "x");
        let updates = bridge.drain_updates();
        assert!(!updates.is_empty(), "local transactions produce updates");
        // The v1-encoded updates decode again.
        for u in updates {
            Update::decode_v1(&u).expect("valid v1 update");
        }
    }
}
