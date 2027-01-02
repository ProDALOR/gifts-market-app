use super::{
    MarketApi,
    error::{ErrorResponse, Result},
    models::*,
};
use actix_web::{HttpRequest, HttpResponse, web};
#[utoipa::path(get,path="/healthz",tag="Health",summary="Process health",responses((status=200,description="Process is running")))]
pub(crate) async fn health() -> HttpResponse {
    HttpResponse::Ok().finish()
}
#[utoipa::path(get,path="/readyz",tag="Health",summary="Market data readiness",responses((status=200,description="Market data is available"),(status=503,body=ErrorResponse)))]
pub(crate) async fn ready(state: web::Data<MarketApi>) -> Result<HttpResponse> {
    state.ready().await?;
    Ok(HttpResponse::Ok().finish())
}
#[utoipa::path(get,path="/catalog",tag="Catalog",summary="Collections, currencies and venues",description="Discover available gift markets.",responses((status=200,body=GiftCatalog,headers(("ETag"=String,description="Quoted opaque content token; matches catalog.versions.directory without the quotes"))),(status=304,description="Catalog content is unchanged"),(status=429,body=ErrorResponse),(status=503,body=ErrorResponse)))]
pub(crate) async fn catalog(state: web::Data<MarketApi>, req: HttpRequest) -> Result<HttpResponse> {
    let snapshot = state.catalog_snapshot().await?;
    state
        .catalog_responses
        .response(&state, snapshot, &req, GiftCatalog::from)
        .await
}
#[utoipa::path(get,path="/collections/{id}",tag="Catalog",summary="Collection models, backdrops and patterns",description="Models, backdrops and patterns for one collection.",params(("id"=String,Path,description="Gift collection ID")),responses((status=200,body=GiftCollectionCatalog,headers(("ETag"=String,description="Quoted opaque content token; matches the collection entry in catalog.versions without the quotes"))),(status=304,description="Collection content is unchanged"),(status=400,body=ErrorResponse),(status=404,body=ErrorResponse),(status=429,body=ErrorResponse),(status=503,body=ErrorResponse)))]
pub(crate) async fn collection(
    state: web::Data<MarketApi>,
    id: web::Path<market_actors::input::CollectionRef>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    let snapshot = state.collection_snapshot(id.into_inner()).await?;
    state
        .catalog_responses
        .response(&state, snapshot, &req, GiftCollectionCatalog::from)
        .await
}
#[utoipa::path(post,path="/valuations/query",tag="Valuations",summary="Evaluate explicit valuation strategies",description="Choose strategy IDs and input requirements from /valuations/strategies. Supply a catalog, selection or gift target. Strategies share a pinned view per observation policy. Gift Floor uses asks observed at least 60 seconds earlier. Live strategies can reuse cached results until their refresh deadline. Use valuation.watch for updates. Unknown or repeated IDs and unused periods fail the request. Each strategy returns typed data or an error, plus its definition revision. See the strategy catalog for formatting, formulas and sample requirements.",request_body=market_valuation::ValuationQuery,responses((status=200,body=crate::valuation::ValuationResponse),(status=400,body=ErrorResponse),(status=404,body=ErrorResponse),(status=429,body=ErrorResponse),(status=503,body=ErrorResponse)))]
pub(crate) async fn valuation(
    state: web::Data<MarketApi>,
    query: web::Json<market_valuation::ValuationQuery>,
) -> Result<HttpResponse> {
    let report = state.valuation(query.into_inner()).await?;
    state
        .json_response(move |writer| {
            serde_json::to_writer(
                writer,
                &crate::valuation::ValuationResponse::from(report.as_ref()),
            )
        })
        .await
}
#[utoipa::path(post,path="/valuations/batch",tag="Valuations",summary="Evaluate a batch of typed valuation queries",description="Accepts 1..100 ordinary valuation queries. Results preserve input order, including duplicates and independent errors. Queries share one pinned view per observation policy and reuse collection and currency preparations. Slug resolution uses the configured resolver with at most two in flight. Strategy outputs and contract revisions match /valuations/query. A batch has a 30-second service deadline, shared read admission and cancellation; HTTP and WebSocket limits still apply. Portfolio valuation uses the same batch engine internally without producing full per-gift strategy reports.",request_body=market_valuation::ValuationBatchQuery,responses((status=200,body=crate::valuation::ValuationBatchResponse),(status=400,body=ErrorResponse),(status=429,body=ErrorResponse),(status=503,body=ErrorResponse)))]
pub(crate) async fn valuation_batch(
    state: web::Data<MarketApi>,
    query: web::Json<market_valuation::ValuationBatchQuery>,
) -> Result<HttpResponse> {
    let report = state.valuation_batch(query.into_inner()).await?;
    state
        .json_response(move |writer| {
            serde_json::to_writer(
                writer,
                &crate::valuation::ValuationBatchResponse::from(report.as_ref()),
            )
        })
        .await
}
#[utoipa::path(post,path="/orders/query",tag="Orders",summary="Read a latest or frozen ordered slice",description="Latest is the default and retains no view. Set view.kind to snapshot to open or reuse a snapshot lease. Ordering keys are portable across latest, frozen and WebSocket reads. The server enforces read budgets. Expired leases return restart_read.",request_body=GiftOrderQuery,responses((status=200,body=crate::orders::OrderReadResponse),(status=400,body=ErrorResponse),(status=409,body=ErrorResponse),(status=429,body=ErrorResponse),(status=503,body=ErrorResponse)))]
pub(crate) async fn read_orders(
    state: web::Data<MarketApi>,
    query: web::Json<GiftOrderQuery>,
) -> Result<HttpResponse> {
    let (body, lease) = state
        .encode_order_read(query.into_inner(), |writer, read| {
            serde_json::to_writer(writer, &read)
        })
        .await?;
    Ok(match lease {
        Some(lease) => {
            // Keep ownership if Actix discards the response before pulling its body.
            let size = body.len() as u64;
            let data = futures_util::stream::once(async move {
                lease.commit();
                Ok::<_, std::convert::Infallible>(body)
            });
            crate::http::json(actix_web::body::SizedStream::new(size, data))
        }
        None => crate::http::json(body),
    })
}
#[utoipa::path(delete,path="/orders/snapshots/{id}",tag="Orders",summary="Release a frozen read",params(("id"=market_gifts::ReadSnapshotId,Path)),responses((status=204,description="Released or already expired"),(status=400,body=ErrorResponse),(status=503,body=ErrorResponse)))]
pub(crate) async fn release_read(
    state: web::Data<MarketApi>,
    id: web::Path<market_gifts::ReadSnapshotId>,
) -> Result<HttpResponse> {
    state.release_read_snapshot(id.into_inner()).await?;
    Ok(HttpResponse::NoContent().finish())
}

