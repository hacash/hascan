use std::{io, ops::Range};

use rusqlite::{Connection, Statement, params};

use super::{BlockBatch, StorageError, schema::table_id};
use crate::policy::{HistoryTable, Projection, RetentionPolicy, TableRetention};

const TABLE_COUNT: usize = HistoryTable::ALL.len();
const MAX_COUNTER: u64 = i64::MAX as u64;

#[derive(Default)]
struct Incoming<'a> {
    payloads: Vec<u8>,
    // Collected from newest to oldest to stop encoding as soon as a limit binds.
    events: Vec<EncodedEvent<'a>>,
    omitted_through: Option<u64>,
}

struct EncodedEvent<'a> {
    height: u64,
    ordinal: usize,
    payload: Range<usize>,
    sender: Option<&'a str>,
    receiver: Option<&'a str>,
    coin_kind: Option<u64>,
}

pub(super) fn apply(
    conn: &Connection,
    batches: &[BlockBatch],
    height: u64,
    retention: &RetentionPolicy,
    projection: Option<Projection>,
) -> Result<(), StorageError> {
    let cutoff = retention
        .rolling_blocks
        .and_then(|blocks| height.checked_sub(blocks));
    let mut rules = [TableRetention::default(); TABLE_COUNT];
    for (&table, &rule) in &retention.tables {
        rules[table_id(table) as usize - 1] = rule;
    }
    let incoming = select_incoming(batches, cutoff, &rules, projection)?;
    let mut sql = HistoryStatements::new(conn)?;
    for table in HistoryTable::ALL {
        if !table.is_history() {
            continue;
        }
        let id = table_id(table);
        let rule = rules[id as usize - 1];
        let pending = &incoming[id as usize - 1];
        if pending.events.is_empty()
            && pending.omitted_through.is_none()
            && cutoff.is_none()
            && rule == TableRetention::default()
        {
            continue;
        }
        let mut state = sql.state.query_row([id], TableState::read)?;
        let prior = state;
        state.incomplete_through = state
            .incomplete_through
            .max(cutoff)
            .max(pending.omitted_through);
        sql.prune(id, &mut state, pending, cutoff, rule)?;
        sql.insert(id, table, &mut state, pending)?;
        if prior != state {
            sql.update.execute(params![
                id,
                state.incomplete_through,
                state.first_seq,
                state.last_seq,
                state.prefix_bytes,
                state.total_bytes
            ])?;
        }
    }
    Ok(())
}

fn select_incoming<'a>(
    batches: &'a [BlockBatch],
    cutoff: Option<u64>,
    rules: &[TableRetention; TABLE_COUNT],
    projection: Option<Projection>,
) -> Result<[Incoming<'a>; TABLE_COUNT], StorageError> {
    let mut tables = std::array::from_fn::<Incoming<'a>, TABLE_COUNT, _>(|_| Incoming::default());
    for batch in batches.iter().rev() {
        for (ordinal, event) in batch.events.iter().enumerate().rev() {
            if let Some(projection) = projection
                && !projection.tables.contains(&event.table)
            {
                return Err(StorageError::UndeclaredHistoryTable {
                    projection: projection.name,
                    table: event.table,
                });
            }
            if !event.table.is_history() {
                continue;
            }
            let index = table_id(event.table) as usize - 1;
            let rule = rules[index];
            let table = &mut tables[index];
            if table.omitted_through.is_some() {
                continue;
            }
            let start = table.payloads.len();
            if cutoff.is_some_and(|cutoff| batch.height <= cutoff)
                || rule
                    .max_rows
                    .is_some_and(|limit| table.events.len() as u64 >= limit)
                || !append_payload(&mut table.payloads, &event.payload, rule.max_payload_bytes)?
            {
                table.omitted_through = Some(batch.height);
                continue;
            }
            let field = |name| event.payload.get(name).and_then(serde_json::Value::as_str);
            let (sender, receiver) = match event.table {
                HistoryTable::CoinTransfer => (field("from"), field("to")),
                HistoryTable::DefiOperate => (field("addr1"), field("addr2")),
                HistoryTable::ContractUpdate => (field("address"), None),
                _ => (None, None),
            };
            table.events.push(EncodedEvent {
                height: batch.height,
                ordinal,
                payload: start..table.payloads.len(),
                sender,
                receiver,
                coin_kind: (event.table == HistoryTable::CoinTransfer)
                    .then(|| super::facts::coin_kind(&event.payload))
                    .flatten(),
            });
        }
    }
    Ok(tables)
}

