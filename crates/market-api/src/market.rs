//! Shared HTTP/WebSocket adapter over gift-domain actor capabilities.
use super::{error::Result, models::*};
use market_actors::{DataWatch, MarketDataHandle};
use market_gifts::{MediaTarget, SyncStatus, TelegramDocumentId};
use std::sync::Arc;
use tokio::sync::watch;
#[derive(Clone)]
pub struct MarketApi {
    pub(crate) portfolio: Option<market_portfolio::PortfolioHandle>,
    pub(crate) data: MarketDataHandle,
    valuation: market_valuation::ValuationHandle,
    pub(crate) feed: Option<market_feed::FeedHandle>,
    pub(crate) rates: market_rates::HistoricalRates,
    encoder: Arc<crate::encoding::ResponseEncoder>,
    pub(crate) catalog_responses: Arc<crate::catalog::CatalogResponses>,
    pub(crate) portfolio_reads: Arc<market_portfolio::PortfolioReadCache>,
}
impl MarketApi {
    pub(crate) async fn watch_valuation(
        &self,
        query: market_valuation::ValuationQuery,
    ) -> Result<market_valuation::ValuationWatch> {
        Ok(self.valuation.watch(query).await?)
    }
    pub async fn valuation(
        &self,
        query: market_valuation::ValuationQuery,
    ) -> Result<Arc<market_valuation::ValuationReport>> {
        Ok(self.valuation.query(query).await?)
    }
    pub async fn valuation_batch(
        &self,
        query: market_valuation::ValuationBatchQuery,
    ) -> Result<Arc<market_valuation::ValuationBatchReport>> {
        Ok(self.valuation.batch(query).await?)
    }
    pub(crate) fn status_updates(&self) -> watch::Receiver<SyncStatus> {
        self.data.status_updates()
    }
    pub fn new(data: MarketDataHandle, valuation: market_valuation::ValuationHandle) -> Self {
        Self::with_response_limit(
            data,
            valuation,
            crate::config::ApiLimits::default().response_bytes,
        )
    }
    pub(crate) fn with_response_limit(
        data: MarketDataHandle,
        valuation: market_valuation::ValuationHandle,
        limit: usize,
    ) -> Self {
        Self {
            data,
            valuation,
            portfolio: None,
            feed: None,
            rates: Default::default(),
            portfolio_reads: Default::default(),
            encoder: Arc::new(crate::encoding::ResponseEncoder::new(limit)),
            catalog_responses: Default::default(),
        }
    }
    pub fn with_feed(mut self, feed: market_feed::FeedHandle) -> Self {
        self.feed = Some(feed);
        self
    }
    pub(crate) async fn feed_query(
        &self,
        query: crate::feed::FeedQuery,
    ) -> Result<market_feed::FeedPage> {
        Ok(self
            .feed
            .as_ref()
            .ok_or_else(|| {
                crate::error::ApiError::unavailable("Activity service is not configured")
            })?
            .query(crate::feed::resolve_query(&self.data, query).await?)
            .await?)
    }
    pub(crate) async fn feed_watch(
        &self,
        query: crate::feed::FeedQuery,
    ) -> Result<market_feed::FeedWatch> {
        Ok(self
            .feed
            .as_ref()
            .ok_or_else(|| {
                crate::error::ApiError::unavailable("Activity service is not configured")
            })?
            .watch(crate::feed::resolve_query(&self.data, query).await?)
            .await?)
    }
    pub fn with_portfolio(mut self, portfolio: market_portfolio::PortfolioHandle) -> Self {
        self.portfolio = Some(portfolio);
        self
    }
    pub(crate) async fn encode_response<F>(&self, serialize: F) -> Result<actix_web::web::Bytes>
    where
        F: FnOnce(&mut crate::encoding::ResponseWriter) -> serde_json::Result<()> + Send + 'static,
    {
        self.encoder.encode(serialize).await
    }
    pub(crate) async fn json_response<F>(&self, serialize: F) -> Result<actix_web::HttpResponse>
    where
        F: FnOnce(&mut crate::encoding::ResponseWriter) -> serde_json::Result<()> + Send + 'static,
    {
        Ok(crate::http::json(self.encode_response(serialize).await?))
    }

    pub(crate) async fn encode_order_read(
        &self,
        query: GiftOrderQuery,
        serialize: impl FnOnce(
            &mut crate::encoding::ResponseWriter,
            crate::orders::OrderReadResponse<'_>,
        ) -> serde_json::Result<()>
        + Send
        + 'static,
    ) -> Result<(
        actix_web::web::Bytes,
        Option<market_actors::ReadSnapshotLease>,
    )> {
        let (read, lease) = self.data.query_orders_for_delivery(query).await?;
        let rates = self.rates.snapshot();
        let body = self
            .encode_response(move |writer| {
                let mut response = crate::orders::OrderReadResponse::from(&read);
                response.orders = response.orders.with_rates(&rates);
                serialize(writer, response)
            })
            .await?;
        Ok((body, lease))
    }

    pub(crate) async fn prepare_response<T: Send + 'static>(
        &self,
        work: impl FnOnce(tokio_util::sync::CancellationToken) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.encoder.prepare(work).await
    }
    pub(crate) async fn watch_orders(
        &self,
        params: market_actors::input::GiftOrderQuery,
    ) -> Result<DataWatch> {
        Ok(self.data.watch_orders(params).await?)
    }
    pub(crate) async fn shutdown(&self) {
        self.encoder.shutdown().await;
    }
    pub async fn ready(&self) -> Result<()> {
        let status = self.data.status().await?;
        if status.ready || status.active_live {
            Ok(())
        } else {
            Err(market_actors::error::DataError::unavailable("Market data is loading").into())
        }
    }
    pub(crate) async fn catalog_snapshot(
        &self,
    ) -> Result<market_actors::CatalogSnapshot<market_gifts::GiftCatalog>> {
        Ok(self.data.catalog_snapshot().await?)
    }
    pub(crate) async fn collection_snapshot(
        &self,
        id: market_actors::input::CollectionRef,
    ) -> Result<market_actors::CatalogSnapshot<market_gifts::GiftCollectionCatalog>> {
        Ok(self.data.collection_snapshot(id).await?)
    }
    pub(crate) async fn subscribe_catalog(
        &self,
        ids: Vec<market_actors::input::CollectionRef>,
    ) -> Result<DataWatch> {
        Ok(self.data.subscribe_catalog(ids).await?)
    }
    pub(crate) async fn media_document(&self, target: MediaTarget) -> Result<TelegramDocumentId> {
        Ok(self.data.media_document(target).await?)
    }
    pub async fn query_orders(&self, query: GiftOrderQuery) -> Result<market_actors::OrderRead> {
        Ok(self.data.query_orders(query).await?)
    }
    pub(crate) async fn release_read_snapshot(
        &self,
        snapshot: market_gifts::ReadSnapshotId,
    ) -> Result<()> {
        Ok(self.data.release_read_snapshot(snapshot).await?)
    }
}
