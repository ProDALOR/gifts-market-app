use super::*;
use market_hub_protocol::wire as w;
fn order(id: &str, price: &str, mode: i32) -> Arc<w::Entity> {
    Arc::new(w::Entity {
        entity: Some(w::entity::Entity::Order(w::Order {
            id: id.into(),
            book: Some(w::BookKey {
                venue_id: "venue".into(),
                item_type_id: "gift".into(),
                currency_id: "GRAM".into(),
            }),
            mode,
            price: price.into(),
            quantity: "1".into(),
            item_id: Some(format!("gift-{id}")),
            observed_at_ms: 1000,
            executed_at_ms: (mode == 3).then_some(1000),
            ..Default::default()
        })),
    })
}
fn replica() -> (tempfile::TempDir, market_replica::ReplicaWriter) {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = market_replica::ReplicaWriter::open(dir.path(), "feed").unwrap();
    let snapshot = writer.begin_snapshot().unwrap().finish("initial").unwrap();
    writer.install_snapshot(snapshot).unwrap();
    (dir, writer)
}
fn event(id: usize, identity: market_replica::SnapshotIdentity) -> Activity {
    project::activity(
        &market_replica::EntityChange {
            before: None,
            after: Some(order(&id.to_string(), "10", 1)),
        },
        identity,
        tokio::time::Instant::now(),
        1000,
    )
    .unwrap()
}
#[tokio::test(start_paused = true)]
async fn bounded_history_pages_filters_progress_cursors_and_explicit_gaps() {
    let (_dir, writer) = replica();
    let identity = writer.reader().snapshot_identity().unwrap();
    let mut history = history::History::new(FeedConfig {
        max_events: 4,
        ..Default::default()
    });
    for id in 0..4 {
        history.append(event(id, identity));
    }
    let page = history
        .query(&FeedQuery {
            limit: 2,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        page.events
            .iter()
            .map(|e| e.order.id.as_str())
            .collect::<Vec<_>>(),
        ["2", "3"]
    );
    assert!(page.more);
    let older = history
        .query(&FeedQuery {
            before: Some(page.events[0].id),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(older.events.len(), 2);
    assert!(!older.more);
    let start = older.events[0].id;
    let next = history
        .query(&FeedQuery {
            after: Some(start),
            limit: 1,
            ..Default::default()
        })
        .unwrap();
    assert!(next.more);
    assert_eq!(next.cursor, next.events[0].id);
    let filtered = history
        .query(&FeedQuery {
            after: Some(start),
            filters: FeedFilters {
                venues: vec!["other".into()],
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
    assert!(filtered.events.is_empty());
    assert_eq!(filtered.cursor, page.cursor);
    for id in 4..7 {
        history.append(event(id, identity));
    }
    assert!(matches!(
        history.query(&FeedQuery {
            after: Some(start),
            ..Default::default()
        }),
        Err(FeedError::Restart)
    ));
    let current = history.query(&Default::default()).unwrap().cursor;
    tokio::time::advance(Duration::from_secs(1801)).await;
    assert!(
        history
            .query(&Default::default())
            .unwrap()
            .events
            .is_empty()
    );
    history.reset();
    assert!(matches!(
        history.query(&FeedQuery {
            after: Some(current),
            ..Default::default()
        }),
        Err(FeedError::Restart)
    ));
}
#[tokio::test]
async fn classification_does_not_infer_sales_and_deduplicates_executions() {
    let (_dir, writer) = replica();
    let identity = writer.reader().snapshot_identity().unwrap();
    let project = |before, after| {
        project::activity(
            &market_replica::EntityChange { before, after },
            identity,
            tokio::time::Instant::now(),
            1000,
        )
    };
    assert_eq!(
        project(None, Some(order("one", "10", 1))).unwrap().kind,
        ActivityKind::Listed
    );
    let repriced = project(Some(order("one", "10", 1)), Some(order("one", "9", 1))).unwrap();
    assert_eq!(repriced.kind, ActivityKind::Repriced);
    assert_eq!(repriced.previous_price.unwrap().as_str(), "10");
    assert_eq!(
        project(Some(order("one", "10", 1)), None).unwrap().kind,
        ActivityKind::Removed
    );
    assert_eq!(
        project(None, Some(order("one", "10", 2))).unwrap().kind,
        ActivityKind::BidPlaced
    );
    let mut history = history::History::new(Default::default());
    for _ in 0..2 {
        history.append(project(None, Some(order("one", "10", 3))).unwrap());
    }
    assert_eq!(history.query(&Default::default()).unwrap().events.len(), 1);
    let mut observed = (*order("one", "10", 1)).clone();
    let Some(w::entity::Entity::Order(ref mut row)) = observed.entity else {
        panic!()
    };
    row.observed_at_ms = 2000;
    assert!(project(Some(order("one", "10", 1)), Some(Arc::new(observed))).is_none());
}
#[tokio::test]
async fn byte_limits_and_unsupported_targets_cannot_claim_trait_matches() {
    let (_dir, writer) = replica();
    let identity = writer.reader().snapshot_identity().unwrap();
    let mut history = history::History::new(FeedConfig {
        max_bytes: 1,
        ..Default::default()
    });
    history.append(event(1, identity));
    assert!(
        history
            .query(&Default::default())
            .unwrap()
            .events
            .is_empty()
    );
    assert!(serde_json::from_str::<FeedCursor>("\"invalid\"").is_err());
    for text in ["", &"a".repeat(31), &"/".repeat(32), &"a".repeat(33)] {
        assert!(serde_json::from_value::<FeedCursor>(serde_json::json!(text)).is_err());
    }
    let id = FeedCursor {
        epoch: uuid::Uuid::new_v4(),
        sequence: u64::MAX,
    };
    assert_eq!(
        serde_json::from_value::<FeedCursor>(serde_json::to_value(id).unwrap()).unwrap(),
        id
    );
    let query: FeedQuery = FeedQuery {
        limit: 101,
        ..Default::default()
    };
    assert!(query.validate().is_err());
}

#[tokio::test]
async fn watch_initialization_cancellation_capacity_reset_and_shutdown_are_bounded() {
    let (_dir, mut writer) = replica();
    let item = w::Entity {
        entity: Some(w::entity::Entity::ItemType(w::ItemType {
            id: "gift".into(),
            name: "Gift".into(),
            quantity_step: "1".into(),
            attributes: [("tg.model".into(), Default::default())].into(),
            ..Default::default()
        })),
    };
    writer
        .apply(w::Batch {
            cursor: "catalog".into(),
            changes: vec![w::Change {
                change: Some(w::change::Change::Upsert(item)),
            }],
        })
        .unwrap();
    let stop = CancellationToken::new();
    let reads = market_replica::ReadRuntime::new(writer.reader(), 2, stop.child_token()).unwrap();
    let data = market_actors::MarketDataService::start(reads.handle(), 1)
        .await
        .unwrap();
    let (valuation, valuation_task) =
        market_valuation::ValuationHandle::start(&data.arbiter(), reads.handle())
            .await
            .unwrap();
    let service = FeedService::new(
        writer.reader(),
        valuation,
        FeedConfig {
            max_watches: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let change = |id, price| w::Change {
        change: Some(w::change::Change::Upsert((*order(id, price, 1)).clone())),
    };
    writer
        .apply(w::Batch {
            cursor: "before-feed-task".into(),
            changes: vec![change("queued", "1")],
        })
        .unwrap();
    let feed = service.handle;
    let job = tokio::spawn(service.task.run(stop.child_token()));
    let query = FeedQuery {
        include_valuation: false,
        ..Default::default()
    };
    let mut watch = feed.watch(query.clone()).await.unwrap();
    let starting = if watch.current().events.is_empty() {
        tokio::time::timeout(Duration::from_secs(3), watch.changed())
            .await
            .unwrap()
            .unwrap()
    } else {
        watch.current()
    };
    assert_eq!(starting.events.len(), 1);
    assert_eq!(starting.events[0].order.id.as_str(), "queued");
    assert!(matches!(
        feed.watch(query.clone()).await,
        Err(FeedError::Capacity)
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), watch.changed())
            .await
            .is_err()
    );
    writer
        .apply(w::Batch {
            cursor: "listed".into(),
            changes: vec![change("one", "1")],
        })
        .unwrap();
    let page = tokio::time::timeout(Duration::from_secs(3), watch.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].kind, ActivityKind::Listed);
    let cursor = page.cursor;
    drop(watch);
    writer
        .apply(w::Batch {
            cursor: "repriced".into(),
            changes: vec![change("one", "2")],
        })
        .unwrap();
    let mut watch = feed
        .watch(FeedQuery {
            after: Some(cursor),
            ..query.clone()
        })
        .await
        .unwrap();
    if watch.current().events.is_empty() {
        watch.changed().await.unwrap();
    }
    assert_eq!(watch.current().events[0].kind, ActivityKind::Repriced);
    let pending_event = feed
        .0
        .history
        .lock()
        .unwrap()
        .record(event(99, writer.reader().snapshot_identity().unwrap()))
        .unwrap();
    let mut pending = Box::pin(feed.query(FeedQuery::default()));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut pending)
            .await
            .is_err()
    );
    let empty = feed.query(FeedQuery {
        filters: FeedFilters {
            venues: vec!["other".into()],
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), empty)
            .await
            .unwrap()
            .unwrap()
            .events
            .is_empty()
    );
    let replacement = writer.begin_snapshot().unwrap().finish("reset").unwrap();
    writer.install_snapshot(replacement).unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), watch.changed())
            .await
            .unwrap(),
        Err(FeedError::Restart)
    ));
    drop(watch);
    let _ = pending_event.valuation.set(FeedValuation::Unavailable {
        code: market_valuation::ValuationErrorCode::NotEnoughData,
    });
    feed.0.valued.send_replace(());
    assert!(matches!(pending.await, Err(FeedError::Restart)));
    stop.cancel();
    job.await.unwrap().unwrap();
    assert!(matches!(feed.query(query).await, Err(FeedError::Stopped)));
    valuation_task.shutdown().await.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    data.task.run(cancel).await.unwrap();
    reads.shutdown().await;
}

