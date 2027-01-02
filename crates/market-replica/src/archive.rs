//! External execution reads share the replica's filters, ordering, leases and
//! cancellation. No archive call is made from publication or checkpoint code.
use super::*;
pub use crate::query::Scope;
use crate::{
    query::Filter,
    read_key::{Edge, PositionSource},
    types::Key,
};
use prost::Message;
use rust_decimal::Decimal;

#[derive(Clone, Default)]
pub(crate) struct RecentSales {
    recent: im::Vector<Arc<Key>>,
    orders: im::HashMap<Arc<Key>, Arc<w::Order>>,
    recent_bytes: usize,
}
impl RecentSales {
    /// Bridge the Hub's asynchronous export. This tail is part of the pinned
    /// view, independent of when local checkpoint writes complete.
    pub(crate) fn with_recent<'a>(
        &self,
        changes: impl Iterator<Item = &'a w::Change>,
    ) -> Result<(Self, bool), Status> {
        let mut tail = self.clone();
        let mut changed = false;
        for change in changes {
            let Some(w::change::Change::Upsert(entity)) = &change.change else {
                continue;
            };
            let Some(order) =
                state::order(entity).filter(|o| o.mode == w::OrderMode::Executed as i32)
            else {
                continue;
            };
            if order.executed_at_ms.is_none() {
                return Err(Status::data_loss("missing execution time"));
            }
            let key = Arc::new(state::entity_key(entity)?);
            if let Some(previous) = tail.orders.get(&key) {
                // Delivery timestamps can change on retry. The execution itself is immutable.
                let mut retry = order.clone();
                retry.observed_at_ms = previous.observed_at_ms;
                if retry != **previous {
                    return Err(Status::data_loss("executed identity changed contents"));
                }
                continue;
            }
            changed = true;
            tail.recent_bytes += order.encoded_len();
            tail.orders.insert(key.clone(), Arc::new(order.clone()));
            tail.recent.push_back(key);
            while tail.recent.len() > 2048 || tail.recent_bytes > 4 * 1024 * 1024 {
                let oldest = tail.recent.pop_front().expect("nonempty sale tail");
                tail.recent_bytes -= tail
                    .orders
                    .remove(&oldest)
                    .expect("retained order")
                    .encoded_len();
            }
        }
        Ok((tail, changed))
    }
    pub(crate) fn recent(&self) -> impl Iterator<Item = &w::Order> {
        self.recent.iter().map(|key| self.orders[key].as_ref())
    }
}

use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

/// The source's ingestion boundary and the partitions visible at that boundary.
/// Retained with the read lease, including when the first page has no matches.
#[derive(Debug)]
pub struct ArchiveSnapshot {
    pub watermark: u64,
    pub partitions: Vec<i64>,
}

pub(crate) type Fence = Arc<OnceCell<ArchiveSnapshot>>;

pub struct Bound<'a> {
    pub rank: Decimal,
    pub executed_at_ms: i64,
    pub venue_id: &'a str,
    pub order_id: &'a str,
    pub inclusive: bool,
}

fn bound(point: &ReadPosition, lower: bool) -> Result<Bound<'_>, Status> {
    Ok(Bound {
        rank: point.rank,
        executed_at_ms: point
            .at
            .ok_or_else(|| Status::invalid_argument("missing execution time"))?,
        venue_id: &point.key.venue_id,
        order_id: &point.key.id,
        inclusive: if lower {
            point.edge != Edge::After
        } else {
            point.edge == Edge::After
        },
    })
}

pub struct ArchiveQuery<'a> {
    pub scope: &'a Scope,
    pub period: Option<&'a w::Period>,
    pub sort: Sort,
    pub start: Option<Bound<'a>>,
    pub end: Option<Bound<'a>>,
    pub limit: usize,
    /// The adapter pins its own ingestion watermark for a paginated snapshot.
    pub fence: &'a OnceCell<ArchiveSnapshot>,
}

/// Called only by admitted blocking read workers. Return ordered, distinct
/// executions satisfying the pushed-down predicates and both range bounds.
pub trait ExecutionArchive: Send + Sync {
    fn read(
        &self,
        query: ArchiveQuery<'_>,
        cancel: &CancellationToken,
    ) -> Result<Vec<w::Order>, Status>;
}

