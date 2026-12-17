//! Per-target JSON checkpoint of completed, MD5-validated repack `.bin` archives.
//!
//! The small state file lives in the destination folder (`target/.arc-unpack-state.json`) and
//! records which source archives finished extracting successfully and whose MD5 matched the
//! repack's list. On a later install to the same target with resume enabled, archives whose
//! record still matches the source file are skipped and their MD5 verification is not repeated.

use super::{Scan, ScannedArchive};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Name of the state file kept in the game folder.
pub const STATE_FILE: &str = ".arc-unpack-state.json";

fn default_version() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveRecord {
    /// Original archive file name.
    #[serde(default)]
    pub name: String,
    /// Source archive size when it was completed (bytes).
    pub size: u64,
    /// Source archive modification time (nanoseconds since the Unix epoch), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<u64>,
    /// MD5 expected by the repack's list, when it listed this archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    /// Whether the source archive's MD5 was checked (always true when no list entry exists).
    pub md5_validated: bool,
    /// Files/bytes the archive unpacked to, kept as a small readable summary.
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    /// When the archive finished (Unix seconds).
    #[serde(default)]
    pub completed_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstallState {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub target: String,
    /// Completed archives, keyed by lower-case file name (e.g. `fg-01.bin`).
    #[serde(default)]
    pub completed: BTreeMap<String, ArchiveRecord>,
}

impl Default for InstallState {
    fn default() -> Self {
        InstallState { version: default_version(), target: String::new(), completed: BTreeMap::new() }
    }
}

pub(super) fn state_path(target: &Path) -> PathBuf {
    target.join(STATE_FILE)
}

fn norm_target(p: &Path) -> String {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_ascii_lowercase()
}

fn modified_nanos(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    u64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Clone, Debug)]
struct ArchiveInfo {
    name: String,
    size: u64,
    modified: Option<u64>,
    md5: Option<String>,
    files: u64,
    bytes: u64,
}

impl ArchiveInfo {
    fn from_scanned(a: &ScannedArchive) -> Self {
        let path = &a.archive.path;
        let size = a.archive.len;
        let name = a.archive.name();
        ArchiveInfo {
            name: name.to_ascii_lowercase(),
            size,
            modified: modified_nanos(path),
            md5: a.md5.as_ref().map(|m| m.to_ascii_lowercase()),
            files: a.archive.entries.iter().filter(|e| !e.is_dir).count() as u64,
            bytes: a.archive.total_size(),
        }
    }

    fn matches(&self, rec: &ArchiveRecord) -> bool {
        rec.size == self.size
            && rec.md5 == self.md5
            && rec.modified == self.modified
            && rec.name.eq_ignore_ascii_case(&self.name)
    }
}

/// Shared state tracker for one install run. Cloning shares the same file/state.
#[derive(Clone)]
pub(super) struct StateTracker {
    target: PathBuf,
    target_label: String,
    state: Arc<Mutex<InstallState>>,
    known: Arc<HashMap<String, ArchiveInfo>>,
    /// Archives validly completed before this run started; only these are skipped by resume.
    initial_valid: Arc<HashSet<String>>,
    /// Previously validated records; `finalize` must not clear them just because a resumed
    /// run skipped their checksum (or didn't resume at all).
    previously_valid: Arc<HashSet<String>>,
    verified: Arc<Mutex<HashSet<String>>>,
}

