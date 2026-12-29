//! `state.toml` model (§4.5), schema policy (§4.6), and exclusive flock (§8.6).

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::paths;

/// Current state schema version (D13).
pub const STATE_SCHEMA_VERSION: u32 = 1;

/// Top-level `state.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct State {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,

    /// `[tools.<name>]` records.
    #[serde(default)]
    pub tools: BTreeMap<String, ToolRecord>,
}

fn default_schema_version() -> u32 {
    STATE_SCHEMA_VERSION
}

impl Default for State {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            tools: BTreeMap::new(),
        }
    }
}

/// The `[_runtime]` section older ubix wrote: one node version for all npm
/// tools. Read only to seed [`ToolRecord::node`], never written.
#[derive(Deserialize)]
struct LegacyState {
    #[serde(rename = "_runtime", default)]
    runtime: LegacyRuntime,
}

#[derive(Deserialize, Default)]
struct LegacyRuntime {
    #[serde(default)]
    node_default: Option<String>,
}

/// A per-tool state record (§4.5).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ToolRecord {
    pub source: String,
    pub installed_version: String,

    /// The source locator/package name captured at install time (e.g. `ripgrep`
    /// for `cargo:ripgrep`, `ruff` for `pypi:ruff`). Used so `sync --prune` can
    /// uninstall an orphan even when its config key differs from the package
    /// name. Additive optional field — schema_version stays 1.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub locator: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resolved_asset: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub module: Option<String>,

    pub install_paths: Vec<PathBuf>,

    /// The kept archive tree (`keep_tree`) the `install_paths` symlinks point
    /// into, removed with the tool. Additive optional field — schema_version
    /// stays 1.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub install_root: Option<PathBuf>,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub sha256: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub installed_at: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub updated_at: Option<String>,

    /// The tool's `pre_remove` hook as declared when it was installed, so an
    /// orphan (dropped from config) can still undo its footprint on
    /// `upgrade --prune`. Config wins while the tool is still declared.
    /// Additive optional field — schema_version stays 1.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pre_remove: Option<Vec<String>>,

    /// The fnm default node an npm tool was installed on (e.g. `v22.14.0`), so
    /// `upgrade` reinstalls it once that default moves (§5.4). `None` for other
    /// sources and for npm records whose node was never recorded. Additive
    /// optional field — schema_version stays 1.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub node: Option<String>,
}

impl State {
    /// Deserialize state from a TOML string, enforcing schema policy.
    pub fn from_toml(text: &str) -> Result<Self> {
        let mut state: State = toml::from_str(text).context("parsing state.toml")?;
        state.check_schema()?;
        let legacy: LegacyState = toml::from_str(text).context("parsing state.toml")?;
        if let Some(node) = legacy.runtime.node_default {
            for rec in state.tools.values_mut().filter(|r| r.source == "npm") {
                rec.node.get_or_insert_with(|| node.clone());
            }
        }
        Ok(state)
    }

    /// Serialize to a pretty TOML string.
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).context("serializing state")
    }

    /// Enforce the schema-version migration policy (§4.6).
    fn check_schema(&self) -> Result<()> {
        match self.schema_version.cmp(&STATE_SCHEMA_VERSION) {
            std::cmp::Ordering::Equal => Ok(()),
            std::cmp::Ordering::Less => {
                // Older state: run migrations (none needed for v1) then continue.
                Ok(())
            }
            std::cmp::Ordering::Greater => bail!(
                "state.toml schema_version {} is newer than this ubix supports ({}); \
                 please upgrade ubix",
                self.schema_version,
                STATE_SCHEMA_VERSION
            ),
        }
    }

    /// The record of an installed tool, if any.
    pub fn tool(&self, name: &str) -> Option<&ToolRecord> {
        self.tools.get(name)
    }
}

/// A held exclusive advisory lock plus the state it guards. Dropping releases
/// the lock. All mutating operations must go through this handle (§8.6).
///
/// The advisory flock is held on a SEPARATE, stable lock file
/// (`state.toml.lock`) rather than on `state.toml` itself. `save()` atomically
/// renames a temp file over `state.toml`, which replaces its inode; if the lock
/// lived on `state.toml` it would be silently released after the first save
/// (the lock stays on the now-unlinked old inode). Keeping the lock on a file
/// that is never renamed or unlinked during the operation keeps it valid across
/// every save within a session.
#[derive(Debug)]
pub struct LockedState {
    /// The lock-file handle; the flock lives here and is held (never read) for
    /// the lifetime of this guard — dropping it releases the lock.
    #[allow(dead_code)]
    lock_file: File,
    path: PathBuf,
    pub state: State,
}

impl LockedState {
    /// Acquire the exclusive lock guarding `state.toml` and read current state.
    ///
    /// If `wait` is false and the lock is held elsewhere, fail fast.
    pub fn acquire(state_path: &Path, wait: bool) -> Result<Self> {
        paths::ensure_parent_dir(state_path)?;

        // Lock on a stable sibling file so the lock survives atomic renames of
        // state.toml itself (see the struct doc).
        let lock_path = lock_path_for(state_path);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("opening lock file {}", lock_path.display()))?;

