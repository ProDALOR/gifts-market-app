//! Repair the canonical store from a verified partial snapshot using one transaction.
use super::*;
use market_hub_protocol::execution_blocks::{DAY_MS, ManifestBuilder};

impl Snapshot {
    pub(crate) fn execution_blocks(
        &self,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::ExecutionBlock>, Status> {
        let mut builder = ManifestBuilder::default();
        let executions = self.read.open_table(EXECUTIONS).map_err(failure)?;
        for (i, entry) in executions.iter().map_err(failure)?.enumerate() {
            if i.is_multiple_of(512) {
                check()?;
            }
            let (key, payload) = entry.map_err(failure)?;
            if !builder.push(key.value().0, payload.value()) {
                return Err(Status::out_of_range("execution manifest exceeds day limit"));
            }
        }
        Ok(builder.finish())
    }
}

impl Store {
    pub(crate) fn repair_snapshot(
        &self,
        staged: &Snapshot,
        remove_days: &[i64],
        cursor: &str,
    ) -> Result<(), Status> {
        let previous = self.snapshot()?;
        let mut tx = self.0.begin_write().map_err(failure)?;
        tx.set_durability(Durability::Immediate).map_err(failure)?;
        {
            let previous_current = previous.read.open_table(CURRENT).map_err(failure)?;
            let staged_current = staged.read.open_table(CURRENT).map_err(failure)?;
            let mut current = tx.open_table(CURRENT).map_err(failure)?;
            reconcile_current(&mut current, &previous_current, &staged_current)?;
        }
        {
            let previous_executions = previous.read.open_table(EXECUTIONS).map_err(failure)?;
            let mut executions = tx.open_table(EXECUTIONS).map_err(failure)?;
            let mut identities = tx.open_table(IDENTITIES).map_err(failure)?;
            let mut index = tx.open_table(INDEX).map_err(failure)?;
            let mut ranked = tx.open_table(SORTED).map_err(failure)?;
            // Remove old identities from all replaced days before inserting new
            // rows, so a corrected execution can move between days.
            for &day in remove_days {
                let from = day.checked_mul(DAY_MS).ok_or_else(invalid_day)?;
                let until = from.checked_add(DAY_MS).ok_or_else(invalid_day)?;
                for entry in previous_executions
                    .range((from, "", "")..(until, "", ""))
                    .map_err(failure)?
                {
                    let (key, payload) = entry.map_err(failure)?;
                    let key = key.value();
                    let order = w::Order::decode(payload.value()).map_err(failure)?;
                    let book = order
                        .book
                        .as_ref()
                        .ok_or_else(|| Status::data_loss("execution book missing"))?;
                    for sort in HISTORY_SORTS {
                        let value = crate::ranking::ordered_decimal(sort.rank(&order, true)?);
                        ranked
                            .remove((
                                sort.criterion(),
                                book.item_type_id.as_str(),
                                book.currency_id.as_str(),
                                value.as_slice(),
                                key,
                            ))
                            .map_err(failure)?;
                    }
                    for IndexTerm { kind, path, value } in execution_indexes(&order)? {
                        index
                            .remove((kind as u8, path.as_slice(), value.as_slice(), key))
                            .map_err(failure)?;
                    }
                    executions.remove(key).map_err(failure)?;
                    identities.remove((key.1, key.2)).map_err(failure)?;
                }
            }
            for entry in staged
                .read
                .open_table(EXECUTIONS)
                .map_err(failure)?
                .iter()
                .map_err(failure)?
            {
                let (key, payload) = entry.map_err(failure)?;
                let key = key.value();
                if identities.get((key.1, key.2)).map_err(failure)?.is_some() {
                    return Err(Status::data_loss(
                        "execution repair conflicts with a retained identity",
                    ));
                }
                identities.insert((key.1, key.2), key.0).map_err(failure)?;
                executions.insert(key, payload.value()).map_err(failure)?;
            }
            for entry in staged
                .read
                .open_table(INDEX)
                .map_err(failure)?
                .iter()
                .map_err(failure)?
            {
                let (key, _) = entry.map_err(failure)?;
                index.insert(key.value(), ()).map_err(failure)?;
            }
            for entry in staged
                .read
                .open_table(SORTED)
                .map_err(failure)?
                .iter()
                .map_err(failure)?
            {
                let (key, _) = entry.map_err(failure)?;
                ranked.insert(key.value(), ()).map_err(failure)?;
            }
        }
        checkpoint(&tx, cursor)?;
        tx.commit().map_err(failure)
    }
}

fn invalid_day() -> Status {
    Status::data_loss("invalid execution day")
}

fn reconcile_current(
    write: &mut redb::Table<'_, Identity<'static>, &[u8]>,
    previous: &redb::ReadOnlyTable<Identity<'static>, &[u8]>,
    staged: &redb::ReadOnlyTable<Identity<'static>, &[u8]>,
) -> Result<(), Status> {
    let mut before = previous.iter().map_err(failure)?;
    let mut after = staged.iter().map_err(failure)?;
    let mut left = before.next().transpose().map_err(failure)?;
    let mut right = after.next().transpose().map_err(failure)?;
    loop {
        use std::cmp::Ordering::*;
        match (&left, &right) {
            (Some((old, _)), Some((new, _))) if old.value() < new.value() => {
                write.remove(old.value()).map_err(failure)?;
                left = before.next().transpose().map_err(failure)?;
            }
            (Some((old, before_value)), Some((new, after_value)))
                if old.value().cmp(&new.value()) == Equal =>
            {
                if before_value.value() != after_value.value() {
                    write
                        .insert(new.value(), after_value.value())
                        .map_err(failure)?;
                }
                left = before.next().transpose().map_err(failure)?;
                right = after.next().transpose().map_err(failure)?;
            }
            (_, Some((new, value))) => {
                write.insert(new.value(), value.value()).map_err(failure)?;
                right = after.next().transpose().map_err(failure)?;
            }
            (Some((old, _)), None) => {
                write.remove(old.value()).map_err(failure)?;
                left = before.next().transpose().map_err(failure)?;
            }
            (None, None) => return Ok(()),
        }
    }
}
