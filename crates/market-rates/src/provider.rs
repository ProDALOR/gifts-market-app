//! Rate downloads and durable cache updates belong to one supervised worker.
use super::*;
use serde::de::IgnoredAny;
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const ENDPOINT: &str = "https://api.kraken.com/0/public/OHLC";
const DAY_MS: i64 = HOUR_MS * 24;
const RETENTION_MS: i64 = 364 * DAY_MS;
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RESPONSE_BYTES: u64 = 512 * 1024;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

pub struct Kraken {
    path: PathBuf,
    rates: HistoricalRates,
}

impl Kraken {
    pub fn new(path: PathBuf, rates: HistoricalRates) -> Self {
        Self { path, rates }
    }

    pub async fn run(self, stop: CancellationToken) {
        let worker = Arc::new(self);
        let agent = https_agent();
        while !stop.is_cancelled() {
            let refresh = worker.clone();
            // One blocking job at a time. Await it on shutdown so it cannot write after exit.
            let cancelled = stop.clone();
            let client = agent.clone();
            let result =
                tokio::task::spawn_blocking(move || refresh.refresh(&client, &cancelled)).await;
            let delay = match result {
                Ok(Ok(())) => Duration::from_secs(3600),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "historical GRAM/USD refresh failed");
                    Duration::from_secs(900)
                }
                Err(error) => {
                    tracing::warn!(%error, "historical GRAM/USD refresh task failed");
                    Duration::from_secs(900)
                }
            };
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    fn refresh(&self, agent: &ureq::Agent, stop: &CancellationToken) -> Result<()> {
        let now = Timestamp::now().as_millisecond();
        let retained_from = now - RETENTION_MS;
        let mut points: BTreeMap<_, _> = self
            .rates
            .snapshot()
            .0
            .iter()
            .cloned()
            .map(|point| ((point.at, point.resolution), point))
            .collect();
        if points.is_empty() {
            match load(&self.path) {
                Ok(cached) => {
                    self.rates.publish(cached.clone());
                    points.extend(
                        cached
                            .into_iter()
                            .map(|point| ((point.at, point.resolution), point)),
                    );
                }
                Err(error) => tracing::warn!(%error, "historical GRAM/USD disk cache unavailable"),
            }
        }
        if stop.is_cancelled() {
            return Ok(());
        }
        let hourly = fetch(agent, retained_from, now, RateResolution::Hourly)
            .map(|samples| merge(&mut points, samples));
        if stop.is_cancelled() {
            return Ok(());
        }
        let daily = fetch(agent, retained_from, now, RateResolution::Daily)
            .map(|samples| merge(&mut points, samples));
        let before_pruning = points.len();
        points.retain(|(at, _), _| (retained_from..=now).contains(&at.as_millisecond()));
        if matches!(hourly, Ok(true)) || matches!(daily, Ok(true)) || points.len() != before_pruning
        {
            let points: Vec<_> = points.into_values().collect();
            save(&self.path, &points)?;
            self.rates.publish(points);
        }
        hourly.and(daily).map(|_| ())
    }
}

fn https_agent() -> ureq::Agent {
    // Ring keeps Docker builds free of CMake.
    #[allow(deprecated)]
    let crypto = rustls::crypto::ring::default_provider();
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(6)))
        .max_redirects(0)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .unversioned_rustls_crypto_provider(Arc::new(crypto))
                .build(),
        )
        .build()
        .new_agent()
}

#[derive(Deserialize)]
struct PriceResponse {
    error: Vec<String>,
    result: Option<TonUsd>,
}

#[derive(Deserialize)]
struct TonUsd {
    // Kraken's REST code for the Open Network's native asset.
    #[serde(rename = "TONUSD")]
    candles: Vec<Candle>,
}

#[derive(Deserialize)]
struct Candle(
    i64,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
    String,
    IgnoredAny,
    IgnoredAny,
    u32,
);

fn fetch(
    agent: &ureq::Agent,
    from: i64,
    until: i64,
    resolution: RateResolution,
) -> Result<Vec<RatePoint>> {
    let interval = match resolution {
        RateResolution::Hourly => 60,
        RateResolution::Daily => 1440,
    };
    let mut reply = agent
        .get(ENDPOINT)
        .query("pair", "TONUSD")
        .query("interval", interval.to_string())
        .call()?;
    let response = read_json(reply.body_mut().as_reader(), MAX_RESPONSE_BYTES)?;
    let points = samples(response, interval * 60_000, from, until, resolution)?;
    if points.is_empty() {
        return Err("Kraken returned no completed TONUSD candles in the requested range".into());
    }
    Ok(points)
}

