//! Immutable historical GRAM/USD rates shared by market consumers.
use jiff::Timestamp;
use market_gifts::{Amount, CurrencyId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};

#[cfg(feature = "provider")]
mod provider;
#[cfg(feature = "provider")]
pub use provider::Kraken;

const HOUR_MS: i64 = 3_600_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub enum RateResolution {
    Daily,
    Hourly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatePoint {
    pub at: Timestamp,
    pub usd_per_gram: Amount,
    pub resolution: RateResolution,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct UsdAtSale {
    /// Approximate USD per gift using the historical GRAM/USD reference rate.
    pub value: Amount,
    #[cfg_attr(feature = "schema", schema(value_type = String, format = DateTime))]
    pub rate_at: Timestamp,
    pub resolution: RateResolution,
}

#[derive(Debug, Clone, Default)]
pub struct RateSeries(Arc<[RatePoint]>);
impl RateSeries {
    pub fn from_points(mut points: Vec<RatePoint>) -> Self {
        points.retain(|point| point.usd_per_gram.decimal() > Decimal::ZERO);
        points.sort_unstable_by_key(|point| (point.at, point.resolution));
        points.dedup_by_key(|point| (point.at, point.resolution));
        Self(points.into())
    }

    pub fn usd_at_sale(
        &self,
        currency: &CurrencyId,
        price: &Amount,
        sold_at: Timestamp,
    ) -> Option<UsdAtSale> {
        if currency.as_str() != "GRAM" {
            return None;
        }
        let end = self.0.partition_point(|point| point.at <= sold_at);
        let age = |point: &RatePoint| sold_at.as_millisecond() - point.at.as_millisecond();
        let rate = self.0[..end]
            .iter()
            .rev()
            .take_while(|point| age(point) <= 25 * HOUR_MS)
            .find(|point| point.resolution == RateResolution::Daily || age(point) <= 2 * HOUR_MS)?;
        let value = price.decimal().checked_mul(rate.usd_per_gram.decimal())?;
        Some(UsdAtSale {
            value: Amount::try_from(value.round_dp(2)).ok()?,
            rate_at: rate.at,
            resolution: rate.resolution,
        })
    }
}

#[derive(Clone, Default)]
pub struct HistoricalRates(Arc<RwLock<RateSeries>>);
impl HistoricalRates {
    pub fn snapshot(&self) -> RateSeries {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn publish(&self, points: Vec<RatePoint>) {
        let value = RateSeries::from_points(points);
        *self.0.write().unwrap_or_else(|error| error.into_inner()) = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_uses_previous_rate_and_checks_currency_and_gap() {
        let at = |hours| Timestamp::from_millisecond(hours * HOUR_MS).unwrap();
        let point = |hour, price: &'static str, resolution| RatePoint {
            at: at(hour),
            usd_per_gram: price.into(),
            resolution,
        };
        let series = RateSeries::from_points(vec![
            point(12, "1", RateResolution::Hourly),
            point(8, "2", RateResolution::Hourly),
        ]);
        let price: Amount = "100".into();
        let value = series.usd_at_sale(&"GRAM".into(), &price, at(9)).unwrap();
        assert_eq!(value.value.as_str(), "200");
        assert_eq!(value.rate_at, at(8));
        assert!(series.usd_at_sale(&"GRAM".into(), &price, at(11)).is_none());
        assert!(series.usd_at_sale(&"GRAM".into(), &price, at(7)).is_none());
        assert!(series.usd_at_sale(&"XTR".into(), &price, at(9)).is_none());
    }

    #[test]
    fn a_recent_daily_close_covers_a_gap_in_hourly_closes() {
        let at = |hours| Timestamp::from_millisecond(hours * HOUR_MS).unwrap();
        let series = RateSeries::from_points(vec![
            RatePoint {
                at: at(0),
                usd_per_gram: "2".into(),
                resolution: RateResolution::Daily,
            },
            RatePoint {
                at: at(0),
                usd_per_gram: "1".into(),
                resolution: RateResolution::Hourly,
            },
        ]);
        let price = "100".into();
        let currency = "GRAM".into();
        let hourly = series.usd_at_sale(&currency, &price, at(1)).unwrap();
        let daily = series.usd_at_sale(&currency, &price, at(7)).unwrap();
        assert_eq!(hourly.value.as_str(), "100");
        assert_eq!(daily.value.as_str(), "200");
        assert!(series.usd_at_sale(&currency, &price, at(26)).is_none());
    }
}