#[tokio::test]
async fn trait_filter_groups_are_shared_for_gifts_and_compatible_bid_conditions() {
    let (_dir, writer) = replica();
    let identity = writer.reader().snapshot_identity().unwrap();
    let option = |id: &str| w::AttributePredicate {
        predicate: Some(w::attribute_predicate::Predicate::Eq(w::AttributeValue {
            value: Some(w::attribute_value::Value::OptionId(id.into())),
        })),
    };
    let make = |bid: bool| {
        let mut row = (*order("one", "10", if bid { 2 } else { 1 })).clone();
        let Some(w::entity::Entity::Order(ref mut raw)) = row.entity else {
            panic!()
        };
        if bid {
            raw.item_id = None;
        }
        raw.attributes = [
            ("tg.model".into(), option("gold")),
            ("tg.backdrop".into(), option("blue")),
        ]
        .into();
        project::activity(
            &market_replica::EntityChange {
                before: None,
                after: Some(Arc::new(row)),
            },
            identity,
            tokio::time::Instant::now(),
            1000,
        )
        .unwrap()
    };
    let gift = make(false);
    let bid = make(true);
    let mut filters = FeedFilters {
        models: vec!["gold".into()],
        backdrops: vec!["blue".into()],
        ..Default::default()
    };
    assert!(filters.matches(&gift));
    assert!(filters.matches(&bid));
    filters.models = vec!["silver".into()];
    assert!(!filters.matches(&gift));
    assert!(!filters.matches(&bid));
    filters.models = vec![];
    filters.backdrops = vec![];
    assert!(filters.matches(&gift));
    assert!(filters.matches(&bid));
}

