//! Registration, batch selection and cache isolation use the same policy boundary.
use crate::*;
use market_gifts::CurrencyId;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct DelayedAskFloor;
impl Strategy for DelayedAskFloor {
    type Input = SelectionInput;
    type Output = FloorValuation;
    const ID: &'static str = AskFloor::ID;
    const NAME: &'static str = AskFloor::NAME;
    const DESCRIPTION: &'static str = AskFloor::DESCRIPTION;
    const DOCUMENTATION: &'static str = AskFloor::DOCUMENTATION;
    const DISPLAY: DisplayDefinition = AskFloor::DISPLAY;
    const SNAPSHOT: SnapshotPolicy = SnapshotPolicy::Delayed { seconds: 1 };
    fn evaluate(
        &self,
        input: &Self::Input,
        context: &ValuationContext<'_>,
    ) -> Result<Self::Output, ValuationError> {
        AskFloor.evaluate(input, context)
    }
}

async fn wait_capture(reader: &market_replica::ReplicaReader, generation: u64) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if reader
                .snapshot_for(SnapshotPolicy::Delayed { seconds: 0 })
                .is_ok_and(|read| read.reader.generation().unwrap() == generation)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("capture worker made progress");
}
fn floor(value: StrategyValuation) -> String {
    match value {
        StrategyValuation::AskFloor(value) => value.value().unwrap().as_str().to_owned(),
        _ => panic!("expected ask floor"),
    }
}

