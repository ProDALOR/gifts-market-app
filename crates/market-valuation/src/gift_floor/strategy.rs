use super::GiftFloorValuation;
use crate::{GiftAttributes, Strategy, ValuationContext, ValuationError};
pub struct GiftFloor;
impl Strategy for GiftFloor {
    const SNAPSHOT: crate::SnapshotPolicy = crate::SnapshotPolicy::Delayed { seconds: 60 };
    const SNAPSHOT_CONTENTS: market_replica::SnapshotContents =
        market_replica::SnapshotContents::AsksAndCatalog;
    const DISPLAY: crate::DisplayDefinition = super::display::DISPLAY;
    type Input = GiftAttributes;
    type Output = GiftFloorValuation;
    const ID: &'static str = "gift_floor";
    const NAME: &'static str = "Gift floor";
    const DESCRIPTION: &'static str = "Collection ask floor plus nonnegative model and backdrop premiums, optionally capped by matching pair asks. Symbol floors remain separate.";
    const DOCUMENTATION: &'static str = include_str!("methodology.md");
    fn evaluate(
        &self,
        input: &Self::Input,
        context: &ValuationContext<'_>,
    ) -> Result<Self::Output, ValuationError> {
        let (stats, pair) = Self::floors(input, context)?;
        let mut report = stats.report(&input.traits, pair);
        report.observed_at = Some(context.snapshot().observed_at());
        Ok(report)
    }
}
impl GiftFloor {
    pub(crate) fn estimate(
        input: &GiftAttributes,
        context: &ValuationContext<'_>,
    ) -> Result<crate::ValuationMetric, ValuationError> {
        let (stats, pair) = Self::floors(input, context)?;
        Ok(stats.estimate(&input.traits, &pair))
    }
    fn floors(
        input: &GiftAttributes,
        context: &ValuationContext<'_>,
    ) -> Result<
        (
            std::sync::Arc<crate::floors::Statistics>,
            crate::FloorValuation,
        ),
        ValuationError,
    > {
        let stats = context.floor_statistics(&input.collection_id)?;
        let pair = match (input.traits.model.as_ref(), input.traits.backdrop.as_ref()) {
            (Some(model), Some(backdrop))
                if stats.known_models.contains(model)
                    && stats.known_backdrops.contains(backdrop) =>
            {
                context.pair_floor(&input.collection_id, model, backdrop)?
            }
            _ => crate::floors::Floor::default().valuation(false),
        };
        Ok((stats, pair))
    }
}