struct RunningFeed {
    writer: market_replica::ReplicaWriter,
    feed: FeedHandle,
    task: Option<FeedTask>,
    job: Option<tokio::task::JoinHandle<Result<(), FeedError>>>,
    reads: market_replica::ReadRuntime,
    data: market_actors::MarketDataTask,
    valuation: market_valuation::ValuationTask,
    stop: CancellationToken,
    _dir: tempfile::TempDir,
}
impl RunningFeed {
    async fn new(config: FeedConfig) -> Self {
        let (dir, mut writer) = replica();
        writer
            .apply(w::Batch {
                cursor: "catalog".into(),
                changes: vec![collection(true)],
            })
            .unwrap();
        Self::from_writer(dir, writer, config).await
    }

    async fn from_writer(
        dir: tempfile::TempDir,
        writer: market_replica::ReplicaWriter,
        config: FeedConfig,
    ) -> Self {
        let stop = CancellationToken::new();
        let reads =
            market_replica::ReadRuntime::new(writer.reader(), 2, stop.child_token()).unwrap();
        let data = market_actors::MarketDataService::start(reads.handle(), 1)
            .await
            .unwrap();
        let (valuation, valuation_task) =
            market_valuation::ValuationHandle::start(&data.arbiter(), reads.handle())
                .await
                .unwrap();
        let feed = FeedService::new(writer.reader(), valuation, config).unwrap();
        Self {
            writer,
            feed: feed.handle,
            task: Some(feed.task),
            job: None,
            reads,
            data: data.task,
            valuation: valuation_task,
            stop,
            _dir: dir,
        }
    }
    fn start(&mut self) {
        self.job = Some(tokio::spawn(
            self.task.take().unwrap().run(self.stop.child_token()),
        ));
    }
    fn start_with_manual_estimates(&mut self) {
        let mut task = self.task.take().unwrap();
        let stop = self.stop.child_token();
        self.job = Some(tokio::spawn(async move {
            // These filtering tests supply specific estimates independently of pricing.
            let (queue, _pending) = mpsc::channel(4);
            task.ingest(&stop, queue).await
        }));
    }
    fn apply(&mut self, id: &str, changes: Vec<w::Change>) {
        self.writer
            .apply(w::Batch {
                cursor: id.into(),
                changes,
            })
            .unwrap();
    }
    async fn finish(self) {
        self.stop.cancel();
        if let Some(job) = self.job {
            job.await.unwrap().unwrap();
        }
        self.valuation.shutdown().await.unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        self.data.run(stop).await.unwrap();
        self.reads.shutdown().await;
    }
}
fn collection(gift: bool) -> w::Change {
    w::Change {
        change: Some(w::change::Change::Upsert(w::Entity {
            entity: Some(w::entity::Entity::ItemType(w::ItemType {
                id: "gift".into(),
                name: "Collection".into(),
                quantity_step: "1".into(),
                attributes: if gift {
                    [("tg.model".into(), Default::default())].into()
                } else {
                    Default::default()
                },
                ..Default::default()
            })),
        })),
    }
}
fn listing(id: &str, price: &str) -> w::Change {
    w::Change {
        change: Some(w::change::Change::Upsert((*order(id, price, 1)).clone())),
    }
}

