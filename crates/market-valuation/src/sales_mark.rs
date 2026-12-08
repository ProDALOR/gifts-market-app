//! A bounded estimate from comparable executions and the delayed Gift Floor.
use crate::{
    DisplayDefinition, EvidenceDefinition, FieldDefinition, GiftAttributes, Strategy,
    ValuationContext, ValuationError, ValuationMetric,
};
use jiff::Timestamp;
use market_gifts::{
    Amount, GiftOrderKind, GiftSort, GiftTarget, OrderSource, Period, ResolvedGiftFilters,
    ResolvedGiftOrderQuery,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const DAY_MS: i64 = 86_400_000;
const WINDOW_MS: i64 = 30 * DAY_MS;
const MIN_GIFTS: u32 = 3;
const PAGES: usize = 4;

pub struct SalesMark;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub enum ComparableScope {
    ModelBackdropSymbol,
    ModelBackdrop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct ComparableSales {
    pub scope: ComparableScope,
    pub median: Amount,
    /// Distinct gifts in the recent sample, one price per gift.
    pub count: u32,
    #[cfg_attr(feature = "schema", schema(value_type = String, format = DateTime))]
    pub latest_sale_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub enum SalesMarkBasis {
    Blended,
    SalesOnly,
    FloorOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct SalesMarkValuation {
    pub price: ValuationMetric,
    pub basis: SalesMarkBasis,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub floor: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparables: Option<ComparableSales>,
    pub sales_weight_percent: u8,
}

impl Strategy for SalesMark {
    type Input = GiftAttributes;
    type Output = SalesMarkValuation;
    const ID: &'static str = "sales_mark";
    const REFERENCE: Option<crate::SnapshotPolicy> = Some(crate::GiftFloor::SNAPSHOT);
    const NAME: &'static str = "Sales-informed mark";
    const DESCRIPTION: &'static str =
        "Blends recent comparable sales with the delayed Gift Floor when both are available.";
    const DOCUMENTATION: &'static str = include_str!("sales_mark.md");
    const RESULT_DISPLAY: Option<crate::ResultDisplay> = Some(crate::ResultDisplay {
        path: "/basis",
        variants: &[
            crate::ResultDisplayVariant {
                value: "floor_only",
                title: None,
            },
            crate::ResultDisplayVariant {
                value: "sales_only",
                title: Some("Comparable sales"),
            },
        ],
        hide_errors: true,
        compact: true,
    });
    const DISPLAY: DisplayDefinition = DisplayDefinition {
        fields: &[FieldDefinition::currency("price", "Value", Some(2)).primary()],
        evidence: &[
            EvidenceDefinition {
                path: "/comparables/count",
                label: "comparable gifts sold",
            },
            EvidenceDefinition {
                path: "/comparables/latest_sale_at",
                label: "latest comparable sale",
            },
        ],
        note: "Experimental estimate from confirmed sales and the delayed Gift Floor.",
    };

    fn evaluate(
        &self,
        gift: &GiftAttributes,
        reads: crate::StrategyReads<'_, '_>,
    ) -> Result<Self::Output, ValuationError> {
        let context = reads.primary;
        let observed_at = context.snapshot().observed_at();
        // The rolling window and weights change even without a new execution.
        context.require_periodic_refresh();
        let cutoff = Timestamp::from_millisecond(observed_at.as_millisecond() - 60_000)
            .map_err(|_| ValuationError::invalid("invalid sales cutoff"))?;
        let comps = comparable_sales(gift, context, cutoff);
        let floor = reads
            .reference
            .expect("Sales Mark declares a reference")
            .and_then(|reference| crate::GiftFloor::estimate(gift, reference));
        match (comps, floor) {
            (Ok(sales), Ok(floor)) => combine(floor.value().cloned(), sales, cutoff),
            (Ok(Some(sales)), Err(_)) => combine(None, Some(sales), cutoff),
            (Ok(None), Err(error)) | (Err(error), _) => Err(error),
        }
    }
}

fn comparable_sales(
    gift: &GiftAttributes,
    context: &ValuationContext<'_>,
    until: Timestamp,
) -> Result<Option<ComparableSales>, ValuationError> {
    let (Some(model), Some(backdrop)) = (&gift.traits.model, &gift.traits.backdrop) else {
        return Ok(None);
    };
    let from = Timestamp::from_millisecond(until.as_millisecond() - WINDOW_MS)
        .map_err(|_| ValuationError::invalid("invalid sales period"))?;
    let mut query = ResolvedGiftOrderQuery::new(ResolvedGiftFilters::new(
        gift.collection_id.clone(),
        context.currency().clone(),
    ));
    query.filters.models.push(model.clone());
    query.filters.backdrops.push(backdrop.clone());
    query.source = OrderSource::History;
    query.sort = Some(GiftSort::TimeDesc);
    query.period = Some(Period {
        from: Some(from),
        until: Some(until),
    });
    query.limit = 64;
    if let Some(symbol) = &gift.traits.pattern {
        query.filters.patterns.push(symbol.clone());
        if let Some(exact) = sample(&query, context, until, ComparableScope::ModelBackdropSymbol)? {
            return Ok(Some(exact));
        }
        query.filters.patterns.clear();
    }
    sample(&query, context, until, ComparableScope::ModelBackdrop)
}

fn sample(
    query: &ResolvedGiftOrderQuery,
    context: &ValuationContext<'_>,
    until: Timestamp,
    scope: ComparableScope,
) -> Result<Option<ComparableSales>, ValuationError> {
    let mut seen = BTreeSet::new();
    let mut prices = Vec::new();
    let mut latest_sale_at = None;
    context.scan_orders(query, Some(PAGES), |order| {
        let order = order.into_data();
        let (GiftTarget::Gift { gift }, Some(at)) = (order.target, order.executed_at) else {
            return Ok(());
        };
        if order.kind != GiftOrderKind::Executed
            || order.price.decimal() <= Decimal::ZERO
            || at >= until
            || order.observed_at >= until
            || gift.traits.model.as_ref() != query.filters.models.first()
            || gift.traits.backdrop.as_ref() != query.filters.backdrops.first()
            || (scope == ComparableScope::ModelBackdropSymbol
                && gift.traits.pattern.as_ref() != query.filters.patterns.first())
            || !seen.insert(gift.id)
        {
            return Ok(());
        }
        let days = (until.as_millisecond() - at.as_millisecond()) / DAY_MS;
        let weight = 1 << ((30 - days).clamp(0, 30) / 7);
        prices.push((order.price.decimal(), weight));
        latest_sale_at = Some(latest_sale_at.map_or(at, |latest: Timestamp| latest.max(at)));
        Ok(())
    })?;
    let count = prices.len() as u32;
    if count < MIN_GIFTS {
        return Ok(None);
    }
    Ok(Some(ComparableSales {
        scope,
        median: Amount::try_from(weighted_median(&mut prices)).expect("positive observed price"),
        count,
        latest_sale_at: latest_sale_at.expect("nonempty sample"),
    }))
}

fn weighted_median(prices: &mut [(Decimal, u32)]) -> Decimal {
    prices.sort_unstable_by_key(|(price, _)| *price);
    let half = prices
        .iter()
        .map(|(_, weight)| weight)
        .sum::<u32>()
        .div_ceil(2);
    let mut cumulative = 0;
    prices
        .iter()
        .find(|(_, weight)| {
            cumulative += weight;
            cumulative >= half
        })
        .expect("nonempty positive weights")
        .0
}

fn combine(
    floor: Option<Amount>,
    comparables: Option<ComparableSales>,
    until: Timestamp,
) -> Result<SalesMarkValuation, ValuationError> {
    let (price, basis, sales_weight_percent) = match (&floor, &comparables) {
        (Some(floor), Some(comp)) => {
            let mut weight: u8 = match comp.count {
                8.. => 50,
                5.. => 35,
                _ => 25,
            };
            if comp.scope == ComparableScope::ModelBackdrop {
                weight /= 2;
            }
            if until.as_millisecond() - comp.latest_sale_at.as_millisecond() > 7 * DAY_MS {
                weight /= 2;
            }
            let fraction = Decimal::from(weight) / Decimal::ONE_HUNDRED;
            // Interpolate from the floor so the intermediate sum stays in range.
            let floor = floor.decimal();
            let value = (comp.median.decimal() - floor)
                .checked_mul(fraction)
                .and_then(|delta| floor.checked_add(delta))
                .and_then(|value| Amount::try_from(value.round_dp(2)).ok())
                .ok_or_else(|| ValuationError::invalid("sales-informed mark overflow"))?;
            (value, SalesMarkBasis::Blended, weight)
        }
        (None, Some(comp)) => (comp.median.clone(), SalesMarkBasis::SalesOnly, 100),
        (Some(floor), None) => (floor.clone(), SalesMarkBasis::FloorOnly, 0),
        (None, None) => {
            return Err(ValuationError::not_enough_data(
                "No usable floor or comparable sales",
            ));
        }
    };
    Ok(SalesMarkValuation {
        price: ValuationMetric::Value { value: price },
        basis,
        floor,
        comparables,
        sales_weight_percent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_sales_dominate_old_outliers_and_pair_evidence_gets_less_weight() {
        let prices = &mut [(1000.into(), 1), (120.into(), 16), (130.into(), 16)];
        assert_eq!(weighted_median(prices), Decimal::from(130));
        let now = Timestamp::UNIX_EPOCH;
        let mut comps = ComparableSales {
            scope: ComparableScope::ModelBackdropSymbol,
            median: "120".into(),
            count: 8,
            latest_sale_at: now,
        };
        let result = combine(Some("80".into()), Some(comps.clone()), now).unwrap();
        assert_eq!(result.price.value().unwrap().as_str(), "100");
        assert_eq!(result.sales_weight_percent, 50);
        comps.scope = ComparableScope::ModelBackdrop;
        let result = combine(Some("80".into()), Some(comps.clone()), now).unwrap();
        assert_eq!(result.price.value().unwrap().as_str(), "90");
        assert_eq!(
            combine(None, Some(comps), now).unwrap().basis,
            SalesMarkBasis::SalesOnly
        );
        assert_eq!(
            combine(Some("80".into()), None, now).unwrap().basis,
            SalesMarkBasis::FloorOnly
        );
    }

    #[test]
    fn display_hides_redundant_floor_and_labels_sales_only() {
        use crate::{StrategyId, StrategyOutcome, StrategyValuation};
        let now = Timestamp::UNIX_EPOCH;
        let sales = ComparableSales {
            scope: ComparableScope::ModelBackdrop,
            median: "120".into(),
            count: 3,
            latest_sale_at: now,
        };
        let currency = "GRAM".into();
        let summary = |floor, sales| {
            let valuation = combine(floor, sales, now).unwrap();
            StrategyOutcome::Value(StrategyValuation::SalesMark(Box::new(valuation)))
                .summary_display(&currency)
        };
        assert!(summary(Some("80".into()), None).is_none());
        let sales_only = summary(None, Some(sales.clone())).unwrap();
        assert_eq!(sales_only.title, "Comparable sales");
        assert!(sales_only.compact);
        assert_eq!(sales_only.fields.len(), 1);
        assert_eq!(
            summary(Some("80".into()), Some(sales)).unwrap().title,
            SalesMark::NAME
        );
        let failed = StrategyOutcome::Error {
            strategy: StrategyId::new(SalesMark::ID).unwrap(),
            error: ValuationError::not_enough_data("No comparable sales").into(),
        };
        assert!(failed.summary_display(&currency).is_none());
    }
}

#[cfg(test)]
mod integration {
    use super::*;
    use crate::{
        GiftAttributesInput, StrategyId, StrategyOutcome, StrategyValuation, ValuationHandle,
        ValuationQuery, ValuationTarget,
        gift_floor::tests::{ask, book},
        test_support::MarketDataService,
    };
    use market_hub_protocol::wire as w;

    #[tokio::test]
    async fn exact_sales_exclude_repeat_gifts_and_late_observations() {
        let (_dir, mut writer) = book();
        let now = Timestamp::now().as_millisecond();
        let sale = |id: &str, gift: &str, price, age_ms, observed_ms, symbol| {
            let mut row = ask(id, "m", "b", price, 400, None);
            let Some(w::change::Change::Upsert(w::Entity {
                entity: Some(w::entity::Entity::Order(order)),
            })) = &mut row.change
            else {
                unreachable!()
            };
            order.mode = w::OrderMode::Executed as i32;
            order.item_id = Some(gift.into());
            order.executed_at_ms = Some(now - age_ms);
            order.observed_at_ms = now - observed_ms;
            if symbol {
                order.attributes.insert(
                    "tg.pattern".into(),
                    w::AttributePredicate {
                        predicate: Some(w::attribute_predicate::Predicate::Eq(w::AttributeValue {
                            value: Some(w::attribute_value::Value::OptionId("symbol".into())),
                        })),
                    },
                );
            }
            row
        };
        writer
            .apply(w::Batch {
                cursor: "sales".into(),
                changes: vec![
                    sale("repeat-old", "g1", "1000", 420_000, 420_000, true),
                    sale("recent", "g1", "12", 120_000, 120_000, true),
                    sale("second", "g2", "20", 180_000, 180_000, true),
                    sale("third", "g3", "26", 240_000, 240_000, true),
                    sale("late", "g4", "9000", 100_000, 10_000, true),
                    sale(
                        "recent-but-after-cutoff",
                        "g5",
                        "9000",
                        10_000,
                        10_000,
                        true,
                    ),
                    sale("other-symbol", "g6", "1", 300_000, 300_000, false),
                ],
            })
            .unwrap();
        let data = MarketDataService::start(writer.reader(), 4, 1)
            .await
            .unwrap();
        let (handle, _task) = ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        let report = handle
            .query(ValuationQuery {
                target: ValuationTarget::GiftAttributes(GiftAttributesInput {
                    collection_id: "gift".into(),
                    traits: market_gifts::GiftTraits {
                        model: Some("m".into()),
                        backdrop: Some("b".into()),
                        pattern: Some("symbol".into()),
                    },
                    number: None,
                }),
                currency_id: "GRAM".into(),
                strategies: ["gift_floor", "sales_mark"]
                    .map(|id| StrategyId::new(id).unwrap())
                    .into(),
                period: None,
            })
            .await
            .unwrap();
        let [
            StrategyOutcome::Value(StrategyValuation::GiftFloor(floor)),
            StrategyOutcome::Value(StrategyValuation::SalesMark(result)),
        ] = report.results.as_slice()
        else {
            panic!("unexpected report: {:?}", report.results)
        };
        assert_eq!(result.basis, SalesMarkBasis::Blended);
        assert_eq!(result.floor.as_ref(), floor.final_mark.value());
        assert_eq!(result.price.value().unwrap().as_str(), "18.5");
        let comp = result.comparables.as_ref().unwrap();
        assert_eq!(comp.count, 3);
        assert_eq!(comp.median.as_str(), "20");
        assert_eq!(comp.scope, ComparableScope::ModelBackdropSymbol);
    }
}
