//! One typed registration table drives invocation, input validation and discovery.
use crate::{
    AskFloor, BestBid, CatalogFloor, ExecutionMean, ExecutionMedian, ExecutionPeriod, GiftFloor,
    InputContract, ResolvedTarget, SalesMark, StrategyInput, StrategyValuation, ValuationContext,
    ValuationError,
};
use std::sync::Arc;

/// An algorithm declares the argument contract it consumes and owns its result type.
/// ```compile_fail
/// use market_valuation::{AskFloor, GiftAttributes, Strategy, ValuationContext};
/// # use market_valuation::StrategyReads;
/// fn wrong_input(input: &GiftAttributes, reads: StrategyReads<'_, '_>) {
///     let _ = AskFloor.evaluate(input, reads);
/// }
/// ```
pub trait Strategy {
    type Input: StrategyInput;
    type Output;
    const ID: &'static str;
    const NAME: &'static str;
    const DESCRIPTION: &'static str;
    const DOCUMENTATION: &'static str;
    const DISPLAY: crate::DisplayDefinition;
    const RESULT_DISPLAY: Option<crate::ResultDisplay> = None;
    const PURPOSE: StrategyPurpose = StrategyPurpose::Estimate;
    /// Primary observations for this strategy. Delayed views contain catalog and active asks.
    const SNAPSHOT: market_replica::SnapshotPolicy = market_replica::SnapshotPolicy::Live;
    /// Optional supplementary observations, shared with other strategies in this read.
    const REFERENCE: Option<market_replica::SnapshotPolicy> = None;
    fn evaluate(
        &self,
        input: &Self::Input,
        reads: StrategyReads<'_, '_>,
    ) -> Result<Self::Output, ValuationError>;
}
pub struct StrategyReads<'read, 'books> {
    pub primary: &'read ValuationContext<'books>,
    pub reference: Option<Result<&'read ValuationContext<'books>, ValuationError>>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub enum StrategyPurpose {
    Estimate,
    Reference,
    /// A directly observed eligible market quote, separate from estimates and reference floors.
    Quote,
}
#[derive(Debug, Clone, Copy)]
pub struct StrategyMetadata {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// Markdown with inline ($...$) and display ($$...$$) LaTeX formulas.
    pub documentation: &'static str,
    pub input: InputContract,
    pub display: crate::DisplayDefinition,
    pub result_display: Option<crate::ResultDisplay>,
    pub purpose: StrategyPurpose,
    pub snapshot: market_replica::SnapshotPolicy,
    pub reference: Option<market_replica::SnapshotPolicy>,
}
impl StrategyMetadata {
    const fn of<S: Strategy>() -> Self {
        Self {
            id: S::ID,
            name: S::NAME,
            description: S::DESCRIPTION,
            documentation: S::DOCUMENTATION,
            input: S::Input::CONTRACT,
            display: S::DISPLAY,
            result_display: S::RESULT_DISPLAY,
            purpose: S::PURPOSE,
            snapshot: S::SNAPSHOT,
            reference: S::REFERENCE,
        }
    }
    pub(crate) fn snapshot_policies(&self) -> impl Iterator<Item = market_replica::SnapshotPolicy> {
        std::iter::once(self.snapshot).chain(self.reference)
    }
}
type Evaluate = fn(
    Arc<ResolvedTarget>,
    Option<ExecutionPeriod>,
    StrategyReads<'_, '_>,
) -> Result<StrategyValuation, ValuationError>;
pub(crate) struct Registration {
    metadata: StrategyMetadata,
    evaluate: Evaluate,
}
macro_rules! register {
    ($strategy:ident => $output:ident) => {
        Registration {
            metadata: StrategyMetadata::of::<$strategy>(),
            evaluate: |target, period, reads| {
                let input = <$strategy as Strategy>::Input::resolve(target, period)?;
                $strategy
                    .evaluate(&input, reads)
                    .map(|output| StrategyValuation::$output(output.into()))
            },
        }
    };
}
static REGISTRY: &[Registration] = &[
    register!(CatalogFloor=>CatalogFloor),
    register!(AskFloor=>AskFloor),
    register!(BestBid=>BestBid),
    register!(ExecutionMean=>ExecutionMean),
    register!(ExecutionMedian=>ExecutionMedian),
    register!(GiftFloor=>GiftFloor),
    register!(SalesMark=>SalesMark),
];
/// The available query strategies.
pub fn strategies() -> impl ExactSizeIterator<Item = &'static StrategyMetadata> + Clone {
    REGISTRY.iter().map(|entry| &entry.metadata)
}
pub fn strategy(id: &str) -> Option<&'static StrategyMetadata> {
    registration(id).map(Registration::metadata)
}
/// No capture worker or retained views are needed when every strategy reads live data.
pub fn required_snapshot_history()
-> Result<Option<market_replica::SnapshotHistoryConfig>, tonic::Status> {
    snapshot_history_for(strategies())
}