#[tokio::test]
async fn delayed_requests_share_one_minute_reference_and_batches_keep_their_selection() {
    use super::context::ValuationSession;
    let (_dir, mut writer) = crate::gift_floor::tests::book();
    let reader = writer.reader();
    let runtime =
        market_replica::ReadRuntime::new(reader.clone(), 2, CancellationToken::new()).unwrap();
    let source = ValuationSource::new(runtime.handle());
    let books = crate::floors::BookCache::default();
    let currency: CurrencyId = "GRAM".into();
    let target = Arc::new(ResolvedTarget::Selection {
        collection_id: "gift".into(),
        criteria: Default::default(),
    });
    let delayed = crate::strategy::Registration::for_test::<DelayedAskFloor>();
    let live = crate::strategy::registration(AskFloor::ID).unwrap();
    let stop = CancellationToken::new();
    let worker = reader
        .snapshot_history(market_replica::SnapshotHistoryConfig {
            interval: Duration::from_millis(50),
            ..Default::default()
        })
        .unwrap();
    let job = tokio::spawn(worker.run(stop.clone()));
    let initial = source.snapshot().unwrap();
    let mut warming = ValuationSession::new(&initial, &books);
    let failure = warming
        .evaluate(&delayed, target.clone(), None, &currency)
        .unwrap_err();
    assert_eq!(failure.code(), ValuationErrorCode::NotEnoughData);
    let missing = warming.into_reads(&["gift".into()]).unwrap();
    assert!(missing.deadline <= tokio::time::Instant::now() + Duration::from_secs(5));
    wait_capture(&reader, reader.generation().unwrap()).await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    writer
        .apply(market_hub_protocol::wire::Batch {
            cursor: "cheaper".into(),
            changes: vec![crate::gift_floor::tests::ask(
                "new", "m", "b", "1", 9000, None,
            )],
        })
        .unwrap();
    let current = source.snapshot().unwrap();
    let mut session = ValuationSession::new(&current, &books);
    assert_eq!(
        floor(
            session
                .evaluate(live, target.clone(), None, &currency)
                .unwrap()
        ),
        "1"
    );
    assert_eq!(
        floor(
            session
                .evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "3"
    );
    let historical = current.select(DelayedAskFloor::SNAPSHOT).unwrap();
    wait_capture(&reader, reader.generation().unwrap()).await;
    let newer = source.snapshot().unwrap();
    let mut next = ValuationSession::new(&newer, &books);
    assert_eq!(
        floor(
            next.evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "3",
        "new requests reuse the reference until its deadline"
    );
    assert_eq!(
        books
            .preparations
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    let reads = next.into_reads(&["gift".into()]).unwrap();
    crate::test_support::refresh_interval().await;
    let refreshed = source.snapshot().unwrap();
    let mut next = ValuationSession::new(&refreshed, &books);
    assert_eq!(
        floor(
            next.evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "1"
    );
    assert_eq!(
        books
            .preparations
            .load(std::sync::atomic::Ordering::Relaxed),
        3
    );
    assert!(reads.current(&refreshed).unwrap().is_none());
    session.clear_group();
    assert_eq!(
        floor(
            session
                .evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "3",
        "a batch keeps its chosen view after another request refreshes the shared reference"
    );
    assert_eq!(
        historical.identity().unwrap(),
        current
            .select(DelayedAskFloor::SNAPSHOT)
            .unwrap()
            .identity()
            .unwrap()
    );
    assert_eq!(
        refreshed
            .select(DelayedAskFloor::SNAPSHOT)
            .unwrap()
            .identity()
            .unwrap()
            .generation(),
        reader.generation().unwrap(),
        "an older queued read cannot replace the newer reference"
    );
    stop.cancel();
    job.await.unwrap().unwrap();
    runtime.shutdown().await;
}

#[tokio::test]
async fn expiry_is_sampled_at_the_shared_historical_refresh_even_without_new_publications() {
    use super::context::ValuationSession;
    let (_dir, mut writer) = crate::gift_floor::tests::book();
    writer
        .apply(market_hub_protocol::wire::Batch {
            cursor: "expiring".into(),
            changes: vec![crate::gift_floor::tests::ask(
                "expiring",
                "m",
                "b",
                "1",
                9000,
                Some(jiff::Timestamp::now().as_millisecond() + 500),
            )],
        })
        .unwrap();
    let reader = writer.reader();
    let runtime =
        market_replica::ReadRuntime::new(reader.clone(), 2, CancellationToken::new()).unwrap();
    let source = ValuationSource::new(runtime.handle());
    let stop = CancellationToken::new();
    let job = tokio::spawn(
        reader
            .snapshot_history(market_replica::SnapshotHistoryConfig {
                interval: Duration::from_millis(50),
                ..Default::default()
            })
            .unwrap()
            .run(stop.clone()),
    );
    wait_capture(&reader, reader.generation().unwrap()).await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    let books = crate::floors::BookCache::default();
    let currency = "GRAM".into();
    let target = Arc::new(ResolvedTarget::Selection {
        collection_id: "gift".into(),
        criteria: Default::default(),
    });
    let delayed = crate::strategy::Registration::for_test::<DelayedAskFloor>();
    let snapshot = source.snapshot().unwrap();
    let mut session = ValuationSession::new(&snapshot, &books);
    assert_eq!(
        floor(
            session
                .evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "1"
    );
    assert_eq!(
        floor(
            session
                .evaluate(
                    crate::strategy::registration(AskFloor::ID).unwrap(),
                    target.clone(),
                    None,
                    &currency
                )
                .unwrap()
        ),
        "3"
    );
    let identity = snapshot
        .select(DelayedAskFloor::SNAPSHOT)
        .unwrap()
        .identity()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(650)).await;
    let newer = source.snapshot().unwrap();
    let mut session = ValuationSession::new(&newer, &books);
    assert_eq!(
        floor(
            session
                .evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "1",
        "the observation/eligibility clock is frozen for the refresh period"
    );
    crate::test_support::refresh_interval().await;
    let refreshed = source.snapshot().unwrap();
    assert_eq!(
        identity,
        refreshed
            .select(DelayedAskFloor::SNAPSHOT)
            .unwrap()
            .identity()
            .unwrap()
    );
    let mut session = ValuationSession::new(&refreshed, &books);
    assert_eq!(
        floor(
            session
                .evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "3",
        "eligibility advances even when the publication identity is unchanged"
    );
    let mut older = ValuationSession::new(&snapshot, &books);
    assert_eq!(
        floor(
            older
                .evaluate(&delayed, target.clone(), None, &currency)
                .unwrap()
        ),
        "1",
        "an older observation cannot reuse future expiry filtering from the same publication"
    );
    let mut current = ValuationSession::new(&refreshed, &books);
    assert_eq!(
        floor(current.evaluate(&delayed, target, None, &currency).unwrap()),
        "3",
        "an older observation cannot replace newer cached statistics"
    );
    stop.cancel();
    job.await.unwrap().unwrap();
    runtime.shutdown().await;
}

#[tokio::test]
async fn dataset_replacement_invalidates_reports_before_the_minute_deadline() {
    let (_dir, mut writer) = crate::gift_floor::tests::book();
    let runtime =
        market_replica::ReadRuntime::new(writer.reader(), 2, CancellationToken::new()).unwrap();
    let source = ValuationSource::new(runtime.handle());
    let books = crate::floors::BookCache::default();
    let input = ValuationQuery {
        target: ValuationTarget::Selection {
            collection_id: "gift".into(),
            criteria: Default::default(),
        },
        currency_id: "GRAM".into(),
        strategies: vec![StrategyId::new(AskFloor::ID).unwrap()],
        period: None,
    }
    .prepare()
    .unwrap();
    let snapshot = source.snapshot().unwrap();
    let previous = super::read::ValuationRead::read(&snapshot, &input, &books, None).unwrap();
    assert!(previous.deadline() > tokio::time::Instant::now());
    let replacement = writer
        .begin_snapshot()
        .unwrap()
        .finish("empty-replacement")
        .unwrap();
    writer.install_snapshot(replacement).unwrap();
    let next = super::read::ValuationRead::read(
        &source.snapshot().unwrap(),
        &input,
        &books,
        Some(&previous),
    );
    assert!(matches!(next, Err(error) if error.code() == ValuationErrorCode::InvalidQuery));
    runtime.shutdown().await;
}
