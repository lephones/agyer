use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::backend::HostId;

pub const STATE_SCHEMA_VERSION: u32 = 1;
const MAX_RECENT_DIRS: usize = 20;
const MAX_RECENT_SSH_TARGETS: usize = 20;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("failed to read or write state file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse or serialize state JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowGeometry {
    pub width: f32,
    pub height: f32,
    pub col1_width: f32,
    pub col2_width: f32,
    pub col1_collapsed: bool,
    pub col2_collapsed: bool,
}

impl Default for WindowGeometry {
    fn default() -> Self {
        Self {
            width: 1440.0,
            height: 900.0,
            col1_width: 220.0,
            col2_width: 260.0,
            col1_collapsed: false,
            col2_collapsed: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionMeta {
    pub project_dir: Option<String>,
    pub extra_dirs: Vec<String>,
    pub pinned: bool,
    pub last_opened_at: Option<DateTime<Utc>>,
}

/// Application state persisted at `~/.local/share/agyer/state.json` (GEMINI.md §9.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub version: u32,
    pub window: WindowGeometry,
    pub last_host: String,
    pub recent_ssh_targets: Vec<String>,
    pub recent_dirs: BTreeMap<String, Vec<String>>,
    /// Keyed by `"<host_storage_key>::<conversation_id>"`.
    pub sessions: BTreeMap<String, SessionMeta>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            version: STATE_SCHEMA_VERSION,
            window: WindowGeometry::default(),
            last_host: "local".to_string(),
            recent_ssh_targets: Vec::new(),
            recent_dirs: BTreeMap::new(),
            sessions: BTreeMap::new(),
        }
    }
}

impl AppState {
    /// Returns `~/.local/share/agyer/state.json`.
    pub fn state_path() -> PathBuf {
        let base = dirs::home_dir()
            .map(|h| h.join(".local").join("share"))
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("agyer").join("state.json")
    }

    /// Canonical key `"<host_key>::<conversation_id>"`.
    pub fn session_key(host: &HostId, conversation_id: &str) -> String {
        format!("{}::{}", host.storage_key(), conversation_id)
    }

    pub fn load() -> Result<Self, StateError> {
        Self::load_or_default_from(&Self::state_path())
    }