fn snapshot_history_for<'a>(
    strategies: impl Iterator<Item = &'a StrategyMetadata>,
) -> Result<Option<market_replica::SnapshotHistoryConfig>, tonic::Status> {
    let mut delay = None;
    for strategy in strategies {
        for policy in strategy.snapshot_policies() {
            let market_replica::SnapshotPolicy::Delayed { seconds } = policy else {
                continue;
            };
            if seconds == 0
                || delay.is_some_and(|delay| delay != seconds)
                || (policy == strategy.snapshot && strategy.input.requires_period())
            {
                return Err(tonic::Status::failed_precondition(format!(
                    "Strategy {} requests an incompatible delayed snapshot",
                    strategy.id
                )));
            }
            delay = Some(seconds);
        }
    }
    Ok(delay.map(|seconds| {
        market_replica::SnapshotHistoryConfig::new(std::time::Duration::from_secs(seconds.into()))
    }))
}
/// Discover compatible strategies without choosing an implicit service default.
/// Execution strategies are included only when the caller supplies a period.
pub fn strategies_for(
    target: crate::ValuationTargetKind,
    has_period: bool,
) -> impl Iterator<Item = &'static StrategyMetadata> {
    strategies().filter(move |entry| entry.input.accepts(target, has_period))
}
pub(crate) fn registration(id: &str) -> Option<&'static Registration> {
    REGISTRY.iter().find(|entry| entry.metadata.id == id)
}
impl Registration {
    #[cfg(test)]
    pub(crate) fn for_test<S>() -> Self
    where
        S: Strategy<Output = crate::FloorValuation> + Default,
    {
        Self {
            metadata: StrategyMetadata::of::<S>(),
            evaluate: |target, period, reads| {
                S::default()
                    .evaluate(&S::Input::resolve(target, period)?, reads)
                    .map(StrategyValuation::AskFloor)
            },
        }
    }
    pub(crate) fn metadata(&self) -> &StrategyMetadata {
        &self.metadata
    }
    pub(crate) fn evaluate(
        &self,
        target: Arc<ResolvedTarget>,
        period: Option<ExecutionPeriod>,
        reads: StrategyReads<'_, '_>,
    ) -> Result<StrategyValuation, ValuationError> {
        (self.evaluate)(target, period, reads)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capability_selection_includes_all_compatible_inputs_and_requires_opt_in_to_periods() {
        use crate::ValuationTargetKind;
        for target in InputContract::Selection.targets() {
            for has_period in [false, true] {
                let selected = strategies_for(*target, has_period).collect::<Vec<_>>();
                for metadata in strategies() {
                    assert_eq!(
                        selected.iter().any(|entry| entry.id == metadata.id),
                        metadata.input.targets().contains(target)
                            && (has_period || !metadata.input.requires_period()),
                    );
                }
            }
        }
        assert!(
            strategies_for(ValuationTargetKind::Gift, false)
                .any(|metadata| metadata.input == InputContract::GiftAttributes)
        );
        assert!(
            strategies_for(ValuationTargetKind::Selection, true)
                .all(|metadata| metadata.input != InputContract::GiftAttributes)
        );
    }
    #[test]
    fn gift_reports_select_estimates_while_reference_floors_remain_queryable() {
        let gift = strategies_for(crate::ValuationTargetKind::GiftAttributes, false)
            .filter(|metadata| metadata.purpose == StrategyPurpose::Estimate)
            .map(|metadata| metadata.id)
            .collect::<Vec<_>>();
        assert!(gift.contains(&GiftFloor::ID));
        assert!(!gift.contains(&AskFloor::ID));
        let ask = strategy(AskFloor::ID).unwrap();
        assert_eq!(ask.purpose, StrategyPurpose::Reference);
        assert!(
            ask.input
                .accepts(crate::ValuationTargetKind::GiftAttributes, false)
        );
        assert!(
            ask.input
                .accepts(crate::ValuationTargetKind::Selection, false)
        );
    }
    #[test]
    fn discovery_and_execution_share_unique_typed_registrations() {
        assert!(strategies().len() > 0);
        let mut ids = std::collections::BTreeSet::new();
        for entry in REGISTRY {
            let metadata = &entry.metadata;
            assert!(crate::StrategyId::new(metadata.id).is_ok());
            assert!(ids.insert(metadata.id));
            assert!(!metadata.name.trim().is_empty());
            assert!(!metadata.description.trim().is_empty());
            assert!(!metadata.documentation.trim().is_empty());
            assert!(std::ptr::eq(strategy(metadata.id).unwrap(), metadata));
        }
        assert!(strategy("unregistered").is_none());
        for (id, contract) in [
            (AskFloor::ID, <AskFloor as Strategy>::Input::CONTRACT),
            (
                ExecutionMean::ID,
                <ExecutionMean as Strategy>::Input::CONTRACT,
            ),
            (
                ExecutionMedian::ID,
                <ExecutionMedian as Strategy>::Input::CONTRACT,
            ),
            (GiftFloor::ID, <GiftFloor as Strategy>::Input::CONTRACT),
        ] {
            assert_eq!(strategy(id).unwrap().input, contract);
        }
    }

    #[test]
    fn registry_only_starts_a_worker_for_one_shared_ask_delay() {
        use market_replica::SnapshotPolicy;
        let live = *strategy(AskFloor::ID).unwrap();
        let delayed = *strategy(GiftFloor::ID).unwrap();
        assert!(snapshot_history_for([&live].into_iter()).unwrap().is_none());
        let config = snapshot_history_for([&live, &delayed, &delayed].into_iter())
            .unwrap()
            .unwrap();
        assert_eq!(config.delay, std::time::Duration::from_secs(60));
        let sales = strategy(SalesMark::ID).unwrap();
        assert_eq!(sales.snapshot, SnapshotPolicy::Live);
        assert_eq!(
            snapshot_history_for(std::iter::once(sales))
                .unwrap()
                .unwrap()
                .delay,
            config.delay
        );

        let other_delay = StrategyMetadata {
            snapshot: SnapshotPolicy::Delayed { seconds: 30 },
            ..live
        };
        let zero_delay = StrategyMetadata {
            snapshot: SnapshotPolicy::Delayed { seconds: 0 },
            ..live
        };
        let history = StrategyMetadata {
            snapshot: delayed.snapshot,
            ..*strategy(ExecutionMean::ID).unwrap()
        };
        for incompatible in [other_delay, zero_delay, history] {
            let error = snapshot_history_for([&delayed, &incompatible].into_iter()).unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        }
    }
}
