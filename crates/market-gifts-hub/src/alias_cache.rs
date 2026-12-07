//! Revision-keyed reuse of immutable alias projections.
use crate::AliasCatalog;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock},
};

const REVISIONS: usize = 4;

#[derive(Default)]
struct Entry {
    value: OnceLock<Arc<AliasCatalog>>,
    build: Mutex<()>,
}

pub struct AliasCatalogCache<K>(Mutex<VecDeque<(K, Arc<Entry>)>>);
impl<K> Default for AliasCatalogCache<K> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Eq> AliasCatalogCache<K> {
    pub fn get<E>(
        &self,
        revision: K,
        build: impl FnOnce() -> Result<AliasCatalog, E>,
    ) -> Result<Arc<AliasCatalog>, E> {
        let (entry, retired) = {
            let mut entries = self.0.lock().unwrap_or_else(|error| error.into_inner());
            let entry = entries
                .iter()
                .position(|(key, _)| *key == revision)
                .and_then(|position| entries.remove(position))
                .map(|(_, entry)| entry)
                .unwrap_or_default();
            entries.push_back((revision, entry.clone()));
            (
                entry,
                (entries.len() > REVISIONS)
                    .then(|| entries.pop_front())
                    .flatten(),
            )
        };
        drop(retired);
        if let Some(index) = entry.value.get() {
            return Ok(index.clone());
        }
        let _build = entry
            .build
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(index) = entry.value.get() {
            return Ok(index.clone());
        }
        let index = Arc::new(build()?);
        // Failed or cancelled projections leave the cell open for another caller.
        let _ = entry.value.set(index.clone());
        Ok(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_revisions_without_caching_build_errors() {
        let cache = AliasCatalogCache::default();
        let empty = || AliasCatalog::new(&[], &[]);
        assert!(matches!(
            cache.get(1, || Err("cancelled")),
            Err("cancelled")
        ));
        let old = cache.get(1, empty).unwrap();
        let current = cache.get(2, empty).unwrap();
        assert!(!Arc::ptr_eq(&old, &current));
        for revision in 3..=4 {
            cache.get(revision, empty).unwrap();
        }
        let without_build = || -> Result<AliasCatalog, ()> { panic!("already built") };
        assert!(Arc::ptr_eq(&old, &cache.get(1, without_build).unwrap()));
        assert!(Arc::ptr_eq(&current, &cache.get(2, without_build).unwrap()));
        cache.get(5, empty).unwrap();
        assert_eq!(cache.0.lock().unwrap().len(), REVISIONS);
        assert!(
            !cache
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|(revision, _)| *revision == 3)
        );
    }
}