    /// Loads state JSON from `path`, returning `AppState::default()` if the file does not exist.
    pub fn load_or_default_from(path: &Path) -> Result<Self, StateError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        Self::load_from(path)
    }

    pub fn load_from(path: &Path) -> Result<Self, StateError> {
        let raw = std::fs::read_to_string(path)?;
        let state: AppState = serde_json::from_str(&raw)?;
        Ok(state)
    }

    pub fn save(&self) -> Result<(), StateError> {
        self.save_to(&Self::state_path())
    }

    /// Atomically writes state JSON via unique sibling temp file + `sync_all` + rename.
    pub fn save_to(&self, path: &Path) -> Result<(), StateError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state.json");
        let tmp_name = format!(".{file_name}.{}.{}.tmp", std::process::id(), Uuid::new_v4());
        let tmp_path = path.with_file_name(tmp_name);

        let write_res = (|| -> Result<(), std::io::Error> {
            let mut f = std::fs::File::create(&tmp_path)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(StateError::Io(err));
        }

        if let Err(err) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(StateError::Io(err));
        }
        Ok(())
    }

    pub fn last_host_id(&self) -> HostId {
        HostId::from_storage_key(&self.last_host)
    }

    pub fn set_last_host(&mut self, host: &HostId) {
        self.last_host = host.storage_key();
    }

    pub fn get_session(&self, host: &HostId, conversation_id: &str) -> Option<&SessionMeta> {
        self.sessions.get(&Self::session_key(host, conversation_id))
    }

    pub fn set_session_project(
        &mut self,
        host: &HostId,
        conversation_id: &str,
        project_dir: String,
        extra_dirs: Vec<String>,
    ) {
        let cleaned_extra: Vec<String> = extra_dirs
            .into_iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        let key = Self::session_key(host, conversation_id);
        let entry = self.sessions.entry(key).or_default();
        entry.project_dir = Some(project_dir.clone());
        entry.extra_dirs = cleaned_extra;
        entry.last_opened_at = Some(Utc::now());
        self.record_recent_dir(host, project_dir);
    }

    /// Backfills `project_dir` (and `extra_dirs`) discovered from the read-only conversation DB
    /// for sessions that do not yet have a `project_dir` binding in `state.json`.
    ///
    /// Existing user-configured bindings are never overwritten.
    /// Returns the number of sessions newly associated.
    pub fn apply_discovered_session_projects(
        &mut self,
        host: &HostId,
        discovered: &BTreeMap<String, Vec<String>>,
        known_ids: Option<&HashSet<String>>,
    ) -> usize {
        let mut updated = 0usize;
        for (conversation_id, dirs) in discovered {
            if let Some(allowed) = known_ids {
                if !allowed.contains(conversation_id) {
                    continue;
                }
            }
            let cleaned: Vec<String> = dirs
                .iter()
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty())
                .collect();
            let Some((first, rest)) = cleaned.split_first() else {
                continue;
            };

            let key = Self::session_key(host, conversation_id);
            let entry = self.sessions.entry(key).or_default();
            if entry.project_dir.is_none() {
                entry.project_dir = Some(first.clone());
                if entry.extra_dirs.is_empty() && !rest.is_empty() {
                    entry.extra_dirs = rest.to_vec();
                }
                updated += 1;
            }
        }
        updated
    }

    pub fn clear_session_project(&mut self, host: &HostId, conversation_id: &str) {
        if let Some(entry) = self
            .sessions
            .get_mut(&Self::session_key(host, conversation_id))
        {
            entry.project_dir = None;
            entry.extra_dirs.clear();
        }
    }

    pub fn toggle_pin(&mut self, host: &HostId, conversation_id: &str) -> bool {
        let key = Self::session_key(host, conversation_id);
        let entry = self.sessions.entry(key).or_default();
        entry.pinned = !entry.pinned;
        entry.pinned
    }

    pub fn set_pinned(&mut self, host: &HostId, conversation_id: &str, pinned: bool) {
        let key = Self::session_key(host, conversation_id);
        let entry = self.sessions.entry(key).or_default();
        entry.pinned = pinned;
    }

    /// Returns the set of pinned conversation IDs for a given host.
    pub fn pinned_session_ids(&self, host: &HostId) -> HashSet<String> {
        let prefix = format!("{}::", host.storage_key());
        self.sessions
            .iter()
            .filter_map(|(k, meta)| {
                if meta.pinned {
                    k.strip_prefix(&prefix).map(str::to_string)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn touch_session(&mut self, host: &HostId, conversation_id: &str) {
        let key = Self::session_key(host, conversation_id);
        let entry = self.sessions.entry(key).or_default();
        entry.last_opened_at = Some(Utc::now());
    }

    pub fn remove_session(&mut self, host: &HostId, conversation_id: &str) {
        self.sessions
            .remove(&Self::session_key(host, conversation_id));
    }

    pub fn record_recent_dir(&mut self, host: &HostId, dir: String) {
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            return;
        }
        let dir = trimmed.to_string();
        let list = self.recent_dirs.entry(host.storage_key()).or_default();
        list.retain(|existing| existing != &dir);
        list.insert(0, dir);
        list.truncate(MAX_RECENT_DIRS);
    }

    pub fn recent_dirs_for(&self, host: &HostId) -> &[String] {
        self.recent_dirs
            .get(&host.storage_key())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn record_recent_ssh_target(&mut self, target: String) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return;
        }
        let target = trimmed.to_string();
        self.recent_ssh_targets
            .retain(|existing| existing != &target);
        self.recent_ssh_targets.insert(0, target);
        self.recent_ssh_targets.truncate(MAX_RECENT_SSH_TARGETS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("agyer-core-state-test-{tag}-{}", Uuid::new_v4()))
            .join("state.json")
    }

    #[test]
    fn parses_exact_gemini_spec_json_schema() {
        let spec_json = r#"{
  "version": 1,
  "window": {
    "width": 1440,
    "height": 900,
    "col1_width": 220,
    "col2_width": 260,
    "col1_collapsed": false,
    "col2_collapsed": false
  },
  "last_host": "local",
  "recent_ssh_targets": ["ubuntu@10.0.0.8"],
  "recent_dirs": {
    "local": ["/Users/alice/agyer"]
  },
  "sessions": {
    "local::7903e226-416d-40f1-b5fe-58ac47655576": {
      "project_dir": "/Users/alice/agyer",
      "extra_dirs": [],
      "pinned": false,
      "last_opened_at": "2026-11-29T22:00:00Z"
    }
  }
}"#;
        let state: AppState = serde_json::from_str(spec_json).expect("parse spec state JSON");
        assert_eq!(state.version, 1);
        assert_eq!(state.window.width, 1440.0);
        assert_eq!(state.window.height, 900.0);
        assert_eq!(state.last_host_id(), HostId::Local);
        assert_eq!(state.recent_ssh_targets, vec!["ubuntu@10.0.0.8"]);
        assert_eq!(
            state.recent_dirs_for(&HostId::Local),
            &["/Users/alice/agyer".to_string()]
        );
        let meta = state
            .get_session(&HostId::Local, "7903e226-416d-40f1-b5fe-58ac47655576")
            .expect("session present");
        assert_eq!(meta.project_dir.as_deref(), Some("/Users/alice/agyer"));
        assert!(!meta.pinned);
        assert!(meta.last_opened_at.is_some());
    }

    #[test]
    fn atomic_save_leaves_no_temp_files_and_roundtrips() {
        let path = temp_state_path("atomic");
        let dir = path.parent().unwrap().to_path_buf();

        let missing = AppState::load_or_default_from(&path).expect("missing returns default");
        assert_eq!(missing.version, STATE_SCHEMA_VERSION);

        let mut state = AppState::default();
        let ssh = HostId::Ssh("prod-gpu".into());
        state.set_last_host(&ssh);
        state.window.width = 1600.0;
        state.window.col1_collapsed = true;
        state.set_session_project(&ssh, "sess-1", "/srv/app".into(), vec!["/srv/shared".into()]);
        state.set_pinned(&ssh, "sess-1", true);
        state.record_recent_ssh_target("ubuntu@10.0.0.8".into());
        state.save_to(&path).expect("first atomic save");

        // Overwrite save
        state.toggle_pin(&HostId::Local, "sess-local");
        state.save_to(&path).expect("second atomic save");

        // Verify no leftover .tmp files in parent dir
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json"]);

        let loaded = AppState::load_from(&path).expect("load saved state");
        assert_eq!(loaded.last_host_id(), ssh);
        assert_eq!(loaded.window.width, 1600.0);
        assert!(loaded.window.col1_collapsed);
        assert_eq!(
            loaded.pinned_session_ids(&ssh),
            HashSet::from(["sess-1".to_string()])
        );
        assert_eq!(
            loaded.pinned_session_ids(&HostId::Local),
            HashSet::from(["sess-local".to_string()])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_lists_deduplicate_and_enforce_caps() {
        let mut state = AppState::default();
        let host = HostId::Local;
        state.record_recent_dir(&host, "   ".into());
        assert!(state.recent_dirs_for(&host).is_empty());

        for i in 0..25 {
            state.record_recent_dir(&host, format!("/dir/{i}"));
            state.record_recent_ssh_target(format!("user@host-{i}"));
        }
        assert_eq!(state.recent_dirs_for(&host).len(), MAX_RECENT_DIRS);
        assert_eq!(state.recent_dirs_for(&host)[0], "/dir/24");
        assert_eq!(state.recent_ssh_targets.len(), MAX_RECENT_SSH_TARGETS);
        assert_eq!(state.recent_ssh_targets[0], "user@host-24");

        // Re-recording moves existing item to front without growing
        state.record_recent_dir(&host, "/dir/10".into());
        assert_eq!(state.recent_dirs_for(&host).len(), MAX_RECENT_DIRS);
        assert_eq!(state.recent_dirs_for(&host)[0], "/dir/10");
    }

    #[test]
    fn session_binding_clear_touch_and_remove() {
        let mut state = AppState::default();
        let host = HostId::Local;
        state.set_session_project(
            &host,
            "id-1",
            "/proj".into(),
            vec!["  ".into(), "/extra".into()],
        );
        assert_eq!(
            state.get_session(&host, "id-1").unwrap().extra_dirs,
            vec!["/extra"]
        );

        state.clear_session_project(&host, "id-1");
        let meta = state.get_session(&host, "id-1").unwrap();
        assert!(meta.project_dir.is_none());
        assert!(meta.extra_dirs.is_empty());

        state.touch_session(&host, "id-2");
        assert!(state.get_session(&host, "id-2").unwrap().last_opened_at.is_some());

        state.remove_session(&host, "id-1");
        assert!(state.get_session(&host, "id-1").is_none());
    }

    #[test]
    fn apply_discovered_projects_backfills_without_overwriting_manual_binding() {
        let mut state = AppState::default();
        let host = HostId::Local;
        state.set_session_project(&host, "manual-id", "/manual/dir".into(), vec![]);
        state.set_pinned(&host, "pinned-unbound", true);

        let mut discovered = BTreeMap::new();
        discovered.insert(
            "manual-id".to_string(),
            vec!["/db/should-not-overwrite".to_string()],
        );
        discovered.insert(
            "pinned-unbound".to_string(),
            vec!["/db/proj".to_string(), "/db/extra".to_string()],
        );
        discovered.insert("stale-id".to_string(), vec!["/db/stale".to_string()]);

        let known: HashSet<String> = ["manual-id", "pinned-unbound"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let updated = state.apply_discovered_session_projects(&host, &discovered, Some(&known));
        assert_eq!(updated, 1);

        assert_eq!(
            state
                .get_session(&host, "manual-id")
                .and_then(|m| m.project_dir.as_deref()),
            Some("/manual/dir")
        );
        let pinned_meta = state.get_session(&host, "pinned-unbound").unwrap();
        assert_eq!(pinned_meta.project_dir.as_deref(), Some("/db/proj"));
        assert_eq!(pinned_meta.extra_dirs, vec!["/db/extra".to_string()]);
        assert!(pinned_meta.pinned);
        assert!(state.get_session(&host, "stale-id").is_none());
    }
}