fn append_payload(
    bytes: &mut Vec<u8>,
    payload: &serde_json::Value,
    limit: Option<u64>,
) -> Result<bool, serde_json::Error> {
    let Some(limit) = limit.and_then(|limit| usize::try_from(limit).ok()) else {
        serde_json::to_writer(bytes, payload)?;
        return Ok(true);
    };
    let start = bytes.len();
    if start >= limit {
        return Ok(false);
    }
    let mut writer = LimitedPayload::new(bytes, limit);
    let result = serde_json::to_writer(&mut writer, payload);
    if writer.exceeded {
        writer.bytes.truncate(start);
        return Ok(false);
    }
    result.map(|()| true)
}

pub(super) struct LimitedPayload<'a> {
    bytes: &'a mut Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl<'a> LimitedPayload<'a> {
    pub(super) fn new(bytes: &'a mut Vec<u8>, limit: usize) -> Self {
        Self {
            bytes,
            limit,
            exceeded: false,
        }
    }
    pub(super) fn exceeded(&self) -> bool {
        self.exceeded
    }
}

impl io::Write for LimitedPayload<'_> {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        if chunk.len() > self.limit - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("history payload limit reached"));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TableState {
    incomplete_through: Option<u64>,
    first_seq: u64,
    last_seq: u64,
    prefix_bytes: u64,
    total_bytes: u64,
}

impl TableState {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            incomplete_through: row.get(0)?,
            first_seq: row.get(1)?,
            last_seq: row.get(2)?,
            prefix_bytes: row.get(3)?,
            total_bytes: row.get(4)?,
        })
    }
}

struct HistoryStatements<'a> {
    state: rusqlite::CachedStatement<'a>,
    update: rusqlite::CachedStatement<'a>,
    boundary: rusqlite::CachedStatement<'a>,
    delete: rusqlite::CachedStatement<'a>,
    insert: rusqlite::CachedStatement<'a>,
    rebase_bytes: rusqlite::CachedStatement<'a>,
}

