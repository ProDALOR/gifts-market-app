//! Gift valuation actors, calculations, typed clients and lifecycle ownership.
mod display;
pub use display::{
    DisplayDefinition, DisplayField, DisplayValue, EvidenceDefinition, FieldDefinition,
    FieldFormat, ResultDisplay, ResultDisplayVariant, ValuationDisplay, ValuationSummary,
};
pub mod gift_floor;
pub use gift_floor::{GiftFloor, GiftFloorBasis, GiftFloorValuation};
mod best_bid;
mod sales_mark;
pub use sales_mark::{
    ComparableSales, ComparableScope, SalesMark, SalesMarkBasis, SalesMarkValuation,
};
mod strategy;
pub use best_bid::{BestBid, BestBidValuation, BidOrder, BidQuote, BidReferences};
pub use market_replica::SnapshotPolicy;
pub use strategy::{
    Strategy, StrategyMetadata, StrategyPurpose, StrategyReads, required_snapshot_history,
    strategies, strategies_for, strategy,
};
mod client;
mod comparison;
mod event;
pub use event::{EventEstimate, EventValuationQuery, PreparedEventValuations};
mod market;
pub use market::*;
mod service;
pub use service::{ValuationHandle, ValuationWatch};
pub type ValuationTask = Task;
mod floor_projection;
mod floors;
pub use floor_projection::{
    CatalogFloor, CatalogFloorValuation, CollectionFloors, PairFloor, TraitFloors,
};
mod runtime;
pub use runtime::*;

#[cfg(test)]
mod integration_tests;

mod error;
pub use error::{ValuationError, ValuationErrorCode};

mod types;
pub use types::*;

pub mod source;
pub use source::{ValuationSnapshot, ValuationSource};
#[cfg(test)]
mod test_support;

#[cfg(test)]
mod preparation_benchmark;

mod inventory;
pub use inventory::{InventoryValuation, InventoryValue};