/// Register endpoints in an embedding Actix app. The embedder owns transport policy
/// and middleware; `ApiServer` installs deadlines, origins and security headers.
pub fn configure(cfg: &mut web::ServiceConfig) {
    configure_with_limit(cfg, crate::config::ApiLimits::default().json_bytes);
}
pub(crate) fn configure_with_limit(cfg: &mut web::ServiceConfig, json_bytes: usize) {
    crate::error::configure_extractors(cfg, json_bytes);
    cfg.route(
        "/valuations/strategies",
        web::get().to(crate::valuation::strategies),
    )
    .route(
        "/valuations/strategies/{strategy}/documentation",
        web::get().to(crate::valuation::documentation),
    )
    .route("/feed/query", web::post().to(crate::feed::query))
    .route("/portfolios/query", web::post().to(crate::portfolio::read))
    .route(
        "/portfolios/{user_id}",
        web::get().to(crate::portfolio::query),
    )
    .route(
        "/portfolios/{user_id}/refresh",
        web::post().to(crate::portfolio::refresh),
    )
    .route("/healthz", web::get().to(health))
    .route("/readyz", web::get().to(ready))
    .route("/catalog", web::get().to(catalog))
    .route("/collections/{id}", web::get().to(collection))
    .service(web::resource("/orders/query").route(web::post().to(read_orders)))
    .service(web::resource("/orders/snapshots/{id}").route(web::delete().to(release_read)))
    .route("/valuations/query", web::post().to(valuation))
    .route("/valuations/batch", web::post().to(valuation_batch))
    .service(
        web::resource("/media/{kind}/{id}/{variant:preview}")
            .wrap(actix_web::middleware::Compress::default())
            .route(web::get().to(crate::media::get)),
    )
    .route(
        "/media/{kind}/{id}/{variant}",
        web::get().to(crate::media::get),
    )
    .route("/ws", web::get().to(crate::websocket::connect))
    .route("/openapi.json", web::get().to(crate::schema::schema))
    .route("/asyncapi.json", web::get().to(crate::schema::async_schema));
    #[cfg(feature = "miniapp")]
    cfg.configure(crate::miniapp::configure);
}
