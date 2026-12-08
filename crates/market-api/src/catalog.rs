//! HTTP presentation of catalog data. Domain media references never contain routes.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use market_gifts as gifts;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use utoipa::ToSchema;
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GiftMedia {
    pub thumbnail_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub animation_url: Option<String>,
}
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GiftCollection {
    pub id: gifts::CollectionId,
    pub name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<gifts::GiftAlias>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<gifts::CollectionSlug>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<GiftMedia>,
}
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GiftModel {
    pub id: gifts::ModelId,
    pub name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<gifts::GiftAlias>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<GiftMedia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rarity: Option<gifts::GiftRarity>,
}
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GiftPattern {
    pub id: gifts::PatternId,
    pub name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<gifts::GiftAlias>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<GiftMedia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rarity: Option<gifts::GiftRarity>,
}
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GiftCatalog {
    pub backdrops: Arc<Vec<gifts::GiftBackdrop>>,
    pub patterns: Arc<Vec<GiftPattern>>,
    pub collections: Arc<Vec<GiftCollection>>,
    pub venues: Arc<Vec<gifts::Venue>>,
    pub currencies: Arc<Vec<gifts::Currency>>,
    pub books: Arc<Vec<gifts::GiftBook>>,
}
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GiftCollectionCatalog {
    pub collection: GiftCollection,
    pub models: Arc<Vec<GiftModel>>,
    pub backdrops: Arc<Vec<gifts::GiftBackdrop>>,
    pub patterns: Arc<Vec<GiftPattern>>,
}
impl From<gifts::GiftMedia> for GiftMedia {
    fn from(value: gifts::GiftMedia) -> Self {
        let (kind, id, animated) = match value.target {
            gifts::MediaTarget::Model(id) => ("models", id.to_string(), true),
            gifts::MediaTarget::Pattern(id) => ("patterns", id.to_string(), false),
        };
        const COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
            .remove(b'.')
            .remove(b'-')
            .remove(b'_')
            .remove(b'~');
        let id = percent_encoding::utf8_percent_encode(&id, COMPONENT);
        let base = format!("/media/{kind}/{id}");
        let thumbnail_url = format!("{base}/thumbnail");
        let animation_url = animated.then(|| format!("{base}/animation"));
        let preview_url =
            animated.then(|| format!("{base}/preview?v={}", market_media::PREVIEW_VERSION));
        Self {
            thumbnail_url,
            animation_url,
            preview_url,
        }
    }
}
impl From<gifts::GiftCollection> for GiftCollection {
    fn from(value: gifts::GiftCollection) -> Self {
        Self {
            aliases: value.aliases,
            id: value.id,
            slug: value.slug,
            name: value.name,
            preview: value.preview.map(Into::into),
        }
    }
}
impl From<&gifts::GiftModel> for GiftModel {
    fn from(value: &gifts::GiftModel) -> Self {
        Self {
            id: value.id.clone(),
            name: value.name.clone(),
            aliases: value.aliases.clone(),
            media: value.media.clone().map(Into::into),
            rarity: value.rarity,
        }
    }
}
impl From<&gifts::GiftPattern> for GiftPattern {
    fn from(value: &gifts::GiftPattern) -> Self {
        Self {
            id: value.id.clone(),
            name: value.name.clone(),
            aliases: value.aliases.clone(),
            media: value.media.clone().map(Into::into),
            rarity: value.rarity,
        }
    }
}
impl From<gifts::GiftCatalog> for GiftCatalog {
    fn from(value: gifts::GiftCatalog) -> Self {
        Self {
            backdrops: value.backdrops,
            patterns: value
                .patterns
                .iter()
                .map(|pattern| GiftPattern {
                    rarity: None,
                    ..GiftPattern::from(pattern)
                })
                .collect::<Vec<_>>()
                .into(),
            collections: value
                .collections
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>()
                .into(),
            venues: value.venues,
            currencies: value.currencies,
            books: value.books,
        }
    }
}
impl From<gifts::GiftCollectionCatalog> for GiftCollectionCatalog {
    fn from(value: gifts::GiftCollectionCatalog) -> Self {
        Self {
            collection: value.collection.into(),
            models: value
                .models
                .iter()
                .map(GiftModel::from)
                .collect::<Vec<_>>()
                .into(),
            patterns: value
                .patterns
                .iter()
                .map(GiftPattern::from)
                .collect::<Vec<_>>()
                .into(),
            backdrops: value.backdrops,
        }
    }
}
/// Internal representation namespace; update if URL/JSON mapping changes.
const REPRESENTATION: &[u8] = b"gift-catalog:optional-media\0";
/// A stable 128-bit cache validator; tokens are opaque and provide no authentication.
pub(crate) fn revision(domain: &str) -> String {
    revision_for_preview(domain, market_media::PREVIEW_VERSION)
}

