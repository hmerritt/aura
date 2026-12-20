use crate::sources::{ImageCandidate, Origin};
use crate::state::PersistedState;
use rand::rngs::SmallRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

#[derive(Debug)]
pub struct RotationManager {
    pool: HashMap<Arc<str>, ImageCandidate>,
    remaining: VecDeque<Arc<str>>,
    shown_current_cycle: HashSet<Arc<str>>,
    rng: SmallRng,
}

impl Default for RotationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RotationManager {
    pub fn new() -> Self {
        Self {
            pool: HashMap::new(),
            remaining: VecDeque::new(),
            shown_current_cycle: HashSet::new(),
            rng: SmallRng::from_rng(&mut rand::rng()),
        }
    }

    pub fn rebuild_pool(&mut self, candidates: Vec<ImageCandidate>) {
        self.update_pool(candidates, false);
    }

    pub fn refresh_local(&mut self, candidates: Vec<ImageCandidate>) {
        self.update_pool(candidates, true);
    }

    fn update_pool(&mut self, mut candidates: Vec<ImageCandidate>, keep_remote: bool) {
        let previous_size = self.pool.len();
        // Keep a single allocation for each ID across the pool, queue and history.
        for candidate in &mut candidates {
            if let Some(existing) = self.pool.get(&candidate.id) {
                candidate.id = existing.id.clone();
            }
        }
        self.pool
            .retain(|_, item| keep_remote && matches!(item.origin, Origin::Rss));
        self.pool
            .extend(candidates.into_iter().map(|item| (item.id.clone(), item)));

        self.remaining.retain(|id| self.pool.contains_key(id));
        self.shown_current_cycle
            .retain(|id| self.pool.contains_key(id));

        // Release a large library's storage after a source is removed.
        if self.pool.len() < previous_size / 2 {
            self.pool.shrink_to_fit();
            self.remaining.shrink_to_fit();
            self.shown_current_cycle.shrink_to_fit();
        }

        let existing_remaining: HashSet<_> = self.remaining.iter().collect();
        let mut new_ids: Vec<_> = self
            .pool
            .keys()
            .filter(|id| {
                !existing_remaining.contains(id) && !self.shown_current_cycle.contains(*id)
            })
            .cloned()
            .collect();
        new_ids.shuffle(&mut self.rng);
        self.remaining.extend(new_ids);

        if self.remaining.is_empty() {
            self.refill_cycle();
        }
    }

    pub fn restore_state(&mut self, state: &PersistedState) {
        self.remaining = state
            .remaining_queue
            .iter()
            .filter_map(|id| self.pool.get(id).map(|candidate| candidate.id.clone()))
            .collect();
        self.shown_current_cycle = state
            .shown_ids
            .iter()
            .filter_map(|id| self.pool.get(id).map(|candidate| candidate.id.clone()))
            .collect();

        if self.remaining.is_empty() {
            self.refill_cycle();
        }
    }

    pub fn export_state(&self) -> PersistedState {
        PersistedState {
            remaining_queue: self.remaining.iter().cloned().collect(),
            shown_ids: self.shown_current_cycle.iter().cloned().collect(),
            last_image_id: None,
        }
    }

    pub fn next(&mut self) -> Option<ImageCandidate> {
        if self.remaining.is_empty() {
            self.refill_cycle();
        }
        let id = self.remaining.pop_front()?;
        self.shown_current_cycle.insert(id.clone());
        self.pool.get(&id).cloned()
    }

    pub fn peek_next(&mut self) -> Option<ImageCandidate> {
        if self.remaining.is_empty() {
            self.refill_cycle();
        }
        let id = self.remaining.front()?;
        self.pool.get(id).cloned()
    }

    pub fn pool_size(&self) -> usize {
        self.pool.len()
    }

    fn refill_cycle(&mut self) {
        if self.pool.is_empty() {
            self.remaining.clear();
            return;
        }

        if self.shown_current_cycle.len() >= self.pool.len() {
            self.shown_current_cycle.clear();
        }

        let mut ids: Vec<_> = self
            .pool
            .keys()
            .filter(|id| !self.shown_current_cycle.contains(*id))
            .cloned()
            .collect();
        ids.shuffle(&mut self.rng);
        self.remaining = ids.into_iter().collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{ImageCandidate, Origin};
    use std::path::PathBuf;

    fn candidate(id: &str) -> ImageCandidate {
        ImageCandidate::local(
            id.to_string(),
            Origin::Directory,
            PathBuf::from(format!("{id}.jpg")),
            None,
        )
    }

    #[test]
    fn local_refresh_preserves_remote_queue_and_drops_missing_files() {
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![
            candidate("shown"),
            candidate("removed"),
            candidate("kept"),
            ImageCandidate::rss(
                "remote",
                "https://example.com/a.jpg".into(),
                PathBuf::new(),
                None,
            ),
        ]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec!["removed".into(), "remote".into(), "kept".into()],
            shown_ids: vec!["shown".into()],
            last_image_id: Some("shown".into()),
        });

        for _ in 0..3 {
            rotation.refresh_local(vec![
                candidate("shown"),
                candidate("kept"),
                candidate("new"),
            ]);
            assert_eq!(rotation.pool_size(), 4);
            assert!(Arc::ptr_eq(
                &rotation.remaining[1],
                &rotation.pool["kept"].id
            ));
        }
        for expected in ["remote", "kept", "new"] {
            assert_eq!(rotation.next().unwrap().id.as_ref(), expected);
        }
        rotation.rebuild_pool(vec![candidate("new")]);
        assert_eq!(rotation.pool_size(), 1);
        assert_eq!(rotation.next().unwrap().id.as_ref(), "new");
    }

    #[test]
    fn no_repeat_before_cycle_reset() {
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![candidate("a"), candidate("b"), candidate("c")]);
        let mut seen = HashSet::new();

        for _ in 0..3 {
            let next = rotation.next().unwrap();
            assert!(seen.insert(next.id));
        }
    }
}