#[tokio::test]
async fn first_active_baseline_keeps_feed_cursor_and_buffered_live_activity() {
    let dir = tempfile::tempdir().unwrap();
    let writer = market_replica::ReplicaWriter::open(dir.path(), "active-feed").unwrap();
    let mut rig = RunningFeed::from_writer(dir, writer, Default::default()).await;
    let (send, changes) = broadcast::channel(8);
    rig.task.as_mut().unwrap().changes = changes;
    rig.start_with_manual_estimates();
    let mut watch = rig.feed.watch(FeedQuery::default()).await.unwrap();
    let empty = watch.current().cursor;
    assert!(watch.current().events.is_empty());

    let (_fixture, source) = replica();
    let mut checkpoint = source.reader().change_checkpoint().unwrap();
    let Some(w::change::Change::Upsert(collection)) = collection(true).change else {
        unreachable!()
    };
    send.send(EntityChanges::Baseline {
        checkpoint,
        collections: vec![Arc::new(collection)].into(),
    })
    .unwrap();
    checkpoint.sequence += 1;
    let observed_at_ms = market_replica::now();
    let mut sale = (*order("sale", "12", 3)).clone();
    if let Some(w::entity::Entity::Order(order)) = sale.entity.as_mut() {
        order.executed_at_ms = Some(observed_at_ms);
    }
    let events = [order("ask", "10", 1), order("bid", "9", 2), Arc::new(sale)];
    send.send(EntityChanges::Batch {
        checkpoint,
        observed_at: tokio::time::Instant::now(),
        observed_at_ms,
        changes: events
            .into_iter()
            .map(|row| market_replica::EntityChange {
                before: None,
                after: Some(row),
            })
            .collect(),
    })
    .unwrap();
    let page = tokio::time::timeout(Duration::from_secs(1), watch.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.cursor.epoch, empty.epoch);
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        [
            ActivityKind::Listed,
            ActivityKind::BidPlaced,
            ActivityKind::Sold
        ]
    );
    assert!(
        page.events
            .iter()
            .all(|event| !matches!(event.valuation.get(), Some(FeedValuation::Value { .. })))
    );
    drop(watch);
    rig.finish().await;
}

#[tokio::test(start_paused = true)]
async fn activity_streams_before_estimates_and_highlights_follow_the_ready_value() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.start_with_manual_estimates();
    let mut activity = rig.feed.watch(FeedQuery::default()).await.unwrap();
    let mut highlights = rig
        .feed
        .watch(FeedQuery {
            filters: FeedFilters {
                interesting_only: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    rig.apply("early-listing", vec![listing("early", "9")]);
    let events = tokio::time::timeout(Duration::from_secs(1), activity.changed())
        .await
        .unwrap()
        .unwrap();
    let event = events.events[0].clone();
    assert!(event.valuation.get().is_none());
    assert!(highlights.current().events.is_empty());
    event
        .valuation
        .set(FeedValuation::Value {
            estimate: "10".into(),
            observed_at: event.observed_at,
            discount_percent: "10".into(),
        })
        .unwrap();
    rig.feed.0.valued.send_replace(());
    assert_eq!(highlights.changed().await.unwrap().events[0].id, event.id);
    drop((activity, highlights));
    rig.finish().await;
}

#[tokio::test]
async fn a_full_valuation_queue_keeps_events_readable_without_an_estimate() {
    let rig = RunningFeed::new(Default::default()).await;
    let identity = rig.writer.reader().snapshot_identity().unwrap();
    let (queue, _pending) = mpsc::channel(1);
    let first = Arc::new(event(1, identity));
    let full = Arc::new(event(2, identity));
    rig.feed
        .queue_valuations(&queue, vec![first.clone(), full.clone()], &rig.stop);
    // The two events fit in one valuation batch.
    assert!(first.valuation.get().is_none() && full.valuation.get().is_none());
    let overflow = Arc::new(event(3, identity));
    rig.feed
        .queue_valuations(&queue, vec![overflow.clone()], &rig.stop);
    assert!(matches!(
        overflow.valuation.get(),
        Some(FeedValuation::Unavailable {
            code: market_valuation::ValuationErrorCode::CapacityExceeded
        })
    ));
    rig.finish().await;
}

#[tokio::test]
async fn baseline_does_not_replay_older_catalog_or_order_deliveries() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.apply("not-gift", vec![collection(false)]);
    rig.apply("was-gift", vec![collection(true)]);
    rig.apply("old-listing", vec![listing("old", "5")]);
    rig.apply("no-longer-gift", vec![collection(false)]);
    // Pin the catalog after subscribing, with all four transitions already buffered.
    rig.task.as_mut().unwrap().initial_view = rig.writer.reader().snapshot_if_published().unwrap();
    rig.start();
    let query = FeedQuery {
        include_valuation: false,
        ..Default::default()
    };
    let mut watch = rig.feed.watch(query.clone()).await.unwrap();
    rig.apply("new-gift", vec![collection(true), listing("new", "6")]);
    let _ = tokio::time::timeout(Duration::from_secs(3), watch.changed())
        .await
        .unwrap()
        .unwrap();
    let page = rig.feed.query(query).await.unwrap();
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.order.id.as_str())
            .collect::<Vec<_>>(),
        ["new"]
    );
    drop(watch);
    rig.finish().await;
}

