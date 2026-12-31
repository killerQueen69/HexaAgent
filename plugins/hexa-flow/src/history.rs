//! Bounded activity log (cap 100 entries) with safe 1-click Undo.
use crate::protocol::Tone;
use crate::rules::{
    DEFAULT_HISTORY_LIMIT, MAX_HISTORY_LIMIT, MIN_HISTORY_LIMIT, next_id, write_atomic,
};
use anyhow::{Context, Result, bail};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UndoOp {
    MoveBack { from: PathBuf, to: PathBuf },
    RemoveCopy { created: PathBuf },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub timestamp: String,
    pub rule_name: String,
    pub source: String,
    pub summary: String,
    #[serde(default)]
    pub tone: Tone,
    #[serde(default)]
    pub undone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<UndoOp>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryStore {
    #[serde(default)]
    pub entries: Vec<HistoryEntry>,
    #[serde(skip, default = "default_cap")]
    max_entries: usize,
}

fn default_cap() -> usize {
    DEFAULT_HISTORY_LIMIT
}

impl Default for HistoryStore {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            max_entries: DEFAULT_HISTORY_LIMIT,
        }
    }
}

impl HistoryStore {
    pub fn load(data_dir: &Path, cap: usize) -> Self {
        let clamped = cap.clamp(MIN_HISTORY_LIMIT, MAX_HISTORY_LIMIT);
        let path = data_dir.join("history.json");
        let Ok(raw) = fs::read_to_string(path) else {
            return Self {
                entries: Vec::new(),
                max_entries: clamped,
            };
        };
        let mut store: Self = serde_json::from_str(&raw).unwrap_or_default();
        store.max_entries = clamped;
        store.entries.truncate(clamped);
        store
    }

    pub fn set_cap(&mut self, cap: usize) {
        self.max_entries = cap.clamp(MIN_HISTORY_LIMIT, MAX_HISTORY_LIMIT);
        self.entries.truncate(self.max_entries);
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("history.json");
        let raw = serde_json::to_vec_pretty(self)?;
        write_atomic(&path, &raw)
    }

    pub fn push(
        &mut self,
        rule_name: impl Into<String>,
        source: impl Into<String>,
        summary: impl Into<String>,
        tone: Tone,
        undo: Option<UndoOp>,
    ) -> HistoryEntry {
        let entry = HistoryEntry {
            id: next_id("log"),
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            rule_name: rule_name.into(),
            source: source.into(),
            summary: summary.into(),
            tone,
            undone: false,
            undo,
        };
        self.entries.insert(0, entry.clone());
        self.entries.truncate(self.max_entries);
        entry
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn undo_entry<F>(&mut self, id: &str, mut register_suppress: F) -> Result<String>
    where
        F: FnMut(&Path),
    {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.id == id)
            .context("History entry not found")?;
        if entry.undone {
            bail!("Entry was already undone");
        }
        let op = entry.undo.clone().context("This action cannot be undone")?;

        let msg = match op {
            UndoOp::MoveBack { from, to } => {
                if !from.exists() {
                    bail!("File no longer exists at {}", from.display());
                }
                if to.exists() {
                    bail!("Original path already occupied: {}", to.display());
                }
                register_suppress(&to);
                register_suppress(&from);
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent)?;
                }
                if fs::rename(&from, &to).is_err() {
                    fs::copy(&from, &to)?;
                    fs::remove_file(&from)?;
                }
                format!("Restored {}", to.display())
            }
            UndoOp::RemoveCopy { created } => {
                if !created.exists() {
                    bail!("Copied file no longer exists at {}", created.display());
                }
                register_suppress(&created);
                fs::remove_file(&created)?;
                format!("Removed copy {}", created.display())
            }
        };

        entry.undone = true;
        entry.tone = Tone::Neutral;
        entry.summary = format!("{} (undone)", entry.summary);
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn undo_restores_moved_file_and_registers_suppression() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("orig.pdf");
        let dst = dir.path().join("sub").join("orig.pdf");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, b"pdf").unwrap();

        let mut store = HistoryStore::default();
        let entry = store.push(
            "PDFs",
            src.to_string_lossy(),
            "Moved to sub/orig.pdf",
            Tone::Ok,
            Some(UndoOp::MoveBack {
                from: dst.clone(),
                to: src.clone(),
            }),
        );

        let mut suppressed = Vec::new();
        let msg = store
            .undo_entry(&entry.id, |p| suppressed.push(p.to_path_buf()))
            .unwrap();
        assert!(msg.contains("Restored"));
        assert!(src.exists());
        assert!(!dst.exists());
        assert!(suppressed.contains(&src));
        assert!(store.entries[0].undone);
    }

    #[test]
    fn history_enforces_configured_cap() {
        let mut store = HistoryStore::default();
        store.set_cap(25);
        for i in 0..40 {
            store.push(format!("R{i}"), "a.txt", "ok", Tone::Ok, None);
        }
        assert_eq!(store.entries.len(), 25);
        assert_eq!(store.entries[0].rule_name, "R39");
        store.set_cap(10);
        assert_eq!(store.entries.len(), 10);
    }
}