impl StateTracker {
    pub(super) fn new(target: &Path, resume: bool, scan: &Scan) -> Self {
        let target = std::path::absolute(target).unwrap_or_else(|_| target.to_path_buf());
        let target_label = target.to_string_lossy().into_owned();
        let known: HashMap<String, ArchiveInfo> = scan.archives.iter().map(|a| {
            let info = ArchiveInfo::from_scanned(a);
            (info.name.clone(), info)
        }).collect();
        let mut state = std::fs::read(state_path(&target))
            .ok()
            .and_then(|b| serde_json::from_slice::<InstallState>(&b).ok())
            .unwrap_or_default();
        if !state.target.is_empty() && norm_target(Path::new(&state.target)) != norm_target(&target) {
            // A folder moved from another destination: don't trust its old record silently.
            state.completed.clear();
        }
        if state.version == 0 {
            state.version = default_version();
        }
        let mut previously_valid = HashSet::new();
        for (key, rec) in &state.completed {
            if let Some(info) = known.get(key)
                && rec.md5_validated
                && info.matches(rec)
            {
                previously_valid.insert(key.clone());
            }
        }
        let initial_valid = if resume { previously_valid.clone() } else { HashSet::new() };
        StateTracker {
            target,
            target_label,
            state: Arc::new(Mutex::new(state)),
            known: Arc::new(known),
            initial_valid: Arc::new(initial_valid),
            previously_valid: Arc::new(previously_valid),
            verified: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Lower-case names skipped by resume from a previous run's validated state.
    pub(super) fn skippable_names(&self) -> HashSet<String> {
        self.initial_valid.as_ref().clone()
    }

    /// Names whose MD5 verification has passed in this run (filled by `verify_md5`).
    pub(super) fn verified_handle(&self) -> Arc<Mutex<HashSet<String>>> {
        self.verified.clone()
    }

    pub(super) fn should_skip(&self, archive: &Path) -> bool {
        let Some(name) = archive.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) else { return false };
        self.initial_valid.contains(&name)
    }

    fn save_locked(&self, state: &InstallState) {
        let path = state_path(&self.target);
        match serde_json::to_vec_pretty(state).context("encode install state") {
            Ok(mut bytes) => {
                bytes.push(b'\n');
                if let Err(e) = std::fs::create_dir_all(&self.target).and_then(|()| std::fs::write(&path, &bytes)) {
                    eprintln!("arc-unpack: could not save {}: {e}", path.display());
                }
            }
            Err(e) => eprintln!("arc-unpack: could not save {}: {e:#}", path.display()),
        }
    }

    /// Marks `archive_name` completed successfully. Its `md5_validated` flag starts from the
    /// verification set available now; `finalize` updates it after the checksum thread finishes.
    pub(super) fn mark_completed(&self, archive_name: &str) {
        let key = archive_name.to_ascii_lowercase();
        let Some(info) = self.known.get(&key) else { return };
        let validated = info.md5.is_none() || self.verified.lock().unwrap().contains(&key);
        let rec = ArchiveRecord {
            name: info.name.clone(),
            size: info.size,
            modified: info.modified,
            md5: info.md5.clone(),
            md5_validated: validated,
            files: info.files,
            bytes: info.bytes,
            completed_at: now_secs(),
        };
        let mut state = self.state.lock().unwrap();
        state.target = self.target_label.clone();
        state.completed.insert(key, rec);
        self.save_locked(&state);
    }

    /// Applies the final verification results to already-recorded archives and writes the file.
    pub(super) fn finalize(&self) {
        let verified = self.verified.lock().unwrap().clone();
        let mut state = self.state.lock().unwrap();
        for (key, rec) in state.completed.iter_mut() {
            let no_list_entry = self.known.get(key).is_some_and(|info| info.md5.is_none());
            if no_list_entry || verified.contains(key) {
                rec.md5_validated = true;
            } else if !self.previously_valid.contains(key) {
                rec.md5_validated = false;
            }
        }
        if !state.completed.is_empty() || state_path(&self.target).is_file() {
            state.target = self.target_label.clone();
            self.save_locked(&state);
        }
    }
}

/// The state file path in `target`.
pub fn file_in(target: &Path) -> PathBuf {
    state_path(target)
}

/// Reads the state file in `target`, if it exists and parses.
pub fn read(target: &Path) -> Option<InstallState> {
    let bytes = std::fs::read(state_path(target)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Whether the state file in `target` lists at least one completed, MD5-validated archive.
pub fn has_completed(target: &Path) -> bool {
    read(target).is_some_and(|s| s.completed.values().any(|r| r.md5_validated))
}

/// Names of completed, MD5-validated archives in `target`'s state file.
pub fn completed_names(target: &Path) -> Vec<String> {
    read(target)
        .map(|s| s.completed.values().filter(|r| r.md5_validated).map(|r| if r.name.is_empty() { String::new() } else { r.name.clone() }).collect())
        .unwrap_or_default()
}

/// Checks that the record matches the current archive file metadata and expected MD5.
pub fn is_current(target: &Path, archive: &Path, expected_md5: Option<&str>) -> bool {
    let Some(state) = read(target) else { return false };
    let Some(name) = archive.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) else { return false };
    let Some(rec) = state.completed.get(&name) else { return false };
    let metadata = std::fs::metadata(archive).ok();
    rec.md5_validated
        && metadata.as_ref().is_some_and(|m| m.len() == rec.size)
        && rec.modified == modified_nanos(archive)
        && rec.md5.as_deref() == expected_md5.map(|m| m.to_ascii_lowercase()).as_deref()
}

/// Parses the format written by this module (for tests and tooling).
pub fn parse(bytes: &[u8]) -> Result<InstallState> {
    serde_json::from_slice(bytes).context("parse install state")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_json_roundtrip_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path();
        let a = ArchiveRecord {
            name: "fg-01.bin".into(),
            size: 123,
            modified: Some(456),
            md5: Some("abc".into()),
            md5_validated: true,
            files: 2,
            bytes: 1000,
            completed_at: 1,
        };
        let state = InstallState {
            version: 1,
            target: target.display().to_string(),
            completed: BTreeMap::from([("fg-01.bin".into(), a)]),
        };
        std::fs::write(state_path(target), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        assert!(has_completed(target));
        assert_eq!(completed_names(target), vec!["fg-01.bin"]);
        let got = read(target).unwrap();
        assert_eq!(got.completed["fg-01.bin"].md5.as_deref(), Some("abc"));
        assert!(is_current(target, &target.join("fg-01.bin"), Some("abc")) == false); // file missing
    }
}
