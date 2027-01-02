//! Bounded, expiring in-memory report/share records; no persistent link store.
use std::{
    collections::{VecDeque, hash_map::RandomState},
    hash::BuildHasher,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
const MAX_AGE: Duration = Duration::from_secs(1800);

pub(super) struct Cache<T> {
    entries: Mutex<VecDeque<(u64, Instant, T)>>,
    next: AtomicU64,
    random: RandomState,
    limit: usize,
}
impl<T> Cache<T> {
    pub fn new(limit: usize) -> Self {
        assert!(limit > 0);
        Self {
            entries: Default::default(),
            next: Default::default(),
            random: Default::default(),
            limit,
        }
    }
    pub fn insert(&self, view: T) -> u64 {
        self.find_or_insert(view, |_, _| false)
    }
    /// Coalesce report/share records without extending their original expiry.
    pub fn find_or_insert(&self, view: T, matches: impl Fn(&T, &T) -> bool) -> u64 {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();
        entries.retain(|(_, at, _)| now.duration_since(*at) < MAX_AGE);
        let entry = if let Some(index) = entries
            .iter()
            .position(|(_, _, existing)| matches(existing, &view))
        {
            entries.remove(index).expect("located cache entry")
        } else {
            let id = self
                .random
                .hash_one(self.next.fetch_add(1, Ordering::Relaxed));
            while entries.len() >= self.limit {
                entries.pop_front();
            }
            (id, now, view)
        };
        let id = entry.0;
        entries.push_back(entry);
        id
    }
    pub fn get(&self, id: u64) -> Option<T>
    where
        T: Clone,
    {
        self.update(id, |value| value.clone())
    }
    /// Change small report metadata atomically without replacing its shared data or expiry.
    pub fn update<R>(&self, id: u64, apply: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let index = entries.iter().rposition(|(key, _, _)| *key == id)?;
        let mut entry = entries.remove(index)?;
        if entry.1.elapsed() >= MAX_AGE {
            return None;
        }
        let result = apply(&mut entry.2);
        entries.push_back(entry);
        Some(result)
    }
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn callbacks_expire_even_when_recently_accessed() {
        let views = Cache::<u64>::new(2);
        let id = views.insert(1);
        let created = views.entries.lock().unwrap()[0].1;
        assert!(views.get(id).is_some());
        assert_eq!(views.entries.lock().unwrap()[0].1, created);
        views.update(id, |value| *value = 2);
        assert_eq!(views.entries.lock().unwrap()[0].1, created);
        assert_eq!(views.get(id), Some(2));
        views.entries.lock().unwrap()[0].1 = Instant::now() - MAX_AGE;
        assert!(views.get(id).is_none());
        assert!(views.entries.lock().unwrap().is_empty());
    }
}