#[tokio::test]
async fn filtered_checkpoints_resume_after_nonmatching_events_and_cancellation() {
    let mut rig = RunningFeed::new(FeedConfig {
        max_events: 2,
        ..Default::default()
    })
    .await;
    rig.start();
    let query = FeedQuery {
        filters: FeedFilters {
            venues: vec!["other".into()],
            ..Default::default()
        },
        include_valuation: false,
        ..Default::default()
    };
    let mut watch = rig.feed.watch(query.clone()).await.unwrap();
    let initial = watch.current().cursor;
    assert!(
        tokio::time::timeout(Duration::from_millis(10), watch.changed())
            .await
            .is_err()
    );
    rig.apply("one", vec![listing("one", "1")]);
    let first = tokio::time::timeout(Duration::from_secs(3), watch.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(first.events.is_empty());
    assert_ne!(first.cursor, initial);
    let resume = first.cursor;
    drop(watch);
    rig.apply(
        "two-three",
        vec![listing("two", "2"), listing("three", "3")],
    );
    let mut resumed = rig
        .feed
        .watch(FeedQuery {
            after: Some(resume),
            ..query
        })
        .await
        .unwrap();
    if resumed.current().cursor == resume {
        resumed.changed().await.unwrap();
    }
    assert!(resumed.current().events.is_empty());
    assert_ne!(
        resumed.current().cursor,
        resume,
        "empty progress must be delivered to reconnecting clients"
    );
    drop(resumed);
    rig.finish().await;
}

#[tokio::test(start_paused = true)]
async fn pruning_expired_executions_precedes_dedup_and_final_cursor_validation() {
    let (_dir, writer) = replica();
    let identity = writer.reader().snapshot_identity().unwrap();
    let sale = || {
        project::activity(
            &market_replica::EntityChange {
                before: None,
                after: Some(order("sale", "1", 3)),
            },
            identity,
            tokio::time::Instant::now(),
            1000,
        )
        .unwrap()
    };
    let mut history = history::History::new(FeedConfig {
        retention: Duration::from_secs(1),
        ..Default::default()
    });
    assert!(history.append(sale()));
    assert!(!history.append(sale()));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(
        history.append(sale()),
        "deduplication covers retained executions only"
    );
    let old = FeedCursor {
        epoch: history.query(&Default::default()).unwrap().cursor.epoch,
        sequence: 0,
    };
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(history.validate_current(old), Err(FeedError::Restart));
}

#[tokio::test]
async fn unchanged_final_state_does_not_drop_intermediate_activity() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.start();
    let query = FeedQuery {
        include_valuation: false,
        ..Default::default()
    };
    let mut watch = rig.feed.watch(query).await.unwrap();
    rig.apply("listed", vec![listing("one", "1")]);
    watch.changed().await.unwrap();
    let delivered = watch.current().events[0].id;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), watch.changed())
            .await
            .is_err()
    );
    assert_eq!(
        watch.current().events.len(),
        1,
        "cancelling an idle poll preserves the delivered page"
    );
    assert_eq!(watch.current().events[0].id, delivered);
    let identity = rig.writer.reader().snapshot_identity().unwrap();
    rig.apply("round-trip", vec![listing("one", "2"), listing("one", "1")]);
    assert_eq!(rig.writer.reader().snapshot_identity().unwrap(), identity);
    let page = tokio::time::timeout(Duration::from_secs(3), watch.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.events.len(), 2);
    assert!(
        page.events
            .iter()
            .all(|event| event.kind == ActivityKind::Repriced)
    );
    assert_eq!(page.events[0].order.price.as_str(), "2");
    assert_eq!(page.events[1].order.price.as_str(), "1");
    drop(watch);
    rig.finish().await;
}

#[tokio::test]
async fn source_lag_restarts_once_without_replaying_a_partial_buffered_suffix() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.start();
    let query = FeedQuery {
        include_valuation: false,
        ..Default::default()
    };
    let mut watch = rig.feed.watch(query.clone()).await.unwrap();
    // Keep this runtime's feed worker from polling while the nonblocking source fills.
    for n in 0..40 {
        rig.apply(
            &format!("burst-{n}"),
            vec![listing(&format!("old-{n}"), "1")],
        );
    }
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), watch.changed())
            .await
            .unwrap(),
        Err(FeedError::Restart)
    ));
    drop(watch);
    let mut fresh = rig.feed.watch(query.clone()).await.unwrap();
    assert!(
        fresh.current().events.is_empty(),
        "a gap establishes a current baseline instead of replaying a partial suffix"
    );
    rig.apply("after-gap", vec![listing("new", "2")]);
    let page = tokio::time::timeout(Duration::from_secs(3), fresh.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].order.id.as_str(), "new");
    assert_eq!(rig.feed.query(query).await.unwrap().events.len(), 1);
    drop(fresh);
    rig.finish().await;
}

