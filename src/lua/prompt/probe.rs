//! Runs filesystem and account probes off the editing thread and caches their results.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::super::query::RefreshTarget;

const CACHE_SIZE: usize = 16;

pub(super) struct Cache<K, V> {
    entries: Mutex<HashMap<K, Entry<V>>>,
}

impl<K, V> Default for Cache<K, V> {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
        }
    }
}

struct Entry<V> {
    value: Option<Arc<V>>,
    updated: Instant,
    running: bool,
    refresh: Option<RefreshTarget>,
}

impl<K, V> Cache<K, V>
where
    K: Clone + Eq + Hash + Send + 'static,
    V: Default + Send + Sync + 'static,
{
    pub(super) fn get(
        self: &Arc<Self>,
        key: K,
        ttl: Duration,
        refresh: Option<RefreshTarget>,
        probe: fn(&K) -> V,
    ) -> Option<Arc<V>> {
        let mut entries = self.entries.lock().unwrap();
        if entries.len() == CACHE_SIZE && !entries.contains_key(&key) {
            let oldest = entries
                .iter()
                .filter(|(_, entry)| !entry.running)
                .min_by_key(|(_, entry)| entry.updated)
                .map(|(key, _)| key.clone());
            entries.remove(&oldest?);
        }
        let entry = entries.entry(key.clone()).or_insert_with(|| Entry {
            value: None,
            updated: Instant::now(),
            running: false,
            refresh: None,
        });
        if entry.value.is_some() && entry.updated.elapsed() < ttl {
            return entry.value.clone();
        }
        // A later input round requesting the same result gets the repaint.
        if refresh.is_some() {
            entry.refresh = refresh;
        }
        if !entry.running
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            entry.running = true;
            let cache = Arc::downgrade(self);
            runtime.spawn(async move {
                let probe_key = key.clone();
                let value = tokio::task::spawn_blocking(move || probe(&probe_key))
                    .await
                    .unwrap_or_default();
                if let Some(cache) = cache.upgrade() {
                    cache.complete(&key, value);
                }
            });
        }
        entry.value.clone()
    }

    fn complete(&self, key: &K, value: V) {
        let refresh = self.entries.lock().unwrap().get_mut(key).and_then(|entry| {
            entry.value = Some(Arc::new(value));
            entry.updated = Instant::now();
            entry.running = false;
            entry.refresh.take()
        });
        if let Some(refresh) = refresh {
            refresh.notify();
        }
    }
}
