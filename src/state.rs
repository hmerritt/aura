use crate::errors::Result;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    pub remaining_queue: Vec<Arc<str>>,
    pub shown_ids: Vec<Arc<str>>,
    pub last_image_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn load(&self) -> Result<PersistedState> {
        if !self.path.exists() {
            return Ok(PersistedState::default());
        }
        let data = fs::read_to_string(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        let state: PersistedState = serde_json::from_str(&data)
            .with_context(|| format!("failed to parse state {}", self.path.display()))?;
        Ok(state)
    }

    pub fn save(&self, state: &PersistedState) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let tmp = self.path.with_extension("tmp");
        {
            let file = fs::File::create(&tmp)
                .with_context(|| format!("failed to create {}", tmp.display()))?;
            let mut writer = BufWriter::new(file);
            serde_json::to_writer_pretty(&mut writer, state)
                .with_context(|| format!("failed to write {}", tmp.display()))?;
            writer
                .flush()
                .with_context(|| format!("failed to flush {}", tmp.display()))?;
        }
        fs::rename(&tmp, &self.path).with_context(|| {
            format!("failed to atomically replace state {}", self.path.display())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_ids_round_trip_existing_state_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let original = serde_json::json!({
            "remaining_queue": ["b", "a"],
            "shown_ids": ["c"],
            "last_image_id": "c"
        });
        fs::write(&path, original.to_string()).unwrap();
        let store = StateStore::new(path.clone());
        let state = store.load().unwrap();
        store.save(&state).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(saved, original);
    }
}
