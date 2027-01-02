use crate::{LinkError, MarketSelection, Result};
use market_gifts::*;
use std::collections::{BTreeMap, BTreeSet};
pub const MAX_SELECTION_BYTES: usize = 256 * 1024;
pub const LAUNCH_LIMIT: usize = 512;
const ATOM: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'@')
    .remove(b':')
    .remove(b'.')
    .remove(b'_')
    .remove(b'-')
    .remove(b'~');
pub(crate) fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, ATOM).to_string()
}
pub(crate) fn decode(value: &str) -> Result<String> {
    let b = value.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'%'
            && (i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit())
        {
            return Err(LinkError::Invalid("Invalid filter escaping"));
        }
    }
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .map(|v| v.into_owned())
        .map_err(|_| LinkError::Invalid("Invalid filter text"))
}
fn values<T: TryFrom<String>>(text: &str) -> Result<Vec<T>> {
    if text.is_empty() {
        return Err(LinkError::Invalid("Empty filter group"));
    }
    text.split(',')
        .map(|value| {
            T::try_from(decode(value)?).map_err(|_| LinkError::Invalid("Invalid catalog reference"))
        })
        .collect()
}
fn number(text: &str) -> Result<GiftNumber> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LinkError::Invalid("Invalid gift number"));
    }
    text.parse::<u32>()
        .ok()
        .and_then(|n| GiftNumber::new(n).ok())
        .ok_or(LinkError::Invalid("Invalid gift number"))
}
pub(crate) const MARKET_KEYS: &[&str] = &[
    "f",
    "collection",
    "currency",
    "venue",
    "mode",
    "bid_match",
    "sort",
    "filters",
    "min",
    "max",
    "from",
    "until",
];

pub(crate) type Params = BTreeMap<String, String>;

pub(crate) fn parse_params(query: &str, keep: impl Fn(&str) -> bool) -> Result<Params> {
    if query.len() > MAX_SELECTION_BYTES {
        return Err(LinkError::TooLarge);
    }
    let mut params = Params::new();
    for (key, value) in url::form_urlencoded::parse(query.trim_start_matches('?').as_bytes()) {
        if keep(&key)
            && params
                .insert(key.into_owned(), value.into_owned())
                .is_some()
        {
            return Err(LinkError::Invalid("Repeated selection parameter"));
        }
    }
    Ok(params)
}

