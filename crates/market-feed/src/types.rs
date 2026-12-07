use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use market_gifts::*;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

/// Process-local feed epoch and position. Not an order key or an upstream cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedCursor {
    pub(crate) epoch: uuid::Uuid,
    pub(crate) sequence: u64,
}
#[cfg(feature = "schema")]
impl utoipa::PartialSchema for FeedCursor {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::schema::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .min_length(Some(32))
            .max_length(Some(32))
            .pattern(Some("^[A-Za-z0-9_-]{32}$"))
            .into()
    }
}
#[cfg(feature = "schema")]
impl utoipa::ToSchema for FeedCursor {}
impl Serialize for FeedCursor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut bytes = [0; 24];
        bytes[..16].copy_from_slice(self.epoch.as_bytes());
        bytes[16..].copy_from_slice(&self.sequence.to_be_bytes());
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }
}
impl<'de> Deserialize<'de> for FeedCursor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let mut bytes = [0; 24];
        if text.len() != 32 || URL_SAFE_NO_PAD.decode_slice(&text, &mut bytes).ok() != Some(24) {
            return Err(serde::de::Error::custom("invalid feed cursor"));
        }
        Ok(Self {
            epoch: uuid::Uuid::from_bytes(bytes[..16].try_into().unwrap()),
            sequence: u64::from_be_bytes(bytes[16..].try_into().unwrap()),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub enum ActivityKind {
    Listed,
    Repriced,
    Updated,
    Removed,
    Sold,
    BidPlaced,
    BidChanged,
    BidRemoved,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "B: Deserialize<'de>, P: Deserialize<'de>"))]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct FeedFilters<B = BackdropId, P = PatternId> {
    /// Hide routine condition changes and removals from the general timeline.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "schema", schema(required = false, default = false))]
    pub significant_only: bool,
    /// Active asks at least 5% below their estimate and active bids or sales
    /// at least 5% above their event-time reference. Returns a replacement snapshot.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "schema", schema(required = false, default = false))]
    pub interesting_only: bool,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schema(required = false, max_items = 32))]
    pub collections: Vec<CollectionId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schema(required = false, max_items = 32))]
    pub venues: Vec<VenueId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schema(required = false, max_items = 32))]
    pub currencies: Vec<CurrencyId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schema(required = false, max_items = 32))]
    pub kinds: Vec<ActivityKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schema(required = false, max_items = 32))]
    pub models: Vec<ModelId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schema(required = false, max_items = 32))]
    /// Backdrop IDs or catalog aliases.
    pub backdrops: Vec<B>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schema(required = false, max_items = 32))]
    /// Symbol IDs or catalog aliases.
    pub patterns: Vec<P>,
}
impl<B, P> Default for FeedFilters<B, P> {
    fn default() -> Self {
        Self {
            significant_only: false,
            interesting_only: false,
            collections: vec![],
            venues: vec![],
            currencies: vec![],
            kinds: vec![],
            models: vec![],
            backdrops: vec![],
            patterns: vec![],
        }
    }
}
impl FeedFilters {
    pub(crate) fn matches(&self, event: &Activity) -> bool {
        fn accepts<T: PartialEq>(selected: &[T], actual: &T) -> bool {
            selected.is_empty() || selected.contains(actual)
        }
        if self.significant_only
            && (matches!(
                event.kind,
                ActivityKind::Updated | ActivityKind::Removed | ActivityKind::BidRemoved
            ) || (event.kind == ActivityKind::BidChanged && event.previous_price.is_none()))
        {
            return false;
        }
        let order = &event.order;
        if !accepts(&self.collections, &order.book.collection_id)
            || !accepts(&self.venues, &order.book.venue_id)
            || !accepts(&self.currencies, &order.book.currency_id)
            || !accepts(&self.kinds, &event.kind)
        {
            return false;
        }
        match &order.target {
            GiftTarget::Gift { gift } => {
                fn selected<T: PartialEq>(values: &[T], actual: Option<&T>) -> bool {
                    values.is_empty() || actual.is_some_and(|value| values.contains(value))
                }
                selected(&self.models, gift.traits.model.as_ref())
                    && selected(&self.backdrops, gift.traits.backdrop.as_ref())
                    && selected(&self.patterns, gift.traits.pattern.as_ref())
            }
            GiftTarget::Criteria { criteria } => {
                fn overlap<T: PartialEq>(selected: &[T], accepted: &[T]) -> bool {
                    selected.is_empty()
                        || accepted.is_empty()
                        || selected.iter().any(|v| accepted.contains(v))
                }
                overlap(&self.models, &criteria.models)
                    && overlap(&self.backdrops, &criteria.backdrops)
                    && overlap(&self.patterns, &criteria.patterns)
            }
            GiftTarget::Unsupported { .. } => {
                self.models.is_empty() && self.backdrops.is_empty() && self.patterns.is_empty()
            }
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "B: Deserialize<'de>, P: Deserialize<'de>"))]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct FeedQuery<B = BackdropId, P = PatternId> {
    #[serde(default)]
    #[cfg_attr(feature = "schema", schema(required = false))]
    pub filters: FeedFilters<B, P>,
    /// Resume forward from a previously consumed cursor. Cannot be combined with before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<FeedCursor>,
    /// Read older activity; use the first returned event ID as the next exclusive bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<FeedCursor>,
    #[serde(default = "feed_limit")]
    #[cfg_attr(
        feature = "schema",
        schema(required = false, minimum = 1, maximum = 100, default = 100)
    )]
    pub limit: u16,
    /// Enrich returned concrete gifts only, using cached event-time delayed estimates.
    #[serde(default = "include_valuation")]
    #[cfg_attr(feature = "schema", schema(required = false, default = true))]
    pub include_valuation: bool,
}
fn feed_limit() -> u16 {
    100
}
fn include_valuation() -> bool {
    true
}
impl<B, P> Default for FeedQuery<B, P> {
    fn default() -> Self {
        Self {
            filters: Default::default(),
            after: None,
            before: None,
            limit: feed_limit(),
            include_valuation: include_valuation(),
        }
    }
}
impl<B, P> FeedQuery<B, P> {
    pub fn validate(&self) -> Result<(), crate::FeedError> {
        self.validate_with_trait_limit(32)
    }
    fn validate_with_trait_limit(&self, trait_limit: usize) -> Result<(), crate::FeedError> {
        if self.limit == 0 || self.limit > 100 || (self.after.is_some() && self.before.is_some()) {
            return Err(crate::FeedError::Invalid(
                "Use a limit of 1..=100 and at most one feed bound",
            ));
        }
        if self.filters.interesting_only
            && (self.after.is_some() || self.before.is_some() || !self.include_valuation)
        {
            return Err(crate::FeedError::Invalid(
                "Interesting snapshots need valuation and do not accept feed bounds",
            ));
        }
        if [
            self.filters.collections.len(),
            self.filters.venues.len(),
            self.filters.currencies.len(),
            self.filters.kinds.len(),
            self.filters.models.len(),
        ]
        .iter()
        .any(|n| *n > 32)
            || self.filters.backdrops.len() > trait_limit
            || self.filters.patterns.len() > trait_limit
        {
            return Err(crate::FeedError::Invalid(
                "Select at most 32 values per feed filter",
            ));
        }
        Ok(())
    }

