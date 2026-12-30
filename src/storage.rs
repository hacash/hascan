use std::{path::Path, time::Duration};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use thiserror::Error;

use crate::policy::{HistoryTable, Projection, RetentionPolicy};

pub(crate) mod facts;
mod history;
mod query;
pub use query::receipts;
mod schema;
mod snapshot;

pub use query::{CoverageState, QueryCoverage, QueryProblem, QueryReply, QueryStore};

pub type BlockHash = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub height: u64,
    pub hash: BlockHash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RankCoin {
    Hac,
    Btc,
    Hacd,
}

impl RankCoin {
    pub(crate) const fn id(self) -> u8 {
        match self {
            Self::Hac => 1,
            Self::Btc => 2,
            Self::Hacd => 3,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RankBalance {
    pub address: String,
    pub coin: RankCoin,
    pub atomic: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BlockBatch {
    pub height: u64,
    pub hash: BlockHash,
    pub parent_hash: BlockHash,
    pub events: Vec<HistoryEvent>,
    pub aggregates: Vec<AggregateDelta>,
}

impl BlockBatch {
    // Account for retained allocations and an encoding allowance without
    // materializing a second copy. This bounds batching, not the source block.
    pub(crate) fn group_charge(&self) -> usize {
        fn charge(v: &Value) -> usize {
            match v {
                Value::String(s) => s.capacity().saturating_add(s.len().saturating_mul(6)),
                Value::Array(a) => a
                    .iter()
                    .fold(a.capacity().saturating_mul(size_of::<Value>()), |n, v| {
                        n.saturating_add(charge(v))
                    }),
                Value::Object(m) => m.iter().fold(768usize, |n, (k, v)| {
                    n.saturating_add(160)
                        .saturating_add(k.capacity())
                        .saturating_add(k.len().saturating_mul(6))
                        .saturating_add(charge(v))
                }),
                _ => 32,
            }
        }
        let base = 256usize
            .saturating_add(
                self.events
                    .capacity()
                    .saturating_mul(size_of::<HistoryEvent>()),
            )
            .saturating_add(
                self.aggregates
                    .capacity()
                    .saturating_mul(size_of::<AggregateDelta>()),
            );
        let events = self.events.iter().fold(base, |n, e| {
            n.saturating_add(128).saturating_add(charge(&e.payload))
        });
        self.aggregates.iter().fold(events, |n, d| {
            n.saturating_add(d.scope.capacity())
                .saturating_add(d.key.capacity())
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEvent {
    pub table: HistoryTable,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AggregateDelta {
    pub scope: String,
    pub key: String,
    pub amount: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredEvent {
    pub height: u64,
    pub ordinal: u64,
    pub payload: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventCursor {
    pub height: u64,
    pub ordinal: u64,
}

impl From<&StoredEvent> for EventCursor {
    fn from(event: &StoredEvent) -> Self {
        Self {
            height: event.height,
            ordinal: event.ordinal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferDirection {
    From,
    To,
    Both,
}

/// Retention of committed projection output for one logical history table.
/// Interpret this range using the event types supported by the active projector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryCoverage {
    pub first_indexed_height: u64,
    pub indexed_through_height: u64,
    /// Earliest height in the contiguous, fully retained suffix. `None`
    /// means there is no fully retained suffix through the checkpoint.
    pub complete_from_height: Option<u64>,
    pub oldest_retained_height: Option<u64>,
    pub retained_rows: u64,
    /// UTF-8 bytes of the retained JSON payloads.
    pub retained_payload_bytes: u64,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("automatic snapshot would exceed its size budget")]
    SnapshotBudget,
    #[error("snapshot: {0}")]
    Snapshot(String),
    #[error("snapshot I/O: {0}")]
    SnapshotIo(#[from] std::io::Error),
    #[error("snapshot ZIP: {0}")]
    SnapshotZip(#[from] zip::result::ZipError),
    #[error("SQLite index error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("history payload could not be encoded or decoded: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid retention policy: {0}")]
    InvalidRetention(String),
    #[error("invalid SQLite synchronous mode: {0}")]
    InvalidSynchronous(String),
    #[error(
        "unsupported SQLite database (application ID {application_id}, schema version {version}); scan into a new index database"
    )]
    UnsupportedSchema { application_id: i64, version: i64 },
    #[error("history counters exceeded SQLite capacity for {0}")]
    HistoryCapacity(HistoryTable),
    #[error("block height exceeded SQLite capacity")]
    HeightCapacity,
    #[error("index starts at height {stored}, requested start is {requested}")]
    FirstHeightMismatch { stored: u64, requested: u64 },
    #[error("expected block at height {expected}, received {actual}")]
    UnexpectedHeight { expected: u64, actual: u64 },
    #[error("checkpoint hash conflicts with block at height {0}")]
    ConflictingCheckpoint(u64),
    #[error("block at height {0} does not extend the checkpoint hash")]
    WrongParent(u64),
    #[error("checkpoint changed before retention could be applied")]
    CheckpointChanged,
    #[error("index projection {stored} differs from {requested}; use a fresh index database")]
    ProjectionMismatch { stored: String, requested: String },
    #[error("projection {projection} emitted an undeclared history table {table}")]
    UndeclaredHistoryTable {
        projection: &'static str,
        table: HistoryTable,
    },
    #[error("{dataset} projection is missing or has an invalid {key}")]
    MalformedFact {
        dataset: HistoryTable,
        key: &'static str,
    },
    #[error("an index row exceeds the query response byte limit")]
    QueryRowTooLarge,
    #[error(
        "ranking requires a matching scan checkpoint, a head at or above it, and at most 100 distinct entries per coin"
    )]
    InvalidRankings,
}

impl StorageError {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Sql(rusqlite::Error::SqliteFailure(error, _))
            if matches!(error.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    }
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        Self::initialize(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        Self::initialize(Connection::open_in_memory()?)
    }

    fn initialize(mut conn: Connection) -> Result<Self, StorageError> {
        // Keep the history and facts statements resident across transactions.
        conn.set_prepared_statement_cache_capacity(32);
        conn.busy_timeout(Duration::from_secs(5))?;
        schema::initialize(&mut conn)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Ok(Self { conn })
    }

    /// Set the writer's SQLite durability level.
    pub fn set_synchronous(&mut self, mode: &str) -> Result<(), StorageError> {
        let value = match mode {
            "OFF" => 0,
            "NORMAL" => 1,
            "FULL" => 2,
            "EXTRA" => 3,
            _ => return Err(StorageError::InvalidSynchronous(mode.to_owned())),
        };
        self.conn.pragma_update(None, "synchronous", value)?;
        Ok(())
    }

    pub fn checkpoint(&self) -> Result<Option<Checkpoint>, StorageError> {
        Ok(read_checkpoint(&self.conn)?.map(|(_, checkpoint)| checkpoint))
    }

    pub fn first_height(&self) -> Result<Option<u64>, StorageError> {
        Ok(read_checkpoint(&self.conn)?.map(|(height, _)| height))
    }

    /// Old V1 indexes may contain whole-zhu rankings at the same height.
    /// Refresh those once, without invalidating the underlying block index.
    pub fn has_precise_rankings(&self) -> Result<bool, StorageError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='query_hac_fraction')",
            (),
            |row| row.get(0),
        )?)
    }

    /// Returns the node head at which the last balance ranking was published.
    pub fn ranking_checkpoint(&self) -> Result<Option<Checkpoint>, StorageError> {
        Ok(self
            .conn
            .query_row(
                "SELECT height, hash FROM query_ranking_head WHERE id=1",
                [],
                |row| {
                    Ok(Checkpoint {
                        height: row.get(0)?,
                        hash: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// Commits a stable block, its derived data, retention and the checkpoint together.
    /// Reapplying the current checkpoint hash only applies the requested retention.
    pub fn apply_block(
        &mut self,
        batch: &BlockBatch,
        first_height: u64,
        retention: &RetentionPolicy,
    ) -> Result<(), StorageError> {
        self.apply_blocks(std::slice::from_ref(batch), first_height, retention)
    }

    /// Commits a group of adjacent stable blocks and all derived data atomically.
    /// A leading block matching the checkpoint is skipped on retry.
    pub fn apply_blocks(
        &mut self,
        batches: &[BlockBatch],
        first_height: u64,
        retention: &RetentionPolicy,
    ) -> Result<(), StorageError> {
        self.apply_projected_blocks(batches, first_height, retention, None)
    }

    pub(crate) fn apply_projected_blocks(
        &mut self,
        batches: &[BlockBatch],
        first_height: u64,
        retention: &RetentionPolicy,
        projection: Option<Projection>,
    ) -> Result<(), StorageError> {
        validate_retention(retention)?;
        let Some(first) = batches.first() else {
            return Ok(());
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let checkpoint = read_checkpoint(&tx)?;
        let profile_to_bind = verify_projection(&tx, checkpoint.is_some(), projection)?;
        let mut new_batches = batches;
        let mut parent = None;
        let mut expected_height = first_height;
        if let Some((stored, checkpoint)) = checkpoint {
            if first_height != stored {
                return Err(StorageError::FirstHeightMismatch {
                    stored,
                    requested: first_height,
                });
            }
            if first.height == checkpoint.height {
                if first.hash != checkpoint.hash {
                    return Err(StorageError::ConflictingCheckpoint(first.height));
                }
                new_batches = &batches[1..];
            }
            expected_height = checkpoint.height + 1;
            parent = Some(checkpoint.hash);
        } else if let Some((name, tables)) = profile_to_bind {
            tx.prepare_cached(
                "INSERT INTO index_projection (id, name, table_names) VALUES (1, ?1, ?2)",
            )?
            .execute(params![name, tables])?;
        }
        for batch in new_batches {
            require_height(expected_height, batch.height)?;
            if parent.is_some_and(|hash| hash != batch.parent_hash) {
                return Err(StorageError::WrongParent(batch.height));
            }
            parent = Some(batch.hash);
            expected_height = expected_height
                .checked_add(1)
                .ok_or(StorageError::HeightCapacity)?;
        }

        let last = batches.last().expect("checked nonempty block group");
        history::apply(&tx, new_batches, last.height, retention, projection)?;
        if !new_batches.is_empty() {
            facts::write(&tx, new_batches)?;
            write_aggregates(&tx, new_batches)?;
            tx.prepare_cached(
                "INSERT INTO index_checkpoint (id, first_height, height, hash)
                 VALUES (1, ?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET height = excluded.height, hash = excluded.hash",
            )?
            .execute(params![first_height, last.height, last.hash.as_slice()])?;
        }
        Ok(tx.commit()?)
    }

    /// Applies tightened retention when there is no new stable block to commit.
    pub fn prune(
        &mut self,
        expected_checkpoint: &Checkpoint,
        retention: &RetentionPolicy,
    ) -> Result<(), StorageError> {
        self.prune_projected(expected_checkpoint, retention, None)
    }

    pub(crate) fn prune_projected(
        &mut self,
        expected_checkpoint: &Checkpoint,
        retention: &RetentionPolicy,
        projection: Option<Projection>,
    ) -> Result<(), StorageError> {
        validate_retention(retention)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if read_checkpoint(&tx)?.map(|(_, checkpoint)| checkpoint) != Some(*expected_checkpoint) {
            return Err(StorageError::CheckpointChanged);
        }
        verify_projection(&tx, true, projection)?;
        history::apply(&tx, &[], expected_checkpoint.height, retention, projection)?;
        Ok(tx.commit()?)
    }

    /// Reports retained projection output through the checkpoint, if the table
    /// is supported by the recorded projection. An unnamed projection relies
    /// on its caller to identify the event types it supports.
    pub fn coverage(&self, table: HistoryTable) -> Result<Option<HistoryCoverage>, StorageError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT first_height, height, incomplete_through_height, last_seq - first_seq + 1,
                total_bytes - prefix_bytes,
                (SELECT height FROM history_event WHERE table_id = ?1 AND seq = first_seq)
             FROM index_checkpoint, history_retention WHERE id = 1 AND table_id = ?1
                AND NOT EXISTS (
                    SELECT 1 FROM index_projection
                    WHERE instr(',' || table_names || ',', ',' || ?2 || ',') = 0
                )",
        )?;
        Ok(stmt
            .query_row(params![schema::table_id(table), table.as_str()], |row| {
                let first_indexed_height = row.get::<_, u64>(0)?;
                let indexed_through_height = row.get::<_, u64>(1)?;
                let incomplete_through = row.get::<_, Option<u64>>(2)?;
                let complete_from = incomplete_through.map_or(first_indexed_height, |height| {
                    first_indexed_height.max(height + 1)
                });
                Ok(HistoryCoverage {
                    first_indexed_height,
                    indexed_through_height,
                    complete_from_height: (complete_from <= indexed_through_height)
                        .then_some(complete_from),
                    retained_rows: row.get(3)?,
                    retained_payload_bytes: row.get(4)?,
                    oldest_retained_height: row.get(5)?,
                })
            })
            .optional()?)
    }

    pub fn check_projection(&self, projection: Option<Projection>) -> Result<(), StorageError> {
        verify_projection(&self.conn, self.checkpoint()?.is_some(), projection)?;
        Ok(())
    }

    pub fn recent_events(
        &self,
        table: HistoryTable,
        limit: u64,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT height, ordinal, payload FROM history_event WHERE table_id = ?1
             ORDER BY seq DESC LIMIT ?2",
        )?;
        read_events(stmt.query(params![schema::table_id(table), limit.min(i64::MAX as u64)])?)
    }

    /// Returns up to 200 retained matching transfers in newest-first order.
    /// `before` is exclusive. A self-transfer appears once in `Both`.
    pub fn transfer_events(
        &self,
        address: &str,
        direction: TransferDirection,
        before: Option<EventCursor>,
        limit: u64,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let id = schema::table_id(HistoryTable::CoinTransfer);
        let tx = self.conn.unchecked_transaction()?;
        let max_seq = match before {
            Some(cursor) => history::sequence_before(&tx, id, cursor)?,
            None => i64::MAX as u64,
        };
        let query = match direction {
            TransferDirection::From =>
                "SELECT height, ordinal, payload FROM history_event
                 WHERE sender = ?1 AND seq <= ?2 AND table_id = ?4 ORDER BY seq DESC LIMIT ?3",
            TransferDirection::To =>
                "SELECT height, ordinal, payload FROM history_event
                 WHERE receiver = ?1 AND seq <= ?2 AND table_id = ?4 ORDER BY seq DESC LIMIT ?3",
            TransferDirection::Both =>
                "WITH sent AS (
                    SELECT seq FROM history_event WHERE sender = ?1 AND seq <= ?2 AND table_id = ?4
                    ORDER BY seq DESC LIMIT ?3
                 ), received AS (
                    SELECT seq FROM history_event WHERE receiver = ?1 AND seq <= ?2 AND table_id = ?4
                    ORDER BY seq DESC LIMIT ?3
                 )
                 SELECT e.height, e.ordinal, e.payload
                 FROM (SELECT seq FROM sent UNION SELECT seq FROM received) AS matched
                 JOIN history_event AS e ON e.table_id = ?4 AND e.seq = matched.seq
                 ORDER BY e.seq DESC LIMIT ?3",
        };
        let events = {
            let mut stmt = tx.prepare_cached(query)?;
            read_events(stmt.query(params![address, max_seq, limit.min(200), id])?)?
        };
        tx.commit()?;
        Ok(events)
    }

    /// Reclaims up to `max_pages` unused database pages and returns the number
    /// removed. SQLite may retain WAL frames until readers release their snapshots.
    pub fn reclaim_space(&mut self, max_pages: u32) -> Result<u64, StorageError> {
        if max_pages == 0 {
            return Ok(0);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = tx.pragma_query_value(None, "page_count", |row| row.get::<_, u64>(0))?;
        tx.pragma(None, "incremental_vacuum", max_pages, |_| Ok(()))?;
        let after = tx.pragma_query_value(None, "page_count", |row| row.get::<_, u64>(0))?;
        tx.commit()?;
        Ok(before.saturating_sub(after))
    }

    /// Returns the cumulative value over the indexed blocks from `first_height`.
    pub fn aggregate(&self, scope: &str, key: &str) -> Result<Option<i64>, StorageError> {
        Ok(self
            .conn
            .prepare_cached("SELECT value FROM index_aggregate WHERE scope = ?1 AND key = ?2")?
            .query_row(params![scope, key], |row| row.get(0))
            .optional()?)
    }

    /// Enumerates accounts in stable key order for a separate balance snapshot reader.
    pub fn account_addresses_after(
        &self,
        after: Option<&str>,
        limit: u64,
    ) -> Result<Vec<String>, StorageError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT address FROM query_account WHERE address > ?1 ORDER BY address LIMIT ?2",
        )?;
        let addresses = stmt
            .query_map(
                params![after.unwrap_or_default(), limit.min(20_000)],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(addresses)
    }

    /// Atomically publishes externally verified balances against the current scan anchor.
    pub fn replace_rankings(
        &mut self,
        ranking_head: &Checkpoint,
        scanned_anchor: &Checkpoint,
        entries: &[RankBalance],
    ) -> Result<(), StorageError> {
        self.replace_rankings_precise(ranking_head, scanned_anchor, entries, &Default::default())
    }

    /// Optional extension for HAC balances below one zhu. Keep the V1
    /// integer column and old snapshot readers usable without a rebuild.
    pub fn replace_rankings_precise(
        &mut self,
        ranking_head: &Checkpoint,
        scanned_anchor: &Checkpoint,
        entries: &[RankBalance],
        fractions: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), StorageError> {
        if ranking_head.height < scanned_anchor.height
            || (ranking_head.height == scanned_anchor.height
                && ranking_head.hash != scanned_anchor.hash)
            || entries.len() > 300
        {
            return Err(StorageError::InvalidRankings);
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut sizes = [0usize; 3];
        for entry in entries {
            sizes[entry.coin.id() as usize - 1] += 1;
            if entry.address.is_empty()
                || entry.address.len() > 50
                || entry.atomic > i64::MAX as u64
                || sizes[entry.coin.id() as usize - 1] > 100
                || !seen.insert((entry.coin, &entry.address))
            {
                return Err(StorageError::InvalidRankings);
            }
        }
        for (address, digits) in fractions {
            if !seen.contains(&(RankCoin::Hac, address))
                || digits.is_empty()
                || digits.len() > 240
                || !digits.bytes().all(|c| c.is_ascii_digit())
                || digits.ends_with('0')
            {
                return Err(StorageError::InvalidRankings);
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if read_checkpoint(&tx)?.map(|(_, checkpoint)| checkpoint) != Some(*scanned_anchor) {
            return Err(StorageError::CheckpointChanged);
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS query_hac_fraction (
                address TEXT PRIMARY KEY, digits TEXT NOT NULL
             ) STRICT, WITHOUT ROWID;
             CREATE TRIGGER IF NOT EXISTS clear_hac_fraction AFTER DELETE ON query_ranking
             WHEN OLD.coin=1 BEGIN DELETE FROM query_hac_fraction WHERE address=OLD.address; END;
             DELETE FROM query_ranking;
             DELETE FROM query_hac_fraction;",
        )?;
        {
            let mut insert = tx.prepare_cached("INSERT INTO query_hac_fraction VALUES (?1,?2)")?;
            for (address, digits) in fractions {
                insert.execute(params![address, digits])?;
            }
        }
        {
            let mut insert = tx.prepare_cached("INSERT INTO query_ranking VALUES (?1,?2,?3)")?;
            for row in entries {
                insert.execute(params![row.coin.id(), row.address, row.atomic])?;
            }
        }
        tx.execute(
            "INSERT INTO query_ranking_head VALUES (1,?1,?2,?3,?4)
            ON CONFLICT(id) DO UPDATE SET height=excluded.height,hash=excluded.hash,
            anchor_height=excluded.anchor_height,anchor_hash=excluded.anchor_hash",
            params![
                ranking_head.height,
                ranking_head.hash,
                scanned_anchor.height,
                scanned_anchor.hash
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn read_events(mut rows: rusqlite::Rows<'_>) -> Result<Vec<StoredEvent>, StorageError> {
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let payload = row.get_ref(2)?.as_blob().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Blob,
                Box::new(error),
            )
        })?;
        events.push(StoredEvent {
            height: row.get(0)?,
            ordinal: row.get(1)?,
            payload: serde_json::from_slice(payload)?,
        });
    }
    Ok(events)
}

fn read_checkpoint(conn: &Connection) -> rusqlite::Result<Option<(u64, Checkpoint)>> {
    conn.prepare_cached("SELECT first_height, height, hash FROM index_checkpoint WHERE id = 1")?
        .query_row((), |row| {
            Ok((
                row.get(0)?,
                Checkpoint {
                    height: row.get(1)?,
                    hash: row.get(2)?,
                },
            ))
        })
        .optional()
}

fn verify_projection(
    conn: &Connection,
    has_checkpoint: bool,
    projection: Option<Projection>,
) -> Result<Option<(&'static str, String)>, StorageError> {
    let stored = conn
        .prepare_cached("SELECT name, table_names FROM index_projection WHERE id = 1")?
        .query_row((), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()?;
    let requested = projection.map(|projection| {
        let tables = HistoryTable::ALL
            .into_iter()
            .filter(|table| projection.tables.contains(table))
            .map(HistoryTable::as_str)
            .collect::<Vec<_>>()
            .join(",");
        (projection.name, tables)
    });

    match (&stored, &requested) {
        (None, _) if !has_checkpoint => return Ok(requested),
        (None, None) => return Ok(None),
        (Some((name, tables)), Some((requested_name, requested_tables)))
            if name == requested_name && tables == requested_tables =>
        {
            return Ok(None);
        }
        _ => {}
    }
    let label = |name: &str, tables: &str| format!("{name} [{tables}]");
    Err(StorageError::ProjectionMismatch {
        stored: stored.map_or_else(
            || "unnamed".to_owned(),
            |(name, tables)| label(&name, &tables),
        ),
        requested: requested.map_or_else(
            || "unnamed".to_owned(),
            |(name, tables)| label(name, &tables),
        ),
    })
}

fn validate_retention(retention: &RetentionPolicy) -> Result<(), StorageError> {
    retention
        .validate()
        .map_err(|error| StorageError::InvalidRetention(error.to_string()))
}

fn require_height(expected: u64, actual: u64) -> Result<(), StorageError> {
    if expected != actual {
        return Err(StorageError::UnexpectedHeight { expected, actual });
    }
    Ok(())
}

fn write_aggregates(conn: &Connection, batches: &[BlockBatch]) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO index_aggregate (scope, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(scope, key) DO UPDATE SET value = value + excluded.value",
    )?;
    let deltas = || batches.iter().flat_map(|batch| &batch.aggregates);
    // Preserve the original sequence for signed deltas, overflows and
    // high-cardinality extensions. Nothing is written before that decision.
    let mut totals = std::collections::BTreeMap::new();
    let merged = batches.len() > 1
        && deltas().all(|d| {
            let total = totals.entry((&d.scope, &d.key)).or_insert(0i64);
            let Some(next) = total.checked_add(d.amount) else {
                return false;
            };
            *total = next;
            d.amount >= 0 && totals.len() <= 32
        });
    if merged {
        for ((scope, key), amount) in totals {
            stmt.execute(params![scope, key, amount])?;
        }
    } else {
        for d in deltas() {
            stmt.execute(params![d.scope, d.key, d.amount])?;
        }
    }
    Ok(())
}