fn samples(
    response: PriceResponse,
    interval_ms: i64,
    from: i64,
    until: i64,
    resolution: RateResolution,
) -> Result<Vec<RatePoint>> {
    if !response.error.is_empty() {
        return Err(format!(
            "Kraken rejected the TONUSD request: {}",
            response.error.join(", ")
        )
        .into());
    }
    let mut result = response.result.ok_or("Kraken returned no TONUSD candles")?;
    // Kraken always includes the current uncommitted candle as the final row.
    result.candles.pop();
    result
        .candles
        .into_iter()
        .filter_map(|Candle(start_seconds, _, _, _, close, _, _, trades)| {
            // A candle's close becomes usable when the interval ends. Kraken
            // also returns the still-open interval, whose close is provisional.
            let at = start_seconds.checked_mul(1000)?.checked_add(interval_ms)?;
            ((from..=until).contains(&at) && trades > 0).then_some((at, close))
        })
        .map(|(at, close)| {
            let rate = Decimal::from_str_exact(&close)?;
            if rate <= Decimal::ZERO {
                return Err("Kraken returned a nonpositive close".into());
            }
            Ok(RatePoint {
                at: Timestamp::from_millisecond(at)?,
                usd_per_gram: Amount::try_from(rate)?,
                resolution,
            })
        })
        .collect()
}

fn merge(
    points: &mut BTreeMap<(Timestamp, RateResolution), RatePoint>,
    updates: impl IntoIterator<Item = RatePoint>,
) -> bool {
    let mut changed = false;
    for point in updates {
        let key = (point.at, point.resolution);
        if points.get(&key) != Some(&point) {
            points.insert(key, point);
            changed = true;
        }
    }
    changed
}

fn load(path: &Path) -> Result<Vec<RatePoint>> {
    match std::fs::File::open(path) {
        Ok(file) => read_json(file, MAX_CACHE_BYTES),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(error) => Err(error.into()),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(reader: impl Read, limit: u64) -> Result<T> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err("price data exceeded the byte budget".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn save(path: &Path, points: &[RatePoint]) -> Result<()> {
    let parent = path.parent().ok_or("rate cache needs a parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(file.as_file_mut(), points)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_is_available_at_candle_end_and_open_candles_never_supply_rates() {
        let json = br#"{"error":[],"result":{"TONUSD":[
            [0,"1","2","1","1.23456789","1","2",4],
            [3600,"2","3","2","2.125","2","1",0],
            [7200,"3","4","3","3.14159","3","1",2]
        ],"last":7200}}"#;
        let read = |until| {
            samples(
                serde_json::from_slice(json).unwrap(),
                HOUR_MS,
                0,
                until,
                RateResolution::Hourly,
            )
            .unwrap()
        };
        assert!(read(HOUR_MS - 1).is_empty());
        let points = read(3 * HOUR_MS + 1000);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].at.as_millisecond(), HOUR_MS);
        assert_eq!(points[0].usd_per_gram.as_str(), "1.23456789");
    }

    #[test]
    #[ignore = "uses Kraken's public endpoint"]
    fn kraken_public_endpoint_loads_hourly_and_daily_rates_without_credentials() {
        let now = Timestamp::now().as_millisecond();
        let agent = https_agent();
        for resolution in [RateResolution::Hourly, RateResolution::Daily] {
            let rows = fetch(&agent, now - RETENTION_MS, now, resolution).unwrap();
            assert!(!rows.is_empty());
            let first = rows.first().unwrap().at;
            let last = rows.last().unwrap().at;
            assert!(first < last);
            assert!(last.as_millisecond() <= now);
            println!(
                "{resolution:?}: {} closes from {first} to {last}",
                rows.len()
            );
        }
    }

    #[test]
    fn cache_round_trips_and_daily_backfill_preserves_hourly_points() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rates.json");
        let point = RatePoint {
            at: Timestamp::UNIX_EPOCH,
            usd_per_gram: "1.123456789".into(),
            resolution: RateResolution::Hourly,
        };
        let mut points = BTreeMap::new();
        let daily = RatePoint {
            resolution: RateResolution::Daily,
            ..point.clone()
        };
        merge(&mut points, [point.clone(), daily.clone()]);
        save(&path, &points.into_values().collect::<Vec<_>>()).unwrap();
        assert_eq!(load(&path).unwrap(), [daily, point]);
        assert!(read_json::<serde_json::Value>("null".as_bytes(), 3).is_err());
    }
}