    pub fn with_resolved_traits(
        self,
        backdrops: Vec<BackdropId>,
        patterns: Vec<PatternId>,
    ) -> FeedQuery {
        let FeedFilters {
            significant_only,
            interesting_only,
            collections,
            venues,
            currencies,
            kinds,
            models,
            ..
        } = self.filters;
        FeedQuery {
            filters: FeedFilters {
                significant_only,
                interesting_only,
                collections,
                venues,
                currencies,
                kinds,
                models,
                backdrops,
                patterns,
            },
            after: self.after,
            before: self.before,
            limit: self.limit,
            include_valuation: self.include_valuation,
        }
    }
}
impl FeedQuery {
    pub(crate) fn validate_resolved(&self) -> Result<(), crate::FeedError> {
        // Catalog aliases expand to native trait IDs after public limits are checked.
        self.validate_with_trait_limit(4096)
    }
}
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub enum FeedValuation {
    Value {
        estimate: Amount,
        #[cfg_attr(feature="schema", schema(value_type=String,format=DateTime))]
        observed_at: jiff::Timestamp,
        /// Positive means the event price was below the delayed estimate; never a profit guarantee.
        discount_percent: String,
    },
    Unavailable {
        code: market_valuation::ValuationErrorCode,
    },
}
#[derive(Debug)]
pub struct Activity {
    pub id: FeedCursor,
    pub kind: ActivityKind,
    pub observed_at: jiff::Timestamp,
    pub order: Arc<GiftOrder>,
    pub previous_price: Option<Amount>,
    pub valuation: OnceLock<FeedValuation>,
    pub(crate) observation: (market_replica::SnapshotIdentity, tokio::time::Instant),
    pub(crate) bytes: usize,
    pub(crate) inserted: tokio::time::Instant,
}
#[derive(Debug, Clone)]
pub struct FeedPage {
    pub include_valuation: bool,
    /// Always chronological; initial/before queries select the most recent matching rows.
    pub events: Vec<Arc<Activity>>,
    /// Forward resume position, including progress through nonmatching events.
    pub cursor: FeedCursor,
    pub more: bool,
}
