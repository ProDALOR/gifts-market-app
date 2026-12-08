//! Public visible portfolios. Numeric IDs identify subjects; Telegram still enforces visibility.
use crate::{
    MarketApi,
    error::{ApiError, ErrorCode, Result},
};
use actix_web::{HttpResponse, web};
pub use market_portfolio::PortfolioReadQuery;
use market_portfolio::{PortfolioQuery, PortfolioState, UserId};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Public watches carry progress and complete totals, never the full inventory.
#[derive(Debug, Serialize, ToSchema)]
pub struct PortfolioSummaryResponse<'a> {
    pub user_id: UserId,
    #[serde(flatten)]
    pub refresh: PortfolioRefreshState<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory: Option<&'a market_portfolio::InventorySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valuation: Option<PortfolioValuationSummary<'a>>,
}

/// Small refresh update shared by summaries and progress-only frames.
#[derive(Debug, Serialize, ToSchema)]
pub struct PortfolioRefreshState<'a> {
    pub refresh_id: u64,
    pub progress: &'a market_portfolio::PortfolioProgress,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub refresh_after: Option<jiff::Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
}
#[derive(Debug, Serialize, ToSchema)]
pub struct PortfolioValuationSummary<'a> {
    pub version: &'a market_portfolio::PortfolioVersion,
    pub currency_id: &'a market_gifts::CurrencyId,
    #[schema(value_type = String, format = DateTime)]
    pub evaluated_at: jiff::Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub observed_at: Option<jiff::Timestamp>,
    pub stale: bool,
    #[serde(flatten)]
    pub selection: market_portfolio::PortfolioSelection,
}
impl<'a> From<&'a PortfolioState> for PortfolioSummaryResponse<'a> {
    fn from(state: &'a PortfolioState) -> Self {
        Self {
            user_id: state.user_id,
            refresh: state.into(),
            inventory: state.inventory.as_ref(),
            valuation: state.valuation.as_ref().zip(state.version.as_ref()).map(
                |(report, version)| PortfolioValuationSummary {
                    version,
                    currency_id: &report.currency_id,
                    evaluated_at: report.evaluated_at,
                    observed_at: report.observed_at,
                    stale: report.stale,
                    selection: market_portfolio::PortfolioSelection::full(report),
                },
            ),
        }
    }
}
impl<'a> From<&'a PortfolioState> for PortfolioRefreshState<'a> {
    fn from(state: &'a PortfolioState) -> Self {
        Self {
            refresh_id: state.refresh_id,
            progress: &state.progress,
            refresh_after: state.refresh_after,
            error: state.error.as_deref(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PortfolioPageResponse<'a> {
    pub version: &'a market_portfolio::PortfolioVersion,
    pub offset: usize,
    #[schema(max_items = 100)]
    pub items: Vec<PortfolioItemResponse<'a>>,
    pub has_more: bool,
    pub selection: &'a market_portfolio::PortfolioSelection,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PortfolioItemResponse<'a> {
    pub id: &'a market_gifts::GiftId,
    pub slug: &'a market_gifts::GiftSlug,
    pub number: market_gifts::GiftNumber,
    pub relation: market_portfolio::GiftRelation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attributes: Option<PortfolioGiftAttributes<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate: Option<&'a market_gifts::Amount>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PortfolioGiftAttributes<'a> {
    pub collection_id: &'a market_gifts::CollectionId,
    pub traits: &'a market_gifts::GiftTraits,
}

impl<'a> From<&'a market_portfolio::PortfolioPage> for PortfolioPageResponse<'a> {
    fn from(page: &'a market_portfolio::PortfolioPage) -> Self {
        Self {
            version: &page.version,
            offset: page.offset,
            items: page
                .items
                .iter()
                .map(|item| {
                    let gift = &item.gift.gift;
                    PortfolioItemResponse {
                        id: &gift.id,
                        slug: &gift.slug,
                        number: gift.number,
                        relation: item.gift.relation,
                        attributes: item.resolved.as_ref().map(|gift| PortfolioGiftAttributes {
                            collection_id: &gift.collection_id,
                            traits: &gift.traits,
                        }),
                        estimate: item.estimate.as_ref(),
                    }
                })
                .collect(),
            has_more: page.has_more,
            selection: &page.selection,
        }
    }
}

impl From<market_portfolio::PortfolioError> for ApiError {
    fn from(error: market_portfolio::PortfolioError) -> Self {
        use market_portfolio::{InventoryError as I, PortfolioError as E};
        let code = match &error {
            E::NotChecked => ErrorCode::NotFound,
            E::RestartRead => ErrorCode::RestartRead,
            E::Busy | E::Cooldown(_) | E::Inventory(I::RetryAfter(_)) => {
                ErrorCode::CapacityExceeded
            }
            E::InvalidData(_) => ErrorCode::InvalidQuery,
            E::Inventory(I::Forbidden | I::Authorization) => ErrorCode::Forbidden,
            E::TimedOut => ErrorCode::TimedOut,
            _ => ErrorCode::Unavailable,
        };
        let response = Self::new(code, error.to_string());
        match error {
            E::Cooldown(seconds) => response.retry_in(std::time::Duration::from_secs(seconds)),
            E::Inventory(I::RetryAfter(delay)) => response.retry_in(delay),
            _ => response,
        }
    }
}

impl MarketApi {
    fn portfolio_service(&self) -> Result<&market_portfolio::PortfolioHandle> {
        self.portfolio
            .as_ref()
            .ok_or_else(|| ApiError::unavailable("Telegram portfolios are not configured"))
    }
    pub async fn portfolio_state(
        &self,
        query: PortfolioQuery,
    ) -> Result<std::sync::Arc<PortfolioState>> {
        self.portfolio_service()?
            .cached(query)
            .await
            .map_err(Into::into)
    }
    pub async fn portfolio_query(
        &self,
        query: PortfolioReadQuery,
    ) -> Result<market_portfolio::PortfolioPage> {
        query.validate()?;
        let service = self.portfolio_service()?;
        let mut state = match service.cached(query.subject()).await {
            Err(market_portfolio::PortfolioError::NotChecked) if query.version.is_some() => {
                return Err(market_portfolio::PortfolioError::RestartRead.into());
            }
            result => result?,
        };
        if state.valuation.is_none() {
            return Err(ApiError::unavailable("Portfolio is still being checked"));
        }
        let input = market_actors::input::TraitSelection {
            collection_id: query.filters.collection_id,
            models: query.filters.models,
            backdrops: query.filters.backdrops,
            patterns: query.filters.patterns,
        };
        let uses_aliases = input.has_aliases();
        let filters = self.data.resolve_traits(input).await?;
        let mut query = market_portfolio::ResolvedPortfolioReadQuery {
            user_id: query.user_id,
            currency_id: query.currency_id,
            filters: market_portfolio::ResolvedPortfolioFilters {
                collection_id: filters.collection_id,
                models: filters.models,
                backdrops: filters.backdrops,
                patterns: filters.patterns,
                number: query.filters.number,
            },
            sort: query.sort,
            offset: query.offset,
            limit: query.limit,
            version: query.version,
        };
        query.validate()?;
        if uses_aliases {
            use sha2::{Digest, Sha256};
            let base = state
                .version
                .as_ref()
                .ok_or(market_portfolio::PortfolioError::RestartRead)?;
            let base_text: String = base.clone().into();
            let mut digest = Sha256::new();
            digest.update(b"portfolio-alias-selection-v1\0");
            digest.update(base_text.as_bytes());
            digest.update(
                serde_json::to_vec(&query.filters)
                    .map_err(|_| ApiError::unavailable("Cannot encode portfolio selection"))?,
            );
            let mut token = format!("{:x}", digest.finalize());
            token.truncate(32);
            let version = market_portfolio::PortfolioVersion::try_from(token)
                .map_err(|_| ApiError::unavailable("Cannot version portfolio selection"))?;
            if query.offset == 0 && query.version.as_ref() == Some(base) {
                query.version = Some(version.clone());
            }
            let mut selected = state.as_ref().clone();
            selected.version = Some(version);
            state = std::sync::Arc::new(selected);
        }
        let reads = self.portfolio_reads.clone();
        let read = reads.admit(&state, query).await?;
        self.prepare_response(move |stop| {
            reads
                .read_admitted(read, || {
                    if stop.is_cancelled() {
                        Err(market_portfolio::PortfolioError::Stopped)
                    } else {
                        Ok(())
                    }
                })
                .map_err(Into::into)
        })
        .await
    }
    pub async fn portfolio_refresh(
        &self,
        query: PortfolioQuery,
    ) -> Result<std::sync::Arc<PortfolioState>> {
        self.portfolio_service()?
            .refresh(query)
            .await
            .map_err(Into::into)
    }
    pub(crate) async fn portfolio_watch(
        &self,
        query: PortfolioQuery,
    ) -> Result<market_portfolio::PortfolioWatch> {
        self.portfolio_service()?
            .watch(query)
            .await
            .map_err(Into::into)
    }
}
#[utoipa::path(get,path="/portfolios/{user_id}",tag="Portfolios",summary="Portfolio progress and totals without gift rows",params(("user_id"=UserId,Path),CurrencyBody),responses((status=200,body=PortfolioSummaryResponse),(status=400,body=crate::error::ErrorResponse),(status=404,body=crate::error::ErrorResponse),(status=429,body=crate::error::ErrorResponse),(status=503,body=crate::error::ErrorResponse)))]
pub(crate) async fn query(
    state: web::Data<MarketApi>,
    user: web::Path<UserId>,
    currency: web::Query<CurrencyBody>,
) -> Result<HttpResponse> {
    let query = PortfolioQuery {
        user_id: user.into_inner(),
        currency_id: currency.into_inner().currency_id,
    };
    let result = state.portfolio_state(query).await?;
    state
        .json_response(move |writer| {
            serde_json::to_writer(writer, &PortfolioSummaryResponse::from(result.as_ref()))
        })
        .await
}
#[utoipa::path(post,path="/portfolios/{user_id}/refresh",tag="Portfolios",params(("user_id"=UserId,Path)),request_body=CurrencyBody,responses((status=200,body=PortfolioSummaryResponse),(status=400,body=crate::error::ErrorResponse),(status=429,body=crate::error::ErrorResponse),(status=503,body=crate::error::ErrorResponse)))]
pub(crate) async fn refresh(
    state: web::Data<MarketApi>,
    user: web::Path<UserId>,
    body: web::Json<CurrencyBody>,
) -> Result<HttpResponse> {
    let query = PortfolioQuery {
        user_id: user.into_inner(),
        currency_id: body.into_inner().currency_id,
    };
    let result = state.portfolio_refresh(query).await?;
    state
        .json_response(move |writer| {
            serde_json::to_writer(writer, &PortfolioSummaryResponse::from(result.as_ref()))
        })
        .await
}
#[utoipa::path(post,path="/portfolios/query",tag="Portfolios",summary="Page through a filtered and sorted portfolio",description="Defaults to 100 gifts, at most 100 per request. Filters, sorting and selection totals cover the entire inventory. Reuse the returned version for subsequent pages; changed item data returns restart_read. Progress and totals come from portfolio.watch or GET /portfolios/{user_id} without downloading gift rows.",request_body=PortfolioReadQuery,responses((status=200,body=PortfolioPageResponse),(status=400,body=crate::error::ErrorResponse),(status=404,body=crate::error::ErrorResponse),(status=409,body=crate::error::ErrorResponse),(status=429,body=crate::error::ErrorResponse),(status=503,body=crate::error::ErrorResponse)))]
pub(crate) async fn read(
    state: web::Data<MarketApi>,
    query: web::Json<PortfolioReadQuery>,
) -> Result<HttpResponse> {
    let result = state.portfolio_query(query.into_inner()).await?;
    state
        .json_response(move |writer| {
            serde_json::to_writer(writer, &PortfolioPageResponse::from(&result))
        })
        .await
}
#[derive(Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct CurrencyBody {
    pub currency_id: market_gifts::CurrencyId,
}
