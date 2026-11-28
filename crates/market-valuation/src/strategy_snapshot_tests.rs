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
async fn strategies_share_delayed_views_but_never_live_statistics_and_warmup_recovers() {
    use market_hub_protocol::wire as w;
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
    let initial = source.snapshot().unwrap();
    let context = ValuationContext::new(&initial, &currency, &books);
    let failure = delayed
        .evaluate(target.clone(), None, &context)
        .unwrap_err();
    assert_eq!(failure.code(), ValuationErrorCode::NotEnoughData);
    assert!(failure.message().contains("Delayed market observations"));
    let missing = context.into_reads().unwrap();
    assert!(missing.deadline <= tokio::time::Instant::now() + Duration::from_secs(5));

    let stop = CancellationToken::new();
    let worker = reader
        .snapshot_history(market_replica::SnapshotHistoryConfig {
            interval: Duration::from_millis(50),
            ..Default::default()
        })
        .unwrap();
    let job = tokio::spawn(worker.run(stop.clone()));
    wait_capture(&reader, reader.generation().unwrap()).await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    writer
        .apply(w::Batch {
            cursor: "cheaper".into(),
            changes: vec![crate::gift_floor::tests::ask(
                "new", "m", "b", "1", 9000, None,
            )],
        })
        .unwrap();
    let current = source.snapshot().unwrap();
    let context = ValuationContext::new(&current, &currency, &books);
    assert_eq!(
        floor(
            crate::strategy::registration(AskFloor::ID)
                .unwrap()
                .evaluate(target.clone(), None, &context)
                .unwrap()
        ),
        "1"
    );
    assert_eq!(
        floor(delayed.evaluate(target.clone(), None, &context).unwrap()),
        "3"
    );
    let historical = current.select(DelayedAskFloor::SNAPSHOT).unwrap();
    let old_generation = historical.generation().unwrap();
    // Completing the delayed request must not replace the ordinary market's cache.
    assert_eq!(
        floor(
            crate::strategy::registration(AskFloor::ID)
                .unwrap()
                .evaluate(target.clone(), None, &context)
                .unwrap()
        ),
        "1"
    );
    assert_eq!(
        books
            .preparations
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    let reads = context.into_reads().unwrap();

    wait_capture(&reader, reader.generation().unwrap()).await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    assert_eq!(
        current
            .select(DelayedAskFloor::SNAPSHOT)
            .unwrap()
            .generation()
            .unwrap(),
        old_generation,
        "an entire batch retains one selection"
    );
    let newer = source.snapshot().unwrap();
    let context = ValuationContext::new(&newer, &currency, &books);
    assert_eq!(
        floor(delayed.evaluate(target, None, &context).unwrap()),
        "1",
        "newer delayed observations cannot reuse old statistics within the minute"
    );
    assert_eq!(
        books
            .preparations
            .load(std::sync::atomic::Ordering::Relaxed),
        3
    );
    let mut reads = reads;
    reads.deadline = tokio::time::Instant::now();
    assert!(
        !reads.current(&newer).unwrap(),
        "a due report follows its historical reference"
    );
    stop.cancel();
    job.await.unwrap().unwrap();
    assert!(
        source
            .snapshot()
            .unwrap()
            .select(DelayedAskFloor::SNAPSHOT)
            .is_err()
    );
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

#[tokio::test]
async fn historical_eligibility_uses_capture_time_even_without_a_new_publication() {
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
    let context = ValuationContext::new(&snapshot, &currency, &books);
    assert_eq!(
        floor(delayed.evaluate(target.clone(), None, &context).unwrap()),
        "1",
        "an expired live listing was eligible in this historical observation"
    );
    assert_eq!(
        floor(
            crate::strategy::registration(AskFloor::ID)
                .unwrap()
                .evaluate(target.clone(), None, &context)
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
    assert_eq!(
        identity,
        newer
            .select(DelayedAskFloor::SNAPSHOT)
            .unwrap()
            .identity()
            .unwrap(),
        "no market publication is required for expiry"
    );
    let context = ValuationContext::new(&newer, &currency, &books);
    assert_eq!(
        floor(delayed.evaluate(target, None, &context).unwrap()),
        "3",
        "the historical eligibility clock advances even for the same publication"
    );
    stop.cancel();
    job.await.unwrap().unwrap();
    runtime.shutdown().await;
}
