use super::*;

fn page(rows: usize, payload: usize) -> w::SnapshotRows {
    w::SnapshotRows {
        entities: (0..rows)
            .map(|i| w::Entity {
                entity: Some(w::entity::Entity::Currency(w::Currency {
                    id: i.to_string(),
                    name: "x".repeat(payload),
                    ..Default::default()
                })),
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn single_pages_are_checked_before_staging_and_batches_preserve_entity_order() {
    assert!(BufferedPage::new(page(MAX_SNAPSHOT_ROWS + 1, 0)).is_err());
    assert!(BufferedPage::new(page(1, MAX_SNAPSHOT_BYTES)).is_err());
    let mut batch = SnapshotBatch::default();
    batch.push(BufferedPage::new(page(3, 0)).unwrap());
    assert!(!batch.fits(&BufferedPage::new(page(MAX_SNAPSHOT_ROWS, 0)).unwrap()));
    let ids: Vec<_> = batch
        .into_changes()
        .into_iter()
        .map(|change| {
            let Some(w::change::Change::Upsert(w::Entity {
                entity: Some(w::entity::Entity::Currency(currency)),
            })) = change.change
            else {
                panic!("currency")
            };
            currency.id
        })
        .collect();
    assert_eq!(ids, ["0", "1", "2"]);
}

#[test]
fn snapshot_diagnostics_separate_catalog_feeds_active_orders_and_executions() {
    let mut source = page(1, 0);
    source.entities.push(w::Entity {
        entity: Some(w::entity::Entity::Feed(w::Feed::default())),
    });
    for mode in [w::OrderMode::Ask, w::OrderMode::Bid, w::OrderMode::Executed] {
        source.entities.push(w::Entity {
            entity: Some(w::entity::Entity::Order(w::Order {
                mode: mode as i32,
                ..Default::default()
            })),
        });
    }
    let bytes = source.encoded_len() as u64;
    let mut batch = SnapshotBatch::default();
    batch.push(BufferedPage::new(source).unwrap());
    assert_eq!(batch.rows, 5);
    assert_eq!(
        (
            batch.stats.catalog,
            batch.stats.feeds,
            batch.stats.asks,
            batch.stats.bids,
            batch.stats.executions
        ),
        (1, 1, 1, 1, 1)
    );
    assert_eq!(batch.stats.bytes, bytes);
}

#[test]
fn small_block_frames_share_a_row_and_byte_bounded_batch() {
    let mut batch = SnapshotBatch::default();
    for _ in 0..MAX_SNAPSHOT_ROWS {
        let frame = BufferedPage::new(page(1, 0)).unwrap();
        assert!(batch.fits(&frame));
        batch.push(frame);
    }
    assert!(batch.full());
    assert_eq!(batch.into_changes().len(), MAX_SNAPSHOT_ROWS);
}
