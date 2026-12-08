//! Reusable evaluated reads: dependencies and deadlines stay internal to the service.
use super::read_set::ReadSet;
use super::*;
use crate::{floors::BookCache, source::ValuationSnapshot};
use std::sync::Arc;

pub(crate) struct ValuationRead {
    pub report: Arc<ValuationReport>,
    pub(super) reads: ReadSet,
    pub(super) external_gift: Option<market_gifts::TelegramGiftDetails>,
}
impl ValuationRead {
    #[cfg(test)]
    pub(crate) fn statistics(&self) -> Vec<Arc<crate::floors::Statistics>> {
        self.reads.statistics().cloned().collect()
    }

    pub fn deadline(&self) -> tokio::time::Instant {
        self.reads.deadline
    }
    pub fn read(
        snapshot: &ValuationSnapshot,
        input: &PreparedQuery,
        books: &BookCache,
        previous: Option<&Arc<Self>>,
    ) -> Result<Arc<Self>, ValuationError> {
        let stale = snapshot.report_stale(&input.strategies)?;
        if let Some(previous) =
            previous.filter(|previous| previous.external_gift == input.external_gift)
        {
            let due = tokio::time::Instant::now() >= previous.deadline();
            let deadline = if due && retry_delay(&previous.report.results).is_some() {
                None
            } else {
                previous.reads.current(snapshot)?
            };
            if let Some(deadline) = deadline {
                if !due && previous.report.stale == stale {
                    return Ok(previous.clone());
                }
                let mut reads = previous.reads.clone();
                if due {
                    reads.renew(deadline);
                }
                let report = if previous.report.stale == stale {
                    previous.report.clone()
                } else {
                    let mut report = previous.report.as_ref().clone();
                    report.stale = stale;
                    Arc::new(report)
                };
                return Ok(Arc::new(Self {
                    report,
                    reads,
                    external_gift: previous.external_gift.clone(),
                }));
            }
        }
        let target = Arc::new(input.resolve_target(snapshot)?);
        let collections = match target.as_ref() {
            ResolvedTarget::Catalog(selection) => selection.collection_ids.clone(),
            target => vec![target.collection().expect("single selection").clone()],
        };
        let mut session = super::context::ValuationSession::new(snapshot, books);
        let results = evaluate_strategies(
            target.clone(),
            &input.strategies,
            input.period,
            &input.currency_id,
            &mut session,
        )?;
        snapshot.check_cancelled()?;
        let mut reads = session.into_reads(&collections)?;
        reads.finish(
            snapshot,
            collections,
            &input.currency_id,
            match &input.target {
                ValuationTarget::Gift { gift } => Some(gift),
                _ => None,
            },
        )?;
        reads.deadline = retry_deadline(&results, reads.deadline);
        let deadline = reads.deadline;
        if deadline <= tokio::time::Instant::now() {
            return Err(ValuationError::unavailable(
                "Valuation refresh elapsed during the read; retry",
            ));
        }
        Ok(Arc::new(Self {
            external_gift: input.external_gift.clone(),
            report: Arc::new(ValuationReport {
                target: target.as_ref().clone(),
                currency_id: input.currency_id.clone(),
                evaluated_at: jiff::Timestamp::now(),
                stale,
                results,
            }),
            reads,
        }))
    }
}

// Missing samples and invalid baselines are domain facts; only transient service failures retry.
fn retry_deadline(
    results: &[StrategyOutcome],
    deadline: tokio::time::Instant,
) -> tokio::time::Instant {
    retry_delay(results).map_or(deadline, |delay| {
        deadline.min(tokio::time::Instant::now() + delay)
    })
}
fn retry_delay(results: &[StrategyOutcome]) -> Option<std::time::Duration> {
    results
        .iter()
        .filter_map(|result| match result {
            StrategyOutcome::Error { error, .. } => error.retry_delay(),
            StrategyOutcome::Value(_) => None,
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn temporary_failures_retry_without_extending_expiry_or_polling_sparse_markets() {
        let now = tokio::time::Instant::now();
        let normal = now + std::time::Duration::from_secs(300);
        for code in [
            StrategyFailureCode::Unavailable,
            StrategyFailureCode::TimedOut,
        ] {
            let outcomes = [StrategyOutcome::Error {
                strategy: StrategyId::new("ask_floor").unwrap(),
                error: StrategyFailure {
                    code,
                    message: "Try later".into(),
                    retry_after_ms: None,
                },
            }];
            assert_eq!(
                retry_deadline(&outcomes, normal),
                now + std::time::Duration::from_secs(5)
            );
            let expiry = now + std::time::Duration::from_secs(1);
            assert_eq!(retry_deadline(&outcomes, expiry), expiry);
        }
        for code in [
            StrategyFailureCode::NotEnoughData,
            StrategyFailureCode::InvalidBaseline,
            StrategyFailureCode::CapacityExceeded,
            StrategyFailureCode::UnsupportedTarget,
        ] {
            let outcomes = [StrategyOutcome::Error {
                strategy: StrategyId::new("ask_floor").unwrap(),
                error: StrategyFailure {
                    code,
                    message: "Unavailable calculation".into(),
                    retry_after_ms: None,
                },
            }];
            assert_eq!(retry_deadline(&outcomes, normal), normal);
        }
        let delay = std::time::Duration::from_millis(2500);
        let error = StrategyFailure::from(
            ValuationError::not_enough_data("Delayed snapshot is warming up").retry_in(delay),
        );
        assert_eq!(error.retry_after_ms, Some(2500));
        let outcomes = [StrategyOutcome::Error {
            strategy: StrategyId::new("gift_floor").unwrap(),
            error,
        }];
        assert_eq!(retry_deadline(&outcomes, normal), now + delay);
    }
}