impl<'a> HistoryStatements<'a> {
    fn new(conn: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            state: conn.prepare_cached(
                "SELECT incomplete_through_height, first_seq, last_seq, prefix_bytes, total_bytes
                 FROM history_retention WHERE table_id = ?1",
            )?,
            update: conn.prepare_cached(
                "UPDATE history_retention SET incomplete_through_height = ?2, first_seq = ?3,
                    last_seq = ?4, prefix_bytes = ?5, total_bytes = ?6 WHERE table_id = ?1",
            )?,
            boundary: conn.prepare_cached(
                "SELECT height, end_byte FROM history_event WHERE table_id = ?1 AND seq = ?2",
            )?,
            delete: conn.prepare_cached(
                "DELETE FROM history_event WHERE table_id = ?1 AND seq <= ?2",
            )?,
            insert: conn.prepare_cached(
                "INSERT INTO history_event (table_id, seq, height, ordinal, end_byte, payload, sender, receiver, coin_kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?,
            rebase_bytes: conn.prepare_cached(
                "UPDATE history_event SET end_byte = end_byte - ?2 WHERE table_id = ?1",
            )?,
        })
    }

    fn prune(
        &mut self,
        id: i64,
        state: &mut TableState,
        pending: &Incoming<'_>,
        cutoff: Option<u64>,
        rule: TableRetention,
    ) -> rusqlite::Result<()> {
        if state.first_seq > state.last_seq {
            return Ok(());
        }
        let last = state.last_seq;
        let mut delete_through = state.first_seq - 1;
        if pending.omitted_through.is_some() {
            // Every stored row precedes every incoming row. An omitted incoming
            // row therefore puts the entire stored prefix outside the limits.
            delete_through = last;
        } else {
            if let Some(cap) = rule.max_rows {
                let allowed_old = cap.saturating_sub(pending.events.len() as u64);
                delete_through = delete_through.max(last.saturating_sub(allowed_old));
            }
            if let Some(height) = cutoff
                && delete_through < last
            {
                let first = delete_through + 1;
                if read_boundary(&mut self.boundary, id, first)?.0 <= height {
                    let first_newer = find_first(first + 1, last + 1, |seq| {
                        Ok(read_boundary(&mut self.boundary, id, seq)?.0 > height)
                    })?;
                    delete_through = first_newer - 1;
                }
            }
            if let Some(cap) = rule.max_payload_bytes
                && delete_through < last
            {
                let allowed_old = cap.saturating_sub(pending.payloads.len() as u64);
                let minimum_boundary = state.total_bytes.saturating_sub(allowed_old);
                let remaining_prefix = if delete_through >= state.first_seq {
                    read_boundary(&mut self.boundary, id, delete_through)?.1
                } else {
                    state.prefix_bytes
                };
                if minimum_boundary > remaining_prefix {
                    delete_through = find_first(delete_through + 1, last, |seq| {
                        Ok(read_boundary(&mut self.boundary, id, seq)?.1 >= minimum_boundary)
                    })?;
                }
            }
        }
        if delete_through >= state.first_seq {
            let (height, end_byte) = read_boundary(&mut self.boundary, id, delete_through)?;
            self.delete.execute(params![id, delete_through])?;
            state.incomplete_through = state.incomplete_through.max(Some(height));
            if delete_through == last {
                state.first_seq = 1;
                state.last_seq = 0;
                state.prefix_bytes = 0;
                state.total_bytes = 0;
            } else {
                state.first_seq = delete_through + 1;
                state.prefix_bytes = end_byte;
            }
        }
        Ok(())
    }

    fn insert(
        &mut self,
        id: i64,
        table: HistoryTable,
        state: &mut TableState,
        pending: &Incoming<'_>,
    ) -> Result<(), StorageError> {
        let incoming_bytes = pending.payloads.len() as u64;
        if incoming_bytes > MAX_COUNTER - state.total_bytes && state.prefix_bytes > 0 {
            self.rebase_bytes.execute(params![id, state.prefix_bytes])?;
            state.total_bytes -= state.prefix_bytes;
            state.prefix_bytes = 0;
        }
        if incoming_bytes > MAX_COUNTER - state.total_bytes
            || pending.events.len() as u64 > MAX_COUNTER - state.last_seq
        {
            return Err(StorageError::HistoryCapacity(table));
        }
        for event in pending.events.iter().rev() {
            let payload = &pending.payloads[event.payload.clone()];
            state.last_seq += 1;
            state.total_bytes += payload.len() as u64;
            self.insert.execute(params![
                id,
                state.last_seq,
                event.height,
                event.ordinal,
                state.total_bytes,
                payload,
                event.sender,
                event.receiver,
                event.coin_kind,
            ])?;
        }
        Ok(())
    }
}

fn read_boundary(stmt: &mut Statement<'_>, id: i64, seq: u64) -> rusqlite::Result<(u64, u64)> {
    stmt.query_row(params![id, seq], |row| Ok((row.get(0)?, row.get(1)?)))
}

pub(super) fn sequence_before(
    conn: &Connection,
    id: i64,
    cursor: super::EventCursor,
) -> rusqlite::Result<u64> {
    let (first, last): (u64, u64) = conn
        .prepare_cached("SELECT first_seq, last_seq FROM history_retention WHERE table_id = ?1")?
        .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut read = conn.prepare_cached(
        "SELECT height, ordinal FROM history_event WHERE table_id = ?1 AND seq = ?2",
    )?;
    let point = (cursor.height, cursor.ordinal);
    let boundary = find_first(first, last + 1, |seq| {
        let event: (u64, u64) =
            read.query_row(params![id, seq], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(event >= point)
    })?;
    Ok(boundary - 1)
}

// `end` is the fallback if no earlier sequence meets the monotone predicate.
fn find_first(
    mut start: u64,
    mut end: u64,
    mut matches: impl FnMut(u64) -> rusqlite::Result<bool>,
) -> rusqlite::Result<u64> {
    while start < end {
        let mid = start + (end - start) / 2;
        if matches(mid)? {
            end = mid;
        } else {
            start = mid + 1;
        }
    }
    Ok(start)
}
