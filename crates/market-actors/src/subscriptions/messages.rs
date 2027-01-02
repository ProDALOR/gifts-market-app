use super::DataWatch;
use actix::Message;
use tonic::Status;
#[derive(Message)]
#[rtype(result = "Result<DataWatch,Status>")]
pub(crate) struct SubscribeCatalog(pub Vec<market_gifts_hub::input::CollectionRef>);

#[derive(Message)]
#[rtype(result = "Result<DataWatch,crate::error::DataError>")]
pub(crate) struct WatchOrders {
    pub request: crate::query::OrderQuery,
    pub read: market_replica::RangeRequest,
    pub cancel: tokio_util::sync::CancellationToken,
}
