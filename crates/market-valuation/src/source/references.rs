//! One delayed observation per policy/refresh period, shared by requests and batches.
use super::*;
use market_replica::{SnapshotError, SnapshotIdentity, SnapshotPolicy};
use std::collections::BTreeMap;
use tokio::time::Instant;

const LIMIT: usize = 8;
#[derive(Clone, Copy)]
struct Reference {
    reference: Instant,
    observed_at: Instant,
    identity: SnapshotIdentity,
    refresh_after: Instant,
    used: u64,
}
#[derive(Default)]
pub(super) struct ReferenceCache {
    // Keep only reference metadata. Idle valuations must not pin old database versions.
    entries: std::sync::Mutex<References>,
}
#[derive(Default)]
struct References {
    used: u64,
    by_policy: BTreeMap<SnapshotPolicy, Reference>,
    warned_at: Option<Instant>,
}
impl ReferenceCache {
    pub fn select(
        &self,
        root: &ValuationSnapshot,
        policy: SnapshotPolicy,
    ) -> std::result::Result<ValuationSnapshot, crate::ValuationError> {
        root.check_cancelled()?;
        if policy == SnapshotPolicy::Live {
            return Ok(root.clone());
        }
        let rotating = matches!(policy, SnapshotPolicy::Delayed { seconds }
            if root.reader.snapshot_rotation() == Some(std::time::Duration::from_secs(seconds.into())));
        if root.fixed_reference() || rotating {
            let at = root.reference.at();
            let read = if root.fixed_reference() {
                root.reader.snapshot_for_at(policy, at)
            } else {
                root.rotated
                    .get_or_init(|| root.reader.snapshot_for_at(policy, at))
                    .clone()
            }
            .map_err(history_error)?;
            return selected(
                root,
                read,
                policy,
                Instant::now() + crate::floors::REFRESH_INTERVAL,
            );
        }
        let identity = root.identity()?;
        let cutoff = match policy {
            SnapshotPolicy::Delayed { seconds } => root
                .reference
                .at()
                .checked_sub(std::time::Duration::from_secs(seconds.into())),
            SnapshotPolicy::Live => unreachable!(),
        };
        let mut cache = self
            .entries
            .lock()
            .map_err(|_| crate::ValuationError::unavailable("Snapshot selection is unavailable"))?;
        cache.used = cache.used.wrapping_add(1);
        let used = cache.used;
        let cached = cache.by_policy.get_mut(&policy).filter(|entry| {
            Instant::now() < entry.refresh_after
                && entry.identity.not_newer_than(identity)
                && cutoff.is_some_and(|cutoff| entry.observed_at <= cutoff)
        });
        let mut cached = cached.map(|entry| {
            entry.used = used;
            *entry
        });
        let mut reference = cached.map_or(root.reference.at(), |entry| entry.reference);
        let mut read = root.reader.snapshot_for_at(policy, reference);
        if let Some(previous) = cached {
            let lost = match &read {
                Ok(read) => {
                    previous.identity != read.reader.snapshot_identity()?
                        || previous.observed_at != read.observed_at
                }
                Err(SnapshotError::Evicted | SnapshotError::WarmingUp) => true,
                Err(_) => false,
            };
            if lost {
                // Retention pressure can remove a reference before its refresh deadline.
                // Rebase once to an eligible delayed frame instead of retrying a lost one.
                cache.by_policy.remove(&policy);
                cached = None;
                reference = root.reference.at();
                read = root.reader.snapshot_for_at(policy, reference);
            }
        }
        let now = Instant::now();
        if matches!(&read, Err(SnapshotError::Evicted))
            && cache
                .warned_at
                .is_none_or(|at| now - at >= crate::floors::REFRESH_INTERVAL)
        {
            cache.warned_at = Some(now);
            tracing::warn!(
                ?policy,
                "no eligible delayed snapshot retained for current valuation"
            );
        }
        let read = read.map_err(history_error)?;
        let selected_identity = read.reader.snapshot_identity()?;
        let refresh_after = cached.map_or_else(
            || Instant::now() + crate::floors::REFRESH_INTERVAL,
            |entry| entry.refresh_after,
        );
        if cached.is_none()
            && cache.by_policy.get(&policy).is_none_or(|previous| {
                read.observed_at >= previous.observed_at
                    && (!selected_identity.same_dataset(previous.identity)
                        || selected_identity.generation() >= previous.identity.generation())
            })
        {
            if cache.by_policy.len() >= LIMIT && !cache.by_policy.contains_key(&policy) {
                if let Some(oldest) = cache
                    .by_policy
                    .iter()
                    .min_by_key(|(_, entry)| entry.used)
                    .map(|(policy, _)| *policy)
                {
                    cache.by_policy.remove(&oldest);
                }
            }
            cache.by_policy.insert(
                policy,
                Reference {
                    reference,
                    observed_at: read.observed_at,
                    identity: selected_identity,
                    refresh_after,
                    used,
                },
            );
        }
        drop(cache);
        selected(root, read, policy, refresh_after)
    }
}
fn selected(
    root: &ValuationSnapshot,
    read: market_replica::SnapshotRead,
    policy: SnapshotPolicy,
    refresh_after: Instant,
) -> std::result::Result<ValuationSnapshot, crate::ValuationError> {
    let refresh_after = read.refresh_after.unwrap_or(refresh_after);
    Ok(ValuationSnapshot {
        reader: read.reader,
        cancelled: root.cancelled.clone(),
        aliases: Default::default(),
        policy,
        observed_at: jiff::Timestamp::from_millisecond(read.observed_at_ms)
            .map_err(|error| Status::data_loss(error.to_string()))?,
        observed: read.observed_at,
        reference: root.reference,
        refresh_after,
        stale: read.stale,
        rotated: Default::default(),
        references: root.references.clone(),
    })
}