impl ReplicaReader {
    pub(crate) fn archive_page(
        &self,
        view: &ReplicaView,
        filter: &Filter,
        range: &KeyRange,
        limit: usize,
        include: &dyn Fn(&w::Entity) -> Result<bool, Status>,
    ) -> Result<Vec<(ReadPosition, w::Entity)>, Status> {
        self.check_cancelled()?;
        let history = view.execution_snapshot()?;

        let scope = filter
            .scope
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("history requires a scope"))?;
        if !filter.keys.is_empty() {
            return Err(Status::invalid_argument(
                "key lists are unsupported for archived orders",
            ));
        }
        // ReplicaRuntime always supplies an archive, including when ClickHouse
        // is unavailable. Only isolated writer fixtures use the Watch tail alone.
        let rows = if let Some(archive) = self.observations.archive.get() {
            archive.read(
                ArchiveQuery {
                    scope,
                    period: filter.period.as_ref(),
                    sort: filter.sort,
                    limit,
                    start: range.start.as_ref().map(|p| bound(p, true)).transpose()?,
                    end: range.end.as_ref().map(|p| bound(p, false)).transpose()?,
                    fence: &self.archive_fence,
                },
                &self.cancelled,
            )?
        } else {
            Vec::new()
        };
        let source = PositionSource::from_filter(filter);
        let mut page = BTreeMap::new();
        let sales = rows
            .into_iter()
            .map(std::borrow::Cow::Owned)
            .chain(history.recent().map(std::borrow::Cow::Borrowed));
        for order in sales {
            self.check_cancelled()?;
            if !filter.matches_order(&order)? {
                continue;
            }
            let book = order
                .book
                .as_ref()
                .ok_or_else(|| Status::data_loss("missing execution book"))?;
            let time = order
                .executed_at_ms
                .ok_or_else(|| Status::data_loss("missing execution time"))?;
            let point = ReadPosition {
                source,
                sort: filter.sort,
                edge: Edge::At,
                at: Some(time),
                key: Key::order(book.venue_id.clone(), order.id.clone()),
                rank: if filter.sort == Sort::Identity {
                    Decimal::from(time)
                } else {
                    filter.sort.rank(&order, true)?
                },
            };
            if range.start.as_ref().is_some_and(|p| point < *p)
                || range.end.as_ref().is_some_and(|p| point >= *p)
                || page.contains_key(&point)
                || (page.len() == limit && page.last_key_value().is_some_and(|(p, _)| p < &point))
            {
                continue;
            }
            let entity = w::Entity {
                entity: Some(w::entity::Entity::Order(order.into_owned())),
            };
            if include(&entity)? {
                page.insert(point, entity);
                if page.len() > limit {
                    page.pop_last();
                }
            }
        }
        Ok(page.into_iter().collect())
    }
}