        if wait {
            lock_file
                .lock_exclusive()
                .with_context(|| format!("waiting for lock on {}", lock_path.display()))?;
        } else {
            match lock_file.try_lock_exclusive() {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    bail!(
                        "another ubix process is running (state.toml is locked); \
                         re-run with --wait to block"
                    );
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("locking {}", lock_path.display()));
                }
            }
        }

        let state = if state_path.exists() {
            let text = std::fs::read_to_string(state_path)
                .with_context(|| format!("reading {}", state_path.display()))?;
            if text.trim().is_empty() {
                State::default()
            } else {
                State::from_toml(&text)?
            }
        } else {
            State::default()
        };

        Ok(Self {
            lock_file,
            path: state_path.to_path_buf(),
            state,
        })
    }

    /// Persist the current in-memory state to disk (temp write + atomic rename).
    /// The advisory lock is held on `state.toml.lock`, which is untouched here,
    /// so it remains valid for subsequent saves within this session.
    pub fn save(&mut self) -> Result<()> {
        let text = self.state.to_toml()?;
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, &text)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("renaming into {}", self.path.display()))?;
        // `self.lock_file` stays alive for the lifetime of this handle; it guards
        // the sibling lock file, not state.toml, so the rename above does not
        // release the lock (see the struct doc).
        Ok(())
    }
}

/// The sibling lock-file path for a given state file (`state.toml` → `state.toml.lock`).
fn lock_path_for(state_path: &Path) -> PathBuf {
    let mut s = state_path.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record() -> ToolRecord {
        ToolRecord {
            source: "github".into(),
            installed_version: "v0.18.21".into(),
            locator: Some("eza-community/eza".into()),
            resolved_asset: Some("eza_x86_64-unknown-linux-musl.tar.gz".into()),
            module: None,
            install_paths: vec![PathBuf::from("/home/qiqi/.local/bin/eza")],
            install_root: None,
            sha256: Some("abc".into()),
            installed_at: Some("2026-07-02T08:45:00Z".into()),
            updated_at: Some("2026-07-02T08:45:00Z".into()),
            pre_remove: None,
            node: None,
        }
    }

    #[test]
    fn roundtrip_serde() {
        let mut s = State::default();
        s.tools.insert("eza".into(), sample_record());
        s.tools.insert("pnpm".into(), ToolRecord { node: Some("v22.14.0".into()), ..sample_record() });
        let text = s.to_toml().unwrap();
        let back = State::from_toml(&text).unwrap();
        assert_eq!(s, back);
        // The additive `locator` field is serialized and read back.
        assert!(text.contains("locator"));
        assert_eq!(back.tool("eza").unwrap().locator.as_deref(), Some("eza-community/eza"));
    }

    #[test]
    fn locator_is_optional_and_defaults_none() {
        // Old state files (schema_version=1) without `locator` still parse.
        let text = "schema_version = 1\n[tools.eza]\nsource = \"github\"\ninstalled_version = \"v1\"\ninstall_paths = []\n";
        let s = State::from_toml(text).unwrap();
        assert_eq!(s.tool("eza").unwrap().locator, None);
    }

    #[test]
    fn legacy_global_node_seeds_npm_records_only() {
        let text = r#"
schema_version = 1
[tools.eza]
source = "github"
installed_version = "v1"
install_paths = []
[tools.old]
source = "npm"
installed_version = "1.0.0"
install_paths = []
[tools.new]
source = "npm"
installed_version = "1.0.0"
install_paths = []
node = "v24.0.0"
[_runtime]
node_default = "v22.14.0"
"#;
        let s = State::from_toml(text).unwrap();
        assert_eq!(s.tools["eza"].node, None);
        assert_eq!(s.tools["old"].node.as_deref(), Some("v22.14.0"));
        assert_eq!(s.tools["new"].node.as_deref(), Some("v24.0.0"));
        // The global is gone from the next save; the seeded values stay.
        let saved = s.to_toml().unwrap();
        assert!(!saved.contains("_runtime"), "{saved}");
        assert_eq!(State::from_toml(&saved).unwrap(), s);
    }

    #[test]
    fn refuse_higher_schema() {
        let text = "schema_version = 99\n";
        let err = State::from_toml(text).unwrap_err();
        assert!(err.to_string().contains("newer than this ubix"), "{err}");
    }

    #[test]
    fn accept_lower_schema() {
        let text = "schema_version = 0\n";
        assert!(State::from_toml(text).is_ok());
    }

    #[test]
    fn lock_acquire_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        let mut locked = LockedState::acquire(&path, false).unwrap();
        locked
            .state
            .tools
            .insert("eza".into(), sample_record());
        locked.save().unwrap();
        drop(locked);

        // Reopen and verify persisted.
        let locked2 = LockedState::acquire(&path, false).unwrap();
        assert!(locked2.state.tool("eza").is_some());
    }

    #[test]
    fn second_lock_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        let first = LockedState::acquire(&path, false).unwrap();
        // Second acquisition without wait must fail fast.
        let err = LockedState::acquire(&path, false).unwrap_err();
        assert!(err.to_string().contains("another ubix process"), "{err}");
        drop(first);
    }

    #[test]
    fn lock_survives_a_save() {
        // Regression: save() atomically renames state.toml, replacing its inode.
        // The lock must live on a stable sibling file so it is NOT released after
        // the first save. A second acquire after a save must still fail fast.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");

        let mut first = LockedState::acquire(&path, false).unwrap();
        first.state.tools.insert("eza".into(), sample_record());
        first.save().unwrap();
        // Save happened; another save for good measure (upgrade --all does N saves).
        first.state.tools.insert("bat".into(), sample_record());
        first.save().unwrap();

        // The lock must STILL be held → a concurrent acquire fails fast.
        let err = LockedState::acquire(&path, false).unwrap_err();
        assert!(err.to_string().contains("another ubix process"), "{err}");

        // Once the first session drops, a fresh acquire succeeds.
        drop(first);
        let reopened = LockedState::acquire(&path, false).unwrap();
        assert!(reopened.state.tool("eza").is_some());
    }
}