fn history_error(error: SnapshotError) -> crate::ValuationError {
    match error {
        SnapshotError::Read(error) => error.into(),
        SnapshotError::Disabled => {
            crate::ValuationError::invalid("Delayed valuation is not enabled")
        }
        SnapshotError::DelayOutOfRange => {
            crate::ValuationError::invalid("The strategy's observation delay is unsupported")
        }
        SnapshotError::WarmingUp => {
            crate::ValuationError::not_enough_data("Delayed valuation is warming up")
                .retry_in(std::time::Duration::from_secs(5))
        }
        SnapshotError::Evicted => crate::ValuationError::unavailable(
            "Delayed market observations are temporarily unavailable",
        )
        .retry_in(std::time::Duration::from_secs(5)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ValuationErrorCode, ValuationSource};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn history_errors_preserve_storage_causes_and_only_retry_recoverable_failures() {
        use std::error::Error;
        for (error, code) in [
            (SnapshotError::WarmingUp, ValuationErrorCode::NotEnoughData),
            (SnapshotError::Evicted, ValuationErrorCode::Unavailable),
        ] {
            let error = history_error(error);
            assert_eq!(error.code(), code);
            assert_eq!(error.retry_after(), Some(Duration::from_secs(5)));
        }
        for error in [SnapshotError::Disabled, SnapshotError::DelayOutOfRange] {
            let error = history_error(error);
            assert_eq!(error.code(), ValuationErrorCode::InvalidQuery);
            assert_eq!(error.retry_after(), None);
        }
        let error = history_error(SnapshotError::Read(Status::data_loss("damaged storage")));
        assert_eq!(error.code(), ValuationErrorCode::Unavailable);
        assert_eq!(
            error
                .source()
                .unwrap()
                .downcast_ref::<Status>()
                .unwrap()
                .code(),
            tonic::Code::DataLoss
        );
    }

    async fn wait_capture(reader: &market_replica::ReplicaReader) {
        let expected = reader.snapshot_identity().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if reader
                    .snapshot_for(SnapshotPolicy::Delayed { seconds: 0 })
                    .is_ok_and(|read| read.reader.snapshot_identity().unwrap() == expected)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn evicted_references_rebase_without_waiting_for_the_refresh_deadline() {
        let (_dir, writer) = crate::gift_floor::tests::book();
        let reader = writer.reader();
        let runtime =
            market_replica::ReadRuntime::new(reader.clone(), 2, CancellationToken::new()).unwrap();
        let source = ValuationSource::new(runtime.handle());
        let task = reader
            .snapshot_history(market_replica::SnapshotHistoryConfig {
                interval: Duration::from_millis(10),
                max_snapshots: 1,
                ..Default::default()
            })
            .unwrap();
        let stop = CancellationToken::new();
        let job = tokio::spawn(task.run(stop.clone()));
        wait_capture(&reader).await;
        let policy = SnapshotPolicy::Delayed { seconds: 0 };
        let first = source.snapshot().unwrap().select(policy).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if reader.snapshot_for(policy).unwrap().observed_at > first.observed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        // Freeze capture so a one-frame test buffer cannot race root admission.
        writer.mark(market_replica::SyncState::Stale);
        assert!(Instant::now() < first.refresh_after);
        let mut next = source.snapshot().unwrap().select(policy).unwrap();
        assert!(next.observed() > first.observed());
        assert_eq!(next.identity().unwrap(), first.identity().unwrap());
        assert!(source.snapshot().unwrap().select(policy).is_ok());

        // Wall-clock corrections do not order cache publications. Even unchanged
        // books must reuse their preparation when a newer capture's clock moves back.
        let books = crate::floors::BookCache::default();
        let scope = BookScope {
            collection: "gift".into(),
            currency: "GRAM".into(),
        };
        let original = books.get(&first, &scope).unwrap();
        next.observed_at = first.observed_at() - jiff::SignedDuration::from_secs(10);
        let reused = books.get(&next, &scope).unwrap();
        assert!(Arc::ptr_eq(&original.statistics, &reused.statistics));
        assert_eq!(
            books
                .preparations
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        stop.cancel();
        job.await.unwrap().unwrap();
        runtime.shutdown().await;
    }
    #[tokio::test]
    async fn shared_references_are_bounded_metadata_and_do_not_reuse_request_cancellation_or_old_datasets()
     {
        let (_dir, mut writer) = crate::gift_floor::tests::book();
        let reader = writer.reader();
        let runtime =
            market_replica::ReadRuntime::new(reader.clone(), 2, CancellationToken::new()).unwrap();
        let source = ValuationSource::new(runtime.handle());
        let stop = CancellationToken::new();
        let task = reader
            .snapshot_history(market_replica::SnapshotHistoryConfig {
                interval: Duration::from_millis(50),
                ..Default::default()
            })
            .unwrap();
        let job = tokio::spawn(task.run(stop.clone()));
        wait_capture(&reader).await;
        let policy = SnapshotPolicy::Delayed { seconds: 0 };
        let selected = source
            .prepare(move |root| {
                root.select(policy)
                    .map(|view| (view.identity().unwrap(), view.observed_at()))
            })
            .await
            .unwrap()
            .unwrap();
        // The first prepare has completed and cancelled its own reader by now.
        let again = source
            .prepare(move |root| {
                root.select(policy).map(|view| {
                    view.check_cancelled().unwrap();
                    (view.identity().unwrap(), view.observed_at())
                })
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected, again);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(17)).await;
        tokio::time::resume();
        let old = source.snapshot().unwrap();
        for seconds in 0..16 {
            old.select(SnapshotPolicy::Delayed { seconds }).unwrap();
        }
        assert_eq!(
            source.references.entries.lock().unwrap().by_policy.len(),
            LIMIT
        );
        let replacement = writer
            .begin_snapshot()
            .unwrap()
            .finish("new-dataset")
            .unwrap();
        writer.install_snapshot(replacement).unwrap();
        assert_eq!(
            source
                .snapshot()
                .unwrap()
                .select(policy)
                .err()
                .unwrap()
                .code(),
            ValuationErrorCode::NotEnoughData
        );
        wait_capture(&reader).await;
        let fresh = source
            .snapshot()
            .unwrap()
            .select(policy)
            .unwrap()
            .identity()
            .unwrap();
        assert_ne!(selected.0, fresh);
        assert!(old.select(policy).is_err());
        assert_eq!(
            source
                .snapshot()
                .unwrap()
                .select(policy)
                .unwrap()
                .identity()
                .unwrap(),
            fresh
        );
        stop.cancel();
        job.await.unwrap().unwrap();
        // A reference's metadata must not keep a usable view alive after its provider stops.
        assert_eq!(
            source
                .snapshot()
                .unwrap()
                .select(policy)
                .err()
                .unwrap()
                .code(),
            ValuationErrorCode::InvalidQuery
        );
        assert!(
            source
                .snapshot()
                .unwrap()
                .select(SnapshotPolicy::Live)
                .is_ok()
        );
        runtime.shutdown().await;
    }
}
