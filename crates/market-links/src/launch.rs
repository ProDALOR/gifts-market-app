use crate::{LinkError, Result, codec};
use std::collections::{BTreeMap, BTreeSet};
use url::form_urlencoded;

const ESCAPED: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'-');

fn escape(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, ESCAPED)
        .to_string()
        .replace('%', "_")
}

fn invalid() -> LinkError {
    LinkError::Invalid("Invalid navigation target")
}

fn alias_prefix(tag: &str) -> &'static str {
    if tag == "c" { "@slug:" } else { "@name:" }
}

/// Write a readable launch from the canonical query produced by a validated target.
pub(crate) fn encode(query: &str, limit: usize) -> Result<Option<String>> {
    let params = form_urlencoded::parse(query.as_bytes()).collect::<Vec<_>>();
    let get = |key| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_ref())
    };
    let kind = get("t").ok_or_else(invalid)?;
    let subject = match kind {
        "gift" => get("gift"),
        "portfolio" => get("user"),
        "market" => match get("mode") {
            Some("ask") => Some("asks"),
            Some("bid") => Some("bids"),
            Some("executed") => Some("sales"),
            _ => None,
        },
        _ => None,
    }
    .ok_or_else(invalid)?;
    let mut payload = format!("{kind}-{subject}");
    if payload.len() > limit {
        return Ok(None);
    }
    for (key, value) in &params {
        match (key.as_ref(), value.as_ref()) {
            ("t" | "user" | "mode", _) | ("currency", "GRAM") | ("bid_match", "all") => {}
            ("gift", _) if kind == "gift" => {}
            ("f", "") => {}
            ("f", line) => {
                for group in line.split('|') {
                    let (tag, refs) = group.split_once('=').ok_or_else(invalid)?;
                    for reference in refs.split(',') {
                        let (suffix, atom) =
                            if let Some(alias) = reference.strip_prefix(alias_prefix(tag)) {
                                ("", alias)
                            } else if tag == "n" {
                                ("", reference)
                            } else {
                                ("i", reference)
                            };
                        payload.push_str(&format!(
                            "__{tag}{suffix}-{}",
                            escape(&codec::decode(atom)?)
                        ));
                        if payload.len() > limit {
                            return Ok(None);
                        }
                    }
                }
            }
            (key, value) => {
                let tag = if key == "bid_match" { "match" } else { key };
                let value = if key == "sort" {
                    value.replace('_', "-")
                } else {
                    escape(value)
                };
                payload.push_str(&format!("__{tag}-{value}"));
            }
        }
        if payload.len() > limit {
            return Ok(None);
        }
    }
    Ok(Some(payload))
}

pub(crate) fn decode(payload: &str) -> Result<String> {
    if !payload
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid());
    }
    let mut tokens = payload.split("__");
    let (kind, subject) = tokens
        .next()
        .and_then(|header| header.split_once('-'))
        .ok_or_else(invalid)?;
    let mut params = form_urlencoded::Serializer::new(String::new());
    params.append_pair("t", kind);
    match (kind, subject) {
        ("market", "asks") => params.append_pair("mode", "ask"),
        ("market", "bids") => params.append_pair("mode", "bid"),
        ("market", "sales") => params.append_pair("mode", "executed"),
        ("gift", slug) if !slug.is_empty() => params.append_pair("gift", slug),
        ("portfolio", user) if !user.is_empty() => params.append_pair("user", user),
        _ => return Err(invalid()),
    };
    let mut groups = BTreeMap::<&str, Vec<String>>::new();
    let mut seen = BTreeSet::new();
    for token in tokens {
        let (tag, value) = token
            .split_once('-')
            .filter(|(_, v)| !v.is_empty())
            .ok_or_else(invalid)?;
        let value = codec::decode(&value.replace('_', "%"))?;
        let group = tag.strip_suffix('i').unwrap_or(tag);
        if matches!(group, "c" | "m" | "b" | "s" | "n") {
            if kind == "gift"
                || matches!(group, "c" | "n") && groups.contains_key(group)
                || group == "n"
                    && (tag != "n" || !value.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            {
                return Err(invalid());
            }
            let reference = if group == "n" {
                value
            } else if tag == group {
                codec::encode(&format!("{}{}", alias_prefix(group), value))
            } else {
                codec::encode(&value)
            };
            groups.entry(group).or_default().push(reference);
        } else {
            if !matches!(
                tag,
                "currency" | "venue" | "match" | "sort" | "min" | "max" | "from" | "until" | "gift"
            ) || !seen.insert(tag)
                || kind == "gift" && tag != "currency"
            {
                return Err(invalid());
            }
            let key = if tag == "match" { "bid_match" } else { tag };
            let value = if tag == "sort" {
                value.replace('-', "_")
            } else {
                value
            };
            params.append_pair(key, &value);
        }
    }
    if kind != "gift" {
        let filters = groups
            .into_iter()
            .map(|(tag, refs)| format!("{tag}={}", refs.join(",")))
            .collect::<Vec<_>>()
            .join("|");
        params.append_pair("f", &filters);
    }
    Ok(params.finish())
}