fn revision_for_preview(domain: &str, preview_version: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(REPRESENTATION);
    hash.update(preview_version.as_bytes());
    hash.update(b"\0");
    hash.update(domain);
    let digest = hash.finalize();
    URL_SAFE_NO_PAD.encode(&digest[..16])
}
pub(crate) fn versions(
    mut value: market_actors::input::CatalogVersions,
) -> market_actors::input::CatalogVersions {
    value.directory = revision(&value.directory);
    for version in value.collections.values_mut().flatten() {
        *version = revision(version);
    }
    value
}

/// Only encoded representations are retained here. The catalog actor owns data revisions.
#[derive(Default)]
pub(crate) struct CatalogResponses {
    cache: std::sync::Mutex<EncodedCatalog>,
    // A fixed number of gates coalesces cold reads without retaining keys for waiters.
    encoding: [tokio::sync::Mutex<()>; 8],
}

#[derive(Default)]
struct EncodedCatalog {
    entries: std::collections::VecDeque<(String, actix_web::web::Bytes)>,
    bytes: usize,
}
impl EncodedCatalog {
    fn get(&mut self, etag: &str) -> Option<actix_web::web::Bytes> {
        let index = self.entries.iter().position(|(key, _)| key == etag)?;
        let entry = self
            .entries
            .remove(index)
            .expect("located catalog response");
        let body = entry.1.clone();
        self.entries.push_back(entry);
        Some(body)
    }

    fn insert(&mut self, etag: &str, body: actix_web::web::Bytes, budget: usize) {
        const MAX_ENTRIES: usize = 32;
        if body.len() > budget {
            return;
        }
        while self.entries.len() >= MAX_ENTRIES || self.bytes + body.len() > budget {
            let (_, removed) = self
                .entries
                .pop_front()
                .expect("cache can fit the response");
            self.bytes -= removed.len();
        }
        self.bytes += body.len();
        self.entries.push_back((etag.to_owned(), body));
    }
}

impl CatalogResponses {
    pub(crate) async fn response<T, U>(
        &self,
        market: &crate::MarketApi,
        snapshot: market_actors::CatalogSnapshot<T>,
        request: &actix_web::HttpRequest,
        present: impl FnOnce(T) -> U + Send + 'static,
    ) -> crate::error::Result<actix_web::HttpResponse>
    where
        T: Send + 'static,
        U: Serialize,
    {
        let token = revision(&snapshot.revision);
        let etag = format!("\"{token}\"");
        let (mut response, unchanged) = crate::http::conditional(request, &etag, "no-cache");
        if unchanged {
            return Ok(response.finish());
        }
        let body = self
            .body(market, token.as_bytes()[0], &etag, move |writer| {
                serde_json::to_writer(writer, &present(snapshot.data))
            })
            .await?;
        Ok(response.content_type("application/json").body(body))
    }

