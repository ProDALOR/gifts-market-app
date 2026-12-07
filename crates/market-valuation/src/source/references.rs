use super::ValuationSnapshot;
use market_replica::{SnapshotError, SnapshotPolicy};
use tonic::Status;

pub(super) fn selected(
    root: &ValuationSnapshot,
    read: market_replica::SnapshotRead,
    policy: SnapshotPolicy,
) -> std::result::Result<ValuationSnapshot, crate::ValuationError> {
    Ok(ValuationSnapshot {
        reader: read.reader,
        cancelled: root.cancelled.clone(),
        aliases: Default::default(),
        alias_indexes: root.alias_indexes.clone(),
        policy,
        observed_at: jiff::Timestamp::from_millisecond(read.observed_at_ms)
            .map_err(|error| Status::data_loss(error.to_string()))?,
        observed: read.observed_at,
        reference: root.reference,
        refresh_after: read.refresh_after.unwrap_or(root.refresh_after),
        stale: read.stale,
        delayed: root.delayed.clone(),
    })
}

pub(super) fn history_error(error: SnapshotError) -> crate::ValuationError {
    match error {
        SnapshotError::Read(error) => error.into(),
        SnapshotError::Disabled => {
            crate::ValuationError::invalid("Delayed valuation is not enabled")
        }
        SnapshotError::UnsupportedDelay => {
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
    use crate::ValuationErrorCode;
    use std::time::Duration;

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
        for error in [SnapshotError::Disabled, SnapshotError::UnsupportedDelay] {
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
}