impl MarketSelection {
    pub fn filter_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(c) = &self.filters.collection_id {
            parts.push(format!("c={}", encode(&c.to_string())));
        }
        fn group(parts: &mut Vec<String>, key: &str, values: &[impl ToString]) {
            if values.is_empty() {
                return;
            }
            let mut part = format!("{key}=");
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    part.push(',');
                }
                part.extend(percent_encoding::utf8_percent_encode(
                    &value.to_string(),
                    ATOM,
                ));
            }
            parts.push(part);
        }
        group(&mut parts, "m", &self.filters.models);
        group(&mut parts, "b", &self.filters.backdrops);
        group(&mut parts, "s", &self.filters.patterns);
        if let Some(n) = &self.filters.number {
            match (n.min, n.max) {
                (Some(a), Some(b)) if a == b => parts.push(format!("n={a}")),
                (Some(a), Some(b)) => parts.push(format!("n={a}..{b}")),
                (Some(a), None) => parts.push(format!("n={a}..")),
                (None, Some(b)) => parts.push(format!("n=..{b}")),
                (None, None) => {}
            }
        }
        parts.join("|")
    }
    fn apply_line(&mut self, line: &str) -> Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        let mut seen = BTreeSet::new();
        for part in line.split('|') {
            let (key, value) = part
                .split_once('=')
                .ok_or(LinkError::Invalid("Filter groups use key=value"))?;
            if !seen.insert(key) {
                return Err(LinkError::Invalid("Repeated filter group"));
            }
            match key {
                "c" => {
                    let mut values = values::<CollectionRef>(value)?;
                    if values.len() != 1 {
                        return Err(LinkError::Invalid("Select one collection"));
                    }
                    self.filters.collection_id = values.pop();
                }
                "m" => self.filters.models = values::<ModelRef>(value)?,
                "b" => self.filters.backdrops = values::<BackdropRef>(value)?,
                "s" => self.filters.patterns = values::<PatternRef>(value)?,
                "n" => {
                    if value == ".." {
                        return Err(LinkError::Invalid("Empty gift number range"));
                    }
                    self.filters.number = Some(if let Some((min, max)) = value.split_once("..") {
                        GiftNumberRange {
                            min: (!min.is_empty()).then(|| number(min)).transpose()?,
                            max: (!max.is_empty()).then(|| number(max)).transpose()?,
                        }
                    } else {
                        let n = number(value)?;
                        GiftNumberRange {
                            min: Some(n),
                            max: Some(n),
                        }
                    })
                }
                _ => return Err(LinkError::Invalid("Unknown filter group")),
            }
        }
        Ok(())
    }
    pub fn from_query(query: &str) -> Result<Self> {
        let params = parse_params(query, |k| MARKET_KEYS.contains(&k))?;
        Self::from_params(&params)
    }
    pub(crate) fn from_params(p: &Params) -> Result<Self> {
        let get = |key: &str| p.get(key).map(String::as_str).filter(|v| !v.is_empty());
        let currency = get("currency")
            .unwrap_or("GRAM")
            .to_owned()
            .try_into()
            .map_err(|_| LinkError::Invalid("Invalid currency"))?;
        let mut filters = GiftFilters::all_collections(currency);
        filters.venue_id = get("venue")
            .map(VenueId::new)
            .transpose()
            .map_err(|_| LinkError::Invalid("Invalid venue"))?;
        let price = PriceRange {
            min: get("min")
                .map(Amount::new)
                .transpose()
                .map_err(|_| LinkError::Invalid("Invalid price"))?,
            max: get("max")
                .map(Amount::new)
                .transpose()
                .map_err(|_| LinkError::Invalid("Invalid price"))?,
        };
        if price.min.is_some() || price.max.is_some() {
            filters.price = Some(price);
        }
        let mut selection = Self::new(filters);
        // An explicit f (including f=) replaces all older attribute parameters.
        if let Some(line) = p.get("f") {
            selection.apply_line(line)?;
        } else {
            let filters = &mut selection.filters;
            filters.collection_id = get("collection")
                .map(CollectionRef::new)
                .transpose()
                .map_err(|_| LinkError::Invalid("Invalid collection"))?;
            if let Some(raw) = get("filters") {
                let old: GiftCriteriaInput = serde_json::from_str(raw)
                    .map_err(|_| LinkError::Invalid("Invalid legacy filters"))?;
                filters.models = old.models;
                filters.backdrops = old.backdrops;
                filters.patterns = old.patterns;
                filters.number = old.number;
            }
        }
        selection.source = match get("mode").unwrap_or("ask") {
            "ask" => OrderSource::Asks,
            "bid" => OrderSource::Bids,
            "executed" => OrderSource::History,
            _ => return Err(LinkError::Invalid("Invalid market mode")),
        };
        selection.bid_match = match get("bid_match").unwrap_or("all") {
            "all" => BidMatch::All,
            "any" => BidMatch::Any,
            _ => return Err(LinkError::Invalid("Invalid bid matching")),
        };
        selection.sort = get("sort")
            .map(|v| {
                serde_json::from_value(serde_json::Value::String(v.into()))
                    .map_err(|_| LinkError::Invalid("Invalid sort"))
            })
            .transpose()?;
        let period = Period {
            from: get("from")
                .map(str::parse)
                .transpose()
                .map_err(|_| LinkError::Invalid("Invalid history period"))?,
            until: get("until")
                .map(str::parse)
                .transpose()
                .map_err(|_| LinkError::Invalid("Invalid history period"))?,
        };
        if period.from.is_some() || period.until.is_some() {
            selection.period = Some(period);
        }
        selection.validate()?;
        Ok(selection)
    }
    pub fn to_query(&self) -> Result<String> {
        self.validate()?;
        let mut p = url::form_urlencoded::Serializer::new(String::new());
        self.append_query(&mut p)?;
        let query = p.finish();
        if query.len() > MAX_SELECTION_BYTES {
            return Err(LinkError::TooLarge);
        }
        Ok(query)
    }
    pub(crate) fn append_query(
        &self,
        p: &mut url::form_urlencoded::Serializer<'_, String>,
    ) -> Result<()> {
        let f = self.filter_line();
        // Keep an explicit empty scope so old launch attributes cannot leak back in.
        p.append_pair("f", &f);
        p.append_pair("currency", self.filters.currency_id.as_str());
        if let Some(venue) = &self.filters.venue_id {
            p.append_pair("venue", venue.as_str());
        }
        p.append_pair(
            "mode",
            match self.source {
                OrderSource::Asks => "ask",
                OrderSource::Bids => "bid",
                OrderSource::History => "executed",
            },
        );
        if self.source == OrderSource::Bids || self.bid_match == BidMatch::Any {
            p.append_pair(
                "bid_match",
                if self.bid_match == BidMatch::All {
                    "all"
                } else {
                    "any"
                },
            );
        }
        if let Some(sort) = self.sort {
            let v = serde_json::to_value(sort).map_err(|_| LinkError::Invalid("Invalid sort"))?;
            p.append_pair("sort", v.as_str().unwrap());
        }
        if let Some(price) = &self.filters.price {
            if let Some(min) = &price.min {
                p.append_pair("min", &min.to_string());
            }
            if let Some(max) = &price.max {
                p.append_pair("max", &max.to_string());
            }
        }
        if let Some(period) = &self.period {
            if let Some(from) = period.from {
                p.append_pair("from", &from.to_string());
            }
            if let Some(until) = period.until {
                p.append_pair("until", &until.to_string());
            }
        }
        Ok(())
    }
}

pub(crate) fn website_base(origin: &url::Url) -> Result<url::Url> {
    if !matches!(origin.scheme(), "http" | "https")
        || origin.host_str().is_none()
        || !origin.username().is_empty()
        || origin.password().is_some()
    {
        return Err(LinkError::Invalid("Invalid public app URL"));
    }
    Ok(origin.clone())
}