#[tokio::test(start_paused = true)]
async fn small_price_changes_accumulate_and_a_day_only_publishes_a_new_change() {
    let (_dir, writer) = replica();
    let identity = writer.reader().snapshot_identity().unwrap();
    let mut history = history::History::new(Default::default());
    let make = |id: &str, before: Option<&str>, after: &str, mode| {
        project::activity(
            &market_replica::EntityChange {
                before: before.map(|price| order(id, price, mode)),
                after: Some(order(id, after, mode)),
            },
            identity,
            tokio::time::Instant::now(),
            1000,
        )
        .unwrap()
    };
    assert!(history.append(make("ask", None::<&str>, "100", 1)));
    assert!(!history.append(make("ask", Some("100"), "99", 1)));
    assert!(!history.append(make("ask", Some("99"), "98", 1)));
    assert!(history.append(make("ask", Some("98"), "97.8", 1)));
    let page = history.query(&FeedQuery::default()).unwrap();
    assert_eq!(page.events.len(), 2);
    assert_eq!(
        page.events[1].previous_price.as_ref().unwrap().as_str(),
        "100"
    );
    assert!(history.append(make("bid", None::<&str>, "100", 2)));
    assert!(!history.append(make("bid", Some("100"), "100.01", 2)));
    tokio::time::advance(Duration::from_secs(24 * 3600)).await;
    assert!(
        history
            .query(&FeedQuery::default())
            .unwrap()
            .events
            .is_empty()
    );
    assert!(!history.append(make("bid", Some("100.01"), "100", 2)));
    assert!(history.append(make("bid", Some("100"), "100.02", 2)));
    let page = history.query(&FeedQuery::default()).unwrap();
    assert_eq!(page.events[0].kind, ActivityKind::BidChanged);
    assert_eq!(
        page.events[0].previous_price.as_ref().unwrap().as_str(),
        "100"
    );

    let mut changed = make("bid", None::<&str>, "100.02", 2);
    changed.kind = ActivityKind::BidChanged;
    assert!(
        !FeedFilters {
            significant_only: true,
            ..Default::default()
        }
        .matches(&changed)
    );
    assert!(FeedFilters::default().matches(&changed));
}

#[tokio::test(start_paused = true)]
async fn feed_sales_use_execution_time_for_admission_and_read_freshness() {
    let (_dir, writer) = replica();
    let identity = writer.reader().snapshot_identity().unwrap();
    let mut history = history::History::new(Default::default());
    let make = |id, age_ms: i64| {
        project::activity(
            &market_replica::EntityChange {
                before: None,
                after: Some(order(id, "10", 3)),
            },
            identity,
            tokio::time::Instant::now(),
            1000 + age_ms,
        )
        .unwrap()
    };
    assert!(!history.append(make("yesterday", 86_400_000)));
    assert!(history.append(make("recent", 3_599_000)));
    let page = history.query(&FeedQuery::default()).unwrap();
    assert_eq!(page.events.len(), 1);
    tokio::time::advance(Duration::from_secs(2)).await;
    let next = history.query(&FeedQuery::default()).unwrap();
    assert!(next.events.is_empty());
    assert_eq!(next.cursor, page.cursor);
}

#[tokio::test(start_paused = true)]
async fn concurrent_highlights_share_the_wait_budget_for_pending_values() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.start_with_manual_estimates();
    let mut activity = rig
        .feed
        .watch(FeedQuery {
            include_valuation: false,
            ..Default::default()
        })
        .await
        .unwrap();
    rig.apply("pending", vec![listing("pending", "100")]);
    assert_eq!(activity.changed().await.unwrap().events.len(), 1);
    let query = FeedQuery {
        filters: FeedFilters {
            interesting_only: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(rig.feed.query(query.clone()), rig.feed.watch(query))
    })
    .await
    .expect("two readers should share a two-second budget");
    assert!(first.unwrap().events.is_empty());
    let second = second.unwrap();
    assert!(second.current().events.is_empty());
    drop(second);
    drop(activity);
    rig.finish().await;
}