    async fn body(
        &self,
        market: &crate::MarketApi,
        bucket: u8,
        etag: &str,
        serialize: impl FnOnce(&mut crate::encoding::ResponseWriter) -> serde_json::Result<()>
        + Send
        + 'static,
    ) -> crate::error::Result<actix_web::web::Bytes> {
        if let Some(body) = self.cache.lock().expect("catalog response cache").get(etag) {
            return Ok(body);
        }
        let _encode = self.encoding[usize::from(bucket) % self.encoding.len()]
            .lock()
            .await;
        if let Some(body) = self.cache.lock().expect("catalog response cache").get(etag) {
            return Ok(body);
        }
        let body = market.encode_response(serialize).await?;
        self.cache.lock().expect("catalog response cache").insert(
            etag,
            body.clone(),
            8 * 1024 * 1024,
        );
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_url_version_changes_catalog_validators_without_a_data_change() {
        assert_eq!(
            revision("same-catalog"),
            revision_for_preview("same-catalog", market_media::PREVIEW_VERSION)
        );
        assert_ne!(
            revision_for_preview("same-catalog", "1"),
            revision_for_preview("same-catalog", "2")
        );
    }

    #[test]
    fn encoded_catalog_evicts_least_recently_used_bodies_within_its_byte_budget() {
        use actix_web::web::Bytes;
        let mut cache = EncodedCatalog::default();
        cache.insert("first", Bytes::from_static(b"old"), 6);
        cache.insert("second", Bytes::from_static(b"two"), 6);
        assert_eq!(cache.get("first").unwrap(), b"old".as_slice());
        cache.insert("third", Bytes::from_static(b"new"), 6);
        assert!(cache.get("second").is_none());
        assert!(cache.get("first").is_some());
        assert!(cache.get("third").is_some());
        cache.insert("oversize", Bytes::from_static(b"too large"), 6);
        assert!(cache.get("oversize").is_none());
        assert_eq!(cache.bytes, 6);
    }

    #[test]
    fn catalog_presentation_preserves_numeric_and_craft_rarity_for_all_traits() {
        let percentage = gifts::GiftRarity::Percentage {
            permille: 5.try_into().unwrap(),
        };
        let data = GiftCollectionCatalog::from(gifts::GiftCollectionCatalog {
            collection: gifts::GiftCollection {
                aliases: Default::default(),
                id: "gift".into(),
                name: "Gift".into(),
                slug: None,
                preview: None,
            },
            models: vec![gifts::GiftModel {
                aliases: Default::default(),
                id: "model".into(),
                name: "Model".into(),
                media: None,
                rarity: Some(percentage),
            }]
            .into(),
            backdrops: vec![gifts::GiftBackdrop {
                aliases: Default::default(),
                id: "backdrop".into(),
                name: "Backdrop".into(),
                palette: None,
                rarity: Some(gifts::GiftRarity::Epic),
            }]
            .into(),
            patterns: vec![gifts::GiftPattern {
                aliases: Default::default(),
                id: "pattern".into(),
                name: "Pattern".into(),
                media: None,
                rarity: None,
            }]
            .into(),
        });
        let json = serde_json::to_value(data).unwrap();
        assert_eq!(
            json["collection"],
            serde_json::json!({"id":"gift","name":"Gift"})
        );
        assert!(json["models"][0].get("media").is_none());
        assert!(json["patterns"][0].get("media").is_none());
        assert_eq!(
            json["models"][0]["rarity"],
            serde_json::json!({"kind":"percentage","permille":5})
        );
        assert_eq!(
            json["backdrops"][0]["rarity"],
            serde_json::json!({"kind":"epic"})
        );
        assert!(json["patterns"][0].get("rarity").is_none());
    }
    #[test]
    fn revisions_are_short_stable_opaque_tokens_derived_from_the_full_content_version() {
        assert_eq!(
            revision_for_preview("content", "5"),
            "q9DtfyxoKTlpqdKGOG3d0w"
        );
        assert_ne!(
            revision_for_preview("content", "5"),
            "fLSqklcbw90OUQpO60E5eA",
            "Omitting unavailable catalog fields invalidates earlier ETags and watch tokens"
        );
        let original = "0".repeat(64);
        let mut changed = original.clone();
        changed.replace_range(63.., "1");
        assert_ne!(revision(&original), revision(&changed));
        for domain in ["content", original.as_str(), changed.as_str()] {
            let token = revision(domain);
            assert_eq!(token.len(), 22);
            assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 16);
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            );
        }
        let versions = versions(market_actors::input::CatalogVersions {
            directory: "content".into(),
            collections: [
                ("gift".into(), Some(original.clone())),
                ("missing".into(), None),
            ]
            .into(),
        });
        assert_eq!(versions.directory, revision("content"));
        assert_eq!(
            versions.collections[&market_actors::input::CollectionRef::from("gift")],
            Some(revision(&original))
        );
        assert_eq!(
            versions.collections[&market_actors::input::CollectionRef::from("missing")],
            None
        );
    }

    #[test]
    fn http_media_urls_are_encoded_by_the_presentation_layer() {
        let model = GiftMedia::from(gifts::GiftMedia {
            target: gifts::MediaTarget::Model(gifts::ModelId::new("a/b?#💎").unwrap()),
        });
        assert_eq!(
            model.thumbnail_url,
            "/media/models/a%2Fb%3F%23%F0%9F%92%8E/thumbnail"
        );
        assert_eq!(
            model.preview_url,
            Some(format!(
                "{}/preview?v={}",
                model.thumbnail_url.trim_end_matches("/thumbnail"),
                market_media::PREVIEW_VERSION
            ))
        );
        assert_eq!(
            model.animation_url,
            Some(format!(
                "{}/animation",
                model.thumbnail_url.trim_end_matches("/thumbnail")
            ))
        );
        assert!(
            serde_json::to_value(&model)
                .unwrap()
                .get("placeholder_url")
                .is_none()
        );
        let pattern = GiftMedia::from(gifts::GiftMedia {
            target: gifts::MediaTarget::Pattern("pattern".into()),
        });
        assert_eq!(pattern.thumbnail_url, "/media/patterns/pattern/thumbnail");
        assert!(pattern.animation_url.is_none());
        assert!(pattern.preview_url.is_none());
        let json = serde_json::to_value(pattern).unwrap();
        assert!(json.get("target").is_none());
        assert!(json.get("preview_url").is_none());
        assert!(json.get("animation_url").is_none());
        assert!(json.get("placeholder_url").is_none());
        assert!(json["thumbnail_url"].is_string());
    }
}