/// An execution closes an active listing with the same identity. Persist the
/// removal and checkpoint together, after observers have seen the full event.
pub(crate) fn keep_active_mutations(batches: &mut [w::Batch]) -> Result<(), Status> {
    for change in batches.iter_mut().flat_map(|batch| &mut batch.changes) {
        let Some(w::change::Change::Upsert(entity)) = &mut change.change else {
            continue;
        };
        let Some(w::entity::Entity::Order(order)) = &mut entity.entity else {
            continue;
        };
        if order.mode != w::OrderMode::Executed as i32 {
            continue;
        }
        let book = order
            .book
            .take()
            .ok_or_else(|| Status::data_loss("missing execution book"))?;
        change.change = Some(w::change::Change::Remove(w::Removal {
            key: Some(w::Key {
                kind: w::EntityKind::Order as i32,
                venue_id: book.venue_id,
                id: std::mem::take(&mut order.id),
            }),
            observed_at_ms: Some(order.observed_at_ms),
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{catalog, entity, ids, order, order_entity, read, upsert};
    use w::entity::Entity as E;

    struct Sales;
    impl ExecutionArchive for Sales {
        fn read(
            &self,
            q: ArchiveQuery<'_>,
            _: &CancellationToken,
        ) -> Result<Vec<w::Order>, Status> {
            if q.start.is_some() {
                assert_eq!(q.fence.get().unwrap().watermark, 17);
            }
            let _ = q.fence.set(ArchiveSnapshot {
                watermark: 17,
                partitions: vec![],
            });
            Ok(vec![
                order("sold", "2", Some(30)),
                order("older", "1", Some(10)),
            ])
        }
    }
    fn seed(dir: &std::path::Path) -> ReplicaWriter {
        let mut writer = ReplicaWriter::open(dir, "test").unwrap();
        writer
            .reader
            .observations
            .archive
            .set(Arc::new(Sales))
            .ok()
            .unwrap();
        let mut rows = catalog();
        rows.push(upsert(entity(E::Order(order("sold", "2", None)))));
        let mut snapshot = writer.begin_snapshot().unwrap();
        snapshot.append(&rows).unwrap();
        writer
            .install_snapshot(snapshot.finish("first").unwrap())
            .unwrap();
        writer
    }

    #[test]
    fn watch_sales_reach_feed_close_asks_and_checkpoint_without_local_history() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut writer = seed(dir.path());
            let mut events = writer.reader.entity_changes();
            writer
                .apply(w::Batch {
                    cursor: "second".into(),
                    changes: vec![
                        upsert(entity(E::Order(order("sold", "2", Some(30))))),
                        upsert(entity(E::Order(order("fresh", "3", Some(40))))),
                    ],
                })
                .unwrap();
            let EntityChanges::Batch { changes, .. } = events.try_recv().unwrap() else {
                panic!("missing live sale")
            };
            assert_eq!(
                order_entity(changes[0].after.as_ref().unwrap())
                    .unwrap()
                    .executed_at_ms,
                Some(30)
            );
            writer.finish_persistence().unwrap();
            // Watch rows can appear in the temporary journal, never in the durable schema.
            use redb::TableHandle;
            let tables = writer
                .store
                .snapshot()
                .unwrap()
                .read
                .list_tables()
                .unwrap()
                .map(|table| table.name().to_owned())
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(tables, ["current".to_owned(), "metadata".to_owned()].into());

            assert_eq!(
                writer
                    .store
                    .snapshot()
                    .unwrap()
                    .current_manifest(None, || Ok(()))
                    .unwrap()
                    .len(),
                1
            );
            let mut req = read(w::ReadMode::Snapshot as i32, true);
            for expected in ["older", "sold", "fresh"] {
                let page = writer.reader.read(req.clone()).unwrap().page;
                assert_eq!(ids(&page), [expected]);
                req.page_token = page.next_page_token;
            }
            assert!(req.page_token.is_empty());

            let request = read(w::ReadMode::Snapshot as i32, true);
            let mut range = RangeRequest {
                range: KeyRange {
                    start: None,
                    end: None,
                },
                limit: 2,
                snapshot: None,
                options: ReadOptions {
                    sort: Some(Sort::TimeDesc),
                    ..Default::default()
                },
            };
            for expected in [vec!["fresh", "sold"], vec!["older"]] {
                let page = writer
                    .reader
                    .query_range_checked(
                        request.clone(),
                        range.clone(),
                        |_, _| Ok(()),
                        |_| Ok(true),
                    )
                    .unwrap();
                assert_eq!(
                    page.entries
                        .iter()
                        .map(|r| order_entity(&r.entity).unwrap().id.as_str())
                        .collect::<Vec<_>>(),
                    expected
                );
                range.range.start = page.range.end;
                range.snapshot = page.snapshot;
            }
            assert!(range.range.start.is_none());
        }
        let writer = ReplicaWriter::open(dir.path(), "test").unwrap();
        assert_eq!(writer.cursor().unwrap(), "second");
        assert!(
            writer
                .reader
                .read(read(w::ReadMode::Live as i32, false))
                .unwrap()
                .page
                .entities
                .is_empty()
        );
        // A restart clears the bridge. Only the archive can provide historical rows.
        assert_eq!(
            writer
                .reader
                .view()
                .unwrap()
                .execution_snapshot()
                .unwrap()
                .recent()
                .count(),
            0
        );
        assert!(
            writer
                .reader
                .observations
                .archive
                .set(Arc::new(Sales))
                .is_ok()
        );
        let mut query = read(w::ReadMode::Live as i32, true);
        query.limit = 10;
        assert_eq!(
            ids(&writer.reader.read(query).unwrap().page),
            ["older", "sold"]
        );
    }

    #[test]
    fn invalid_sale_cannot_remove_the_ask_or_advance_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = seed(dir.path());
        let mut sale = order("sold", "2", Some(30));
        sale.executed_at_ms = None;
        let result = writer.apply(w::Batch {
            cursor: "bad".into(),
            changes: vec![upsert(entity(E::Order(sale)))],
        });
        assert_eq!(result.unwrap_err().code(), tonic::Code::DataLoss);
        assert_eq!(writer.resume_cursor().unwrap(), "first");
        assert_eq!(
            ids(&writer.reader.read(read(1, false)).unwrap().page),
            ["sold"]
        );
        drop(writer);
        let reopened = ReplicaWriter::open(dir.path(), "test").unwrap();
        assert_eq!(reopened.cursor().unwrap(), "first");
        assert_eq!(
            ids(&reopened.reader.read(read(1, false)).unwrap().page),
            ["sold"]
        );
    }

    #[test]
    fn watch_tail_is_bounded_and_pinned_across_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = seed(dir.path());
        let publish = |writer: &mut ReplicaWriter, from, to| {
            writer
                .apply(w::Batch {
                    cursor: format!("to{to}"),
                    changes: (from..to)
                        .map(|i| upsert(entity(E::Order(order(&format!("id{i}"), "1", Some(i))))))
                        .collect(),
                })
                .unwrap();
        };
        publish(&mut writer, 0, 10);
        let first = writer.reader.snapshot().unwrap();
        for offset in [10, 1010, 2010] {
            publish(&mut writer, offset, offset + 1000);
        }
        let count = |reader: &ReplicaReader| {
            reader
                .view()
                .unwrap()
                .execution_snapshot()
                .unwrap()
                .recent()
                .count()
        };
        assert_eq!(count(&first), 10);
        assert_eq!(count(&writer.reader), 2048);
    }
}