#[tokio::test(start_paused = true)]
async fn discounted_asks_recheck_live_price_and_disappear_from_an_interesting_watch() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.start_with_manual_estimates();
    let normal = FeedQuery {
        include_valuation: false,
        ..Default::default()
    };
    let mut feed_watch = rig.feed.watch(normal.clone()).await.unwrap();
    rig.apply("deal-listed", vec![listing("deal", "100")]);
    feed_watch.changed().await.unwrap();
    let event = feed_watch.current().events[0].clone();
    event
        .valuation
        .set(FeedValuation::Value {
            estimate: "110".into(),
            observed_at: event.observed_at,
            discount_percent: "9.09".into(),
        })
        .unwrap();
    let interesting_query = FeedQuery {
        filters: FeedFilters {
            interesting_only: true,
            currencies: vec!["XTR".into(), "GRAM".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    let equivalent = FeedQuery {
        filters: FeedFilters {
            currencies: vec!["GRAM".into(), "XTR".into(), "GRAM".into()],
            ..interesting_query.filters.clone()
        },
        ..interesting_query.clone()
    };
    let (interesting, equivalent) = tokio::join!(
        rig.feed.watch(interesting_query.clone()),
        rig.feed.watch(equivalent)
    );
    let mut interesting = interesting.unwrap();
    let mut equivalent = equivalent.unwrap();
    assert!(Arc::ptr_eq(&interesting.current, &equivalent.current));
    assert!(Arc::ptr_eq(
        &interesting.interesting.as_ref().unwrap().0,
        &equivalent.interesting.as_ref().unwrap().0
    ));
    let different_limit = rig
        .feed
        .watch(FeedQuery {
            limit: 1,
            ..interesting_query.clone()
        })
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &interesting.interesting.as_ref().unwrap().0,
        &different_limit.interesting.as_ref().unwrap().0
    ));
    drop(different_limit);
    assert_eq!(interesting.current().events.len(), 1);
    assert!(!interesting.current().more);
    assert!(matches!(
        rig.feed
            .query(FeedQuery {
                after: Some(interesting.current().cursor),
                ..interesting_query.clone()
            })
            .await,
        Err(FeedError::Invalid(_))
    ));
    // The active quote no longer describes the published deal, even without a new feed event.
    rig.apply("quiet-price", vec![listing("deal", "101")]);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), feed_watch.changed())
            .await
            .is_err()
    );
    assert!(
        rig.feed
            .query(interesting_query.clone())
            .await
            .unwrap()
            .events
            .is_empty(),
        "a one-shot read must recheck a cached quote immediately"
    );
    let (first, second) = tokio::join!(interesting.changed(), equivalent.changed());
    assert!(first.unwrap().events.is_empty());
    assert!(second.unwrap().events.is_empty());
    assert!(Arc::ptr_eq(
        &interesting.interesting.as_ref().unwrap().0,
        &equivalent.interesting.as_ref().unwrap().0
    ));

    let completed = interesting.current.clone();
    drop(feed_watch);
    drop(interesting);
    drop(equivalent);
    let reopened = rig.feed.watch(interesting_query.clone()).await.unwrap();
    assert!(Arc::ptr_eq(&completed, &reopened.current));
    drop(reopened);
    tokio::time::advance(Duration::from_secs(10)).await;
    let refreshed = rig.feed.watch(interesting_query).await.unwrap();
    assert!(!Arc::ptr_eq(&completed, &refreshed.current));
    assert!(refreshed.current().events.is_empty());
    drop(refreshed);
    rig.finish().await;
}

