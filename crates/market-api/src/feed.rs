//! Activity presentation reuses the public order DTO in HTTP and WebSocket.
use market_actors::input::{BackdropRef, GiftFilters, PatternRef};
use serde::Serialize;
use utoipa::ToSchema;

pub type FeedQuery = market_feed::FeedQuery<BackdropRef, PatternRef>;

pub(crate) async fn resolve_query(
    data: &market_actors::MarketDataHandle,
    query: FeedQuery,
) -> crate::error::Result<market_feed::FeedQuery> {
    query.validate()?;
    let filters = &query.filters;
    let (backdrops, patterns) = if filters.backdrops.iter().any(BackdropRef::is_alias)
        || filters.patterns.iter().any(PatternRef::is_alias)
    {
        let resolved = data
            .resolve_filters(GiftFilters {
                collection_id: None,
                currency_id: filters
                    .currencies
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "GRAM".into()),
                venue_id: None,
                models: vec![],
                backdrops: filters.backdrops.clone(),
                patterns: filters.patterns.clone(),
                number: None,
                price: None,
            })
            .await?;
        (resolved.backdrops, resolved.patterns)
    } else {
        (
            filters
                .backdrops
                .iter()
                .filter_map(|v| v.as_id().cloned())
                .collect(),
            filters
                .patterns
                .iter()
                .filter_map(|v| v.as_id().cloned())
                .collect(),
        )
    };
    Ok(query.with_resolved_traits(backdrops, patterns))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ActivityResponse<'a> {
    pub id: market_feed::FeedCursor,
    pub kind: market_feed::ActivityKind,
    #[schema(value_type=String,format=DateTime)]
    pub observed_at: jiff::Timestamp,
    pub order: crate::orders::OrderResponse<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_price: Option<&'a market_gifts::Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valuation: Option<&'a market_feed::FeedValuation>,
}
#[derive(Debug, Serialize, ToSchema)]
pub struct FeedResponse<'a> {
    pub events: Vec<ActivityResponse<'a>>,
    pub cursor: market_feed::FeedCursor,
    pub more: bool,
}
impl<'a> From<&'a market_feed::FeedPage> for FeedResponse<'a> {
    fn from(page: &'a market_feed::FeedPage) -> Self {
        Self {
            events: page
                .events
                .iter()
                .map(|event| ActivityResponse {
                    id: event.id,
                    kind: event.kind,
                    observed_at: event.observed_at,
                    order: event.order.as_ref().into(),
                    previous_price: event.previous_price.as_ref(),
                    valuation: page
                        .include_valuation
                        .then(|| event.valuation.get())
                        .flatten(),
                })
                .collect(),
            cursor: page.cursor,
            more: page.more,
        }
    }
}
#[utoipa::path(post,path="/feed/query",operation_id="feed_query",tag="Feed",summary="Read recent observed market activity",description="Bounded process-local activity, not a durable trade journal. Collections, venues, currencies and models use native IDs. Backdrops and symbols also accept catalog aliases across collections. No bound selects the latest matching events. before pages older events using the first event ID; after resumes forward using the returned cursor. Events are chronological. more indicates another page in the requested direction; forward cursors advance through nonmatching changes. Initial/before results return the current forward resume cursor. Expired cursors, source gaps and dataset replacements return 409 restart_read. include_valuation enriches concrete gifts through the delayed gift_floor strategy. Interesting activity also values bids with conditions against the delayed matching ask floor. Sales use execution time. Cold enrichment has a two-second best-effort budget and may be omitted. Price moves publish after a change greater than 2% or after 24 hours since the last published quote. Only explicit executions from the last hour produce sold events. significant_only hides routine changes and removals. interesting_only returns active asks at least 5% below estimate and active bids or sales at least 5% above their reference. The cheapest qualifying active ask wins per gift and currency. The server filters a bounded candidate set before applying limit. Interesting snapshots require valuation without pagination bounds.",request_body=FeedQuery,responses((status=200,body=FeedResponse),(status=400,body=crate::error::ErrorResponse),(status=409,body=crate::error::ErrorResponse),(status=429,body=crate::error::ErrorResponse),(status=503,body=crate::error::ErrorResponse)))]
pub(crate) async fn query(
    state: actix_web::web::Data<crate::MarketApi>,
    query: actix_web::web::Json<FeedQuery>,
) -> crate::error::Result<actix_web::HttpResponse> {
    let page = state.feed_query(query.into_inner()).await?;
    let body = state
        .encode_response(move |writer| serde_json::to_writer(writer, &FeedResponse::from(&page)))
        .await?;
    Ok(actix_web::HttpResponse::Ok()
        .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
        .content_type("application/json")
        .body(body))
}

#[cfg(test)]
mod tests {
    use super::FeedQuery;
    #[test]
    fn feed_schema_defaults_bounds_and_shared_order_payload_match_runtime() {
        use utoipa::OpenApi;
        let schema = serde_json::to_value(crate::ApiDoc::openapi()).unwrap();
        let schemas = &schema["components"]["schemas"];
        let query = &schemas["FeedQuery"];
        let filters_ref = query["properties"]["filters"]["$ref"].as_str().unwrap();
        let filters = &schemas[filters_ref.strip_prefix("#/components/schemas/").unwrap()];
        assert_eq!(filters["properties"]["significant_only"]["default"], false);
        assert_eq!(filters["properties"]["interesting_only"]["default"], false);
        for field in ["backdrops", "patterns"] {
            assert_eq!(filters["properties"][field]["items"]["type"], "string");
            assert_eq!(filters["properties"][field]["maxItems"], 32);
        }
        assert!(
            query
                .get("required")
                .is_none_or(|required| required.as_array().is_some_and(Vec::is_empty))
        );
        assert_eq!(query["properties"]["limit"]["default"], 100);
        assert_eq!(query["properties"]["limit"]["maximum"], 100);
        assert_eq!(query["properties"]["include_valuation"]["default"], true);
        assert_eq!(
            schema["components"]["schemas"]["ActivityResponse"]["properties"]["order"]["$ref"],
            "#/components/schemas/OrderResponse"
        );
        let query: FeedQuery = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(query.limit, 100);
        assert!(query.include_valuation);
        assert!(query.after.is_none());
        let mut ids = std::collections::BTreeSet::new();
        for path in schema["paths"].as_object().unwrap().values() {
            for operation in path.as_object().unwrap().values() {
                if let Some(id) = operation["operationId"].as_str() {
                    assert!(ids.insert(id), "duplicate operation ID {id}");
                }
            }
        }
    }
}
