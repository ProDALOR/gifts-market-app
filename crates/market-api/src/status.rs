//! Public market availability, independent of storage and synchronization protocols.
use serde::Serialize;
use utoipa::ToSchema;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MarketStatus {
    Available,
    Delayed,
    Unavailable,
}
impl From<&market_gifts::SyncStatus> for MarketStatus {
    fn from(status: &market_gifts::SyncStatus) -> Self {
        if !status.ready {
            Self::Unavailable
        } else if status.state == market_gifts::SyncState::Live {
            Self::Available
        } else {
            Self::Delayed
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct MarketAvailability {
    pub status: MarketStatus,
    /// Present when asks and bids have different availability from history.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = MarketStatus, required = false)]
    pub orders: Option<MarketStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = market_gifts::ArchiveProgress, required = false)]
    pub archive: Option<market_gifts::ArchiveProgress>,
}
impl From<&market_gifts::SyncStatus> for MarketAvailability {
    fn from(status: &market_gifts::SyncStatus) -> Self {
        let market = MarketStatus::from(status);
        Self {
            status: market,
            orders: (status.active_live && market != MarketStatus::Available)
                .then_some(MarketStatus::Available),
            archive: status.archive,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn availability_preserves_usable_delayed_data_and_hides_operational_metadata() {
        use market_gifts::{SyncState, SyncStatus};
        for state in [
            SyncState::Starting,
            SyncState::Syncing,
            SyncState::Live,
            SyncState::Stale,
        ] {
            for ready in [false, true] {
                let source = SyncStatus {
                    ready,
                    state,
                    updated_at: Some("2026-11-19T00:00:00Z".parse().unwrap()),
                    active_live: false,
                    archive: None,
                };
                let expected = if !ready {
                    "unavailable"
                } else if state == SyncState::Live {
                    "available"
                } else {
                    "delayed"
                };
                assert_eq!(
                    serde_json::to_value(MarketStatus::from(&source)).unwrap(),
                    expected
                );
                let market = serde_json::to_value(MarketAvailability::from(&source)).unwrap();
                assert_eq!(market, serde_json::json!({"status":expected}));
                let live_orders = SyncStatus {
                    active_live: true,
                    ..source
                };
                let market = serde_json::to_value(MarketAvailability::from(&live_orders)).unwrap();
                if expected == "available" {
                    assert_eq!(market, serde_json::json!({"status":"available"}));
                } else {
                    assert_eq!(
                        market,
                        serde_json::json!({"status":expected,"orders":"available"})
                    );
                }
            }
        }
    }
}