#[tokio::test(start_paused = true)]
async fn interesting_picks_cheapest_eligible_ask_per_currency_and_fall_back_after_retraction() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.start_with_manual_estimates();
    let mut activity = rig
        .feed
        .watch(FeedQuery {
            include_valuation: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let ask = |id: &str, price: &str, venue: &str, currency: &str| {
        let mut entity = (*order(id, price, 1)).clone();
        let Some(w::entity::Entity::Order(raw)) = &mut entity.entity else {
            unreachable!()
        };
        raw.item_id = Some("same-collectible".into());
        let book = raw.book.as_mut().unwrap();
        book.venue_id = venue.into();
        book.currency_id = currency.into();
        w::Change {
            change: Some(w::change::Change::Upsert(entity)),
        }
    };
    rig.apply(
        "market-asks",
        vec![
            ask("expensive", "10", "first", "GRAM"),
            ask("cheap", "8", "second", "GRAM"),
            ask("tie", "8", "third", "GRAM"),
            ask("stars", "3", "first", "XTR"),
            ask("unpriced", "2", "fourth", "GRAM"),
        ],
    );
    for event in &activity.changed().await.unwrap().events {
        event
            .valuation
            .set(FeedValuation::Value {
                estimate: if event.order.id.as_str() == "unpriced" {
                    "2"
                } else {
                    "12"
                }
                .into(),
                observed_at: event.observed_at,
                discount_percent: if event.order.id.as_str() == "unpriced" {
                    "0"
                } else {
                    "10"
                }
                .into(),
            })
            .unwrap();
    }
    let query = FeedQuery {
        filters: FeedFilters {
            interesting_only: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut interesting = rig.feed.watch(query.clone()).await.unwrap();
    let order_ids = |page: &FeedPage| {
        page.events
            .iter()
            .map(|event| event.order.id.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(order_ids(interesting.current()), ["tie", "stars"]);
    let one_venue = rig
        .feed
        .query(FeedQuery {
            filters: FeedFilters {
                venues: vec!["first".into()],
                ..query.filters.clone()
            },
            ..query
        })
        .await
        .unwrap();
    assert_eq!(order_ids(&one_venue), ["expensive", "stars"]);

    // A quiet reprice makes the advertised quote invalid without emitting a reprice event.
    rig.apply("price-changed", vec![ask("tie", "8.08", "third", "GRAM")]);
    assert_eq!(
        order_ids(interesting.changed().await.unwrap()),
        ["cheap", "stars"]
    );
    drop(activity);
    drop(interesting);
    rig.finish().await;
}

#[tokio::test(start_paused = true)]
async fn interesting_filters_quotes_and_sales_at_five_percent_before_applying_the_limit() {
    let mut rig = RunningFeed::new(Default::default()).await;
    rig.start_with_manual_estimates();
    let mut all = rig
        .feed
        .watch(FeedQuery {
            include_valuation: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let quote = |id: &str, price: &str, kind: w::OrderMode| {
        let mut entity = (*order(id, price, kind as i32)).clone();
        let Some(w::entity::Entity::Order(order)) = &mut entity.entity else {
            unreachable!()
        };
        if kind == w::OrderMode::Bid {
            order.item_id = None;
        }
        if kind == w::OrderMode::Executed {
            order.executed_at_ms = Some(jiff::Timestamp::now().as_millisecond() - 3_599_000);
        }
        w::Change {
            change: Some(w::change::Change::Upsert(entity)),
        }
    };
    rig.apply(
        "mixed",
        vec![
            listing("ask-match", "95"),
            listing("ask-near", "95.001"),
            quote("bid-match", "105", w::OrderMode::Bid),
            quote("bid-near", "104.999", w::OrderMode::Bid),
            quote("sale-match", "105", w::OrderMode::Executed),
            quote("sale-near", "104.999", w::OrderMode::Executed),
        ],
    );
    let events = &all.changed().await.unwrap().events;
    assert_eq!(events.len(), 6);
    for event in events {
        event
            .valuation
            .set(FeedValuation::Value {
                estimate: "100".into(),
                observed_at: event.observed_at,
                // Near misses and exact matches can have the same display value.
                discount_percent: if event.kind == ActivityKind::Listed {
                    "5"
                } else {
                    "-5"
                }
                .into(),
            })
            .unwrap();
    }
    let ids = |page: &FeedPage| {
        page.events
            .iter()
            .map(|e| e.order.id.to_string())
            .collect::<Vec<_>>()
    };
    let query = FeedQuery {
        filters: FeedFilters {
            interesting_only: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mixed = rig.feed.query(query.clone()).await.unwrap();
    let mixed_ids = ids(&mixed);
    assert_eq!(mixed_ids.len(), 3);
    assert!(mixed_ids.iter().all(|id| id.ends_with("-match")));
    for (kind, id) in [
        (ActivityKind::Listed, "ask-match"),
        (ActivityKind::BidPlaced, "bid-match"),
        (ActivityKind::Sold, "sale-match"),
    ] {
        let page = rig
            .feed
            .query(FeedQuery {
                filters: FeedFilters {
                    kinds: vec![kind],
                    ..query.filters.clone()
                },
                limit: 1,
                ..query.clone()
            })
            .await
            .unwrap();
        assert_eq!(ids(&page), [id]);
        assert!(!page.more);
    }
    // The cached result expires even if no new event or replica publication arrives.
    tokio::time::advance(Duration::from_secs(2)).await;
    let after_sale_aged_out = rig.feed.query(query.clone()).await.unwrap();
    assert_eq!(after_sale_aged_out.cursor, mixed.cursor);
    assert_eq!(ids(&after_sale_aged_out).len(), 2);
    assert!(
        ids(&after_sale_aged_out)
            .iter()
            .all(|id| !id.starts_with("sale"))
    );

    let mut bids = rig
        .feed
        .watch(FeedQuery {
            filters: FeedFilters {
                kinds: vec![ActivityKind::BidPlaced],
                ..query.filters
            },
            ..query
        })
        .await
        .unwrap();
    rig.apply(
        "quiet-bid",
        vec![quote("bid-match", "104.999", w::OrderMode::Bid)],
    );
    assert!(bids.changed().await.unwrap().events.is_empty());
    drop(all);
    drop(bids);
    rig.finish().await;
}

#[tokio::test]
async fn older_pages_wait_for_notifications_and_forward_backlogs_drain_without_them() {
    let rig = RunningFeed::new(FeedConfig::default()).await;
    let identity = rig.writer.reader().snapshot_identity().unwrap();
    let append = |id| {
        assert!(
            rig.feed
                .0
                .history
                .lock()
                .unwrap()
                .append(event(id, identity))
        );
    };
    rig.feed.0.changed.send_replace(true);
    let query = FeedQuery {
        limit: 1,
        ..Default::default()
    };
    append(1);
    let first = rig.feed.query(query.clone()).await.unwrap().cursor;
    append(2);
    append(3);
    let mut head = rig.feed.watch(query.clone()).await.unwrap();
    assert!(head.current().more);
    let old = head.shared_page();
    let mut resumed = rig
        .feed
        .watch(FeedQuery {
            after: Some(first),
            ..query
        })
        .await
        .unwrap();
    assert_eq!(resumed.current().events[0].order.id.as_str(), "2");
    let next = tokio::time::timeout(Duration::from_secs(1), resumed.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.events[0].order.id.as_str(), "3");
    append(4);
    // No notification yet. The initial more flag refers to older pages only.
    assert!(
        tokio::time::timeout(Duration::from_millis(10), head.changed())
            .await
            .is_err()
    );
    rig.feed.0.changed.send_replace(true);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), head.changed())
            .await
            .is_err()
    );
    assert!(head.pending_read);
    let next = tokio::time::timeout(Duration::from_secs(1), head.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.events[0].order.id.as_str(), "4");
    assert_eq!(old.events[0].order.id.as_str(), "3");
    drop((head, resumed));
    rig.finish().await;
}
