//! Derived execution-day hashes. Data writes change the generation in their own transaction.
use market_hub_protocol::sync_blocks::DayCacheRow;
use redb::{
    Database, ReadOnlyTable, ReadTransaction, ReadableTable, TableDefinition, TableError,
    WriteTransaction,
};
use std::collections::BTreeSet;
use tonic::Status;

use super::failure;

const DAY_HASHES: TableDefinition<i64, DayCacheRow> =
    TableDefinition::new("execution_day_hashes_v1");
pub(super) type ReadHashes = ReadOnlyTable<i64, DayCacheRow>;

pub(super) fn read(transaction: &ReadTransaction) -> Result<Option<ReadHashes>, Status> {
    match transaction.open_table(DAY_HASHES) {
        Ok(table) => Ok(Some(table)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(error) => Err(failure(error)),
    }
}

pub(super) fn get(table: Option<&ReadHashes>, day: i64) -> Result<Option<DayCacheRow>, Status> {
    let Some(table) = table else { return Ok(None) };
    Ok(table.get(day).map_err(failure)?.map(|row| row.value()))
}

pub(super) fn invalidate(
    transaction: &WriteTransaction,
    days: BTreeSet<i64>,
) -> Result<(), Status> {
    if days.is_empty() {
        return Ok(());
    }
    let mut table = transaction.open_table(DAY_HASHES).map_err(failure)?;
    let generation = uuid::Uuid::new_v4().as_u128();
    for day in days {
        table
            .insert(day, (generation, 0, 0, [0; 32]))
            .map_err(failure)?;
    }
    Ok(())
}

pub(super) fn install_verified(
    transaction: &WriteTransaction,
    days: &[(i64, DayCacheRow)],
) -> Result<(), Status> {
    if days.is_empty() {
        return Ok(());
    }
    let mut table = transaction.open_table(DAY_HASHES).map_err(failure)?;
    for &(day, mut row) in days {
        row.0 = table
            .get(day)
            .map_err(failure)?
            .map_or(0, |current| current.value().0);
        table.insert(day, row).map_err(failure)?;
    }
    Ok(())
}

pub(super) fn save(database: &Database, computed: Vec<(i64, DayCacheRow)>) {
    if computed.is_empty() {
        return;
    }
    if let Err(error) = save_checked(database, computed) {
        tracing::warn!(%error, "execution-day hashes could not be cached");
    }
}

fn save_checked(database: &Database, computed: Vec<(i64, DayCacheRow)>) -> Result<(), Status> {
    let transaction = database.begin_write().map_err(failure)?;
    let mut changed = false;
    {
        let mut table = transaction.open_table(DAY_HASHES).map_err(failure)?;
        for (day, row) in computed {
            let current = table
                .get(day)
                .map_err(failure)?
                .map(|current| current.value());
            let generation = current.map_or(0, |current| current.0);
            // Missing generations represent pre-cache data. A real write
            // creates a fresh marker even when the entire day was removed.
            if generation == row.0 && current.is_none_or(|current| current.1 == 0) {
                table.insert(day, row).map_err(failure)?;
                changed = true;
            }
        }
    }
    if changed {
        transaction.commit().map_err(failure)?;
    }
    Ok(())
}
