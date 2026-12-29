use std::{collections::BTreeMap, path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    BlockHash, Checkpoint, EventCursor, StorageError, StoredEvent, facts, history, read_checkpoint,
    schema,
};
use crate::{HistoryTable, RankCoin};

pub mod receipts;
mod results;

const TRANSFER_SCOPE: &str = "top_level_declarations";
const MAX_OFFSET: u64 = 10_000;
const ROW_BYTES_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    Complete,
    Partial,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueryCoverage {
    pub state: CoverageState,
    /// Completeness is relative to this projection, even on an empty page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    pub first_indexed_height: Option<u64>,
    pub indexed_through_height: Option<u64>,
    pub complete_from_height: Option<u64>,
    pub oldest_retained_height: Option<u64>,
    pub retained_rows: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueryProblem {
    pub code: &'static str,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct QueryReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<QueryProblem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<QueryCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl QueryReply {
    fn success(data: Value, coverage: QueryCoverage, next_cursor: Option<String>) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
            coverage: Some(coverage),
            next_cursor,
        }
    }

    pub fn error(
        code: &'static str,
        message: impl Into<String>,
        coverage: Option<QueryCoverage>,
    ) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(QueryProblem {
                code,
                message: message.into(),
            }),
            coverage,
            next_cursor: None,
        }
    }

    pub fn http_status(&self) -> u16 {
        match self.error.as_ref().map(|error| error.code) {
            None => 200,
            Some("bad_request") => 400,
            Some("not_found") => 404,
            Some(
                "not_projected" | "not_scanned" | "height_unavailable" | "ranking_unavailable",
            ) => 409,
            Some("busy") => 503,
            Some("row_too_large") => 413,
            Some(_) => 500,
        }
    }
}

pub struct QueryStore {
    conn: Connection,
}

impl QueryStore {
    /// Opens an existing index without initializing, migrating or creating it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(2))?;
        conn.set_prepared_statement_cache_capacity(64);
        schema::validate_reader(&conn)?;
        Ok(Self { conn })
    }

    /// Reads data and its coverage from one SQLite snapshot, including during scans.
    pub fn query(
        &self,
        route: &str,
        params: &[(String, String)],
    ) -> Result<QueryReply, StorageError> {
        if receipts::is_route(route) {
            return receipts::reply(None, route, params);
        }
        let tx = self.conn.unchecked_transaction()?;
        let ctx = Snapshot::load(&tx)?;
        let result = finish(dispatch(&ctx, route, &Params(params)))?;
        tx.commit()?;
        Ok(result)
    }
}

fn finish(result: QueryResult<QueryReply>) -> Result<QueryReply, StorageError> {
    Ok(match result {
        Ok(reply) => reply,
        Err(Failure::Sql(StorageError::QueryRowTooLarge)) => QueryReply::error(
            "row_too_large",
            "a row exceeds the query payload limit",
            None,
        ),
        Err(Failure::Sql(error)) => return Err(error),
        Err(Failure::Request(message)) => QueryReply::error("bad_request", message, None),
        Err(Failure::Unavailable(coverage, code, message)) => {
            QueryReply::error(code, message, Some(*coverage))
        }
    })
}

enum Failure {
    Sql(StorageError),
    Request(String),
    Unavailable(Box<QueryCoverage>, &'static str, &'static str),
}

impl From<StorageError> for Failure {
    fn from(error: StorageError) -> Self {
        Self::Sql(error)
    }
}
impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error.into())
    }
}
impl From<serde_json::Error> for Failure {
    fn from(error: serde_json::Error) -> Self {
        Self::Sql(error.into())
    }
}

type QueryResult<T> = Result<T, Failure>;

struct Snapshot<'a> {
    conn: &'a Connection,
    checkpoint: Option<(u64, Checkpoint)>,
    projection: Option<(String, String)>,
}

impl<'a> Snapshot<'a> {
    fn load(conn: &'a Connection) -> rusqlite::Result<Self> {
        let projection = conn
            .prepare_cached("SELECT name,table_names FROM index_projection WHERE id=1")?
            .query_row((), |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        Ok(Self {
            conn,
            checkpoint: read_checkpoint(conn)?,
            projection,
        })
    }

    fn support(&self, table: HistoryTable) -> bool {
        self.projection
            .as_ref()
            .is_some_and(|(_, tables)| tables.split(',').any(|name| name == table.as_str()))
    }

    fn range(&self) -> QueryCoverage {
        let first = self.checkpoint.map(|(first, _)| first);
        QueryCoverage {
            scope: None,
            state: match first {
                None => CoverageState::Unavailable,
                Some(1) => CoverageState::Complete,
                Some(_) => CoverageState::Partial,
            },
            reason: match first {
                None => Some("not_scanned"),
                Some(1) => None,
                Some(_) => Some("scan_started_late"),
            },
            first_indexed_height: first,
            indexed_through_height: self.checkpoint.map(|(_, checkpoint)| checkpoint.height),
            complete_from_height: first,
            oldest_retained_height: None,
            retained_rows: None,
        }
    }

    fn coverage(&self, dataset: HistoryTable, history: bool) -> rusqlite::Result<QueryCoverage> {
        let mut range = self.range();
        if dataset == HistoryTable::CoinTransfer {
            range.scope = Some(TRANSFER_SCOPE);
        }
        if range.state == CoverageState::Unavailable {
            return Ok(range);
        }
        if !self.support(dataset) {
            range.state = CoverageState::Unavailable;
            range.reason = Some("not_projected");
            range.complete_from_height = None;
            return Ok(range);
        }
        if history {
            let (pruned, rows, oldest): (Option<u64>, u64, Option<u64>) = self
                .conn
                .prepare_cached(
                    "SELECT incomplete_through_height,last_seq-first_seq+1,
                    (SELECT height FROM history_event WHERE table_id=?1 AND seq=first_seq)
                 FROM history_retention WHERE table_id=?1",
                )?
                .query_row([schema::table_id(dataset)], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            range.retained_rows = Some(rows);
            range.oldest_retained_height = oldest;
            if let Some(pruned) = pruned
                && pruned >= range.first_indexed_height.unwrap_or_default()
            {
                range.state = CoverageState::Partial;
                range.reason = Some("history_pruned");
                range.complete_from_height = pruned
                    .checked_add(1)
                    .filter(|height| Some(*height) <= range.indexed_through_height);
            }
        }
        Ok(range)
    }

    fn require(&self, dataset: HistoryTable, history: bool) -> QueryResult<QueryCoverage> {
        available(self.coverage(dataset, history)?)
    }

    fn require_any(&self, required: &[HistoryTable]) -> QueryResult<QueryCoverage> {
        let mut range = self.range();
        if range.state == CoverageState::Unavailable {
            return available(range);
        }
        let count = required
            .iter()
            .filter(|&&table| self.support(table))
            .count();
        if count == 0 {
            range.state = CoverageState::Unavailable;
            range.reason = Some("not_projected");
            range.complete_from_height = None;
        } else if count != required.len() {
            range.state = CoverageState::Partial;
            range.reason = Some("not_projected");
        }
        available(range)
    }

    fn status(&self) -> QueryReply {
        let projection = self.projection.as_ref().map(|(name, tables)| json!({"name": name, "datasets": tables.split(',').collect::<Vec<_>>() }));
        let checkpoint = self.checkpoint.map(|(_, checkpoint)| json!({"height": checkpoint.height, "hash": hex_hash(checkpoint.hash)}));
        QueryReply::success(
            json!({"version": 1, "checkpoint": checkpoint, "projection": projection}),
            self.range(),
            None,
        )
    }
}

fn available(range: QueryCoverage) -> QueryResult<QueryCoverage> {
    if range.state != CoverageState::Unavailable {
        return Ok(range);
    }
    if range.reason == Some("not_scanned") {
        Err(Failure::Unavailable(
            Box::new(range),
            "not_scanned",
            "no stable block has been indexed",
        ))
    } else {
        Err(Failure::Unavailable(
            Box::new(range),
            "not_projected",
            "dataset is outside the recorded projection",
        ))
    }
}

fn dispatch(ctx: &Snapshot<'_>, route: &str, params: &Params<'_>) -> QueryResult<QueryReply> {
    match route {
        "status" => Ok(ctx.status()),
        "coin/transfer" => results::transfers(ctx, params),
        "defi/operate" => results::operations(ctx, params),
        "address/count" => results::accounts(ctx, params),
        "chain/active" => results::activity(ctx),
        "ranking/top100" => results::ranking(ctx, params),
        "ecosystem/assets" => results::catalog(ctx, params, HistoryTable::AssetCreate),
        "ecosystem/asset" => results::asset(ctx, params),
        "ecosystem/asset/issuers" => results::issuers(ctx, params),
        "ecosystem/contracts" => results::catalog(ctx, params, HistoryTable::ContractDeploy),
        "ecosystem/contract" => results::contract(ctx, params),
        "ecosystem/contract/detail" => results::contract_detail(ctx, params),
        "ecosystem/contract/updates" => results::updates(ctx, params),
        "ecosystem/contract/calls" => results::calls(ctx, params),
        "ecosystem/stats" => results::stats(ctx),
        "p2sh/list" => results::scripts(ctx, params),
        "block/summary" => results::block_summary(ctx, params),
        _ if route.starts_with("history/") => {
            results::raw_history(ctx, params, route.trim_start_matches("history/"))
        }
        _ => Ok(QueryReply::error("not_found", "unknown query route", None)),
    }
}

struct Params<'a>(&'a [(String, String)]);

impl<'a> Params<'a> {
    fn values(&self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn get(&self, key: &str) -> QueryResult<Option<&str>> {
        let mut values = self
            .0
            .iter()
            .filter(|(name, _)| name == key)
            .map(|(_, value)| value.as_str());
        let value = values.next();
        if values.next().is_some() {
            return Err(bad(format!("{key} may only be supplied once")));
        }
        Ok(value)
    }

    fn number(&self, key: &str) -> QueryResult<Option<u64>> {
        self.get(key)?
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| bad(format!("{key} must be an unsigned integer")))
            })
            .transpose()
    }

    fn limit(&self, default: u64, cap: u64) -> QueryResult<u64> {
        let limit = self.number("limit")?.unwrap_or(default);
        if !(1..=cap).contains(&limit) {
            return Err(bad(format!("limit must be between 1 and {cap}")));
        }
        Ok(limit)
    }

    fn page(&self, default: u64, cap: u64) -> QueryResult<Page> {
        let limit = self.limit(default, cap)?;
        let page = self.number("page")?;
        if page == Some(0) {
            return Err(bad("page must be greater than zero"));
        }
        let before = self.get("cursor")?.map(parse_cursor).transpose()?;
        if before.is_some() && page.is_some() {
            return Err(bad("cursor cannot be combined with page"));
        }
        let offset = (page.unwrap_or(1) - 1)
            .checked_mul(limit)
            .filter(|offset| *offset <= MAX_OFFSET)
            .ok_or_else(|| bad("page is too deep; use next_cursor"))?;
        Ok(Page {
            limit,
            offset,
            before,
        })
    }
}

fn bad(message: impl Into<String>) -> Failure {
    Failure::Request(message.into())
}

fn parse_cursor(raw: &str) -> QueryResult<EventCursor> {
    let (height, ordinal) = raw
        .split_once(':')
        .ok_or_else(|| bad("cursor is invalid"))?;
    let number = |value: &str| {
        value
            .parse::<u64>()
            .ok()
            .filter(|value| *value <= i64::MAX as u64)
            .ok_or_else(|| bad("cursor is invalid"))
    };
    Ok(EventCursor {
        height: number(height)?,
        ordinal: number(ordinal)?,
    })
}

fn encode_cursor(row: &StoredEvent) -> String {
    format!("{}:{}", row.height, row.ordinal)
}

#[derive(Clone, Copy)]
struct Page {
    limit: u64,
    offset: u64,
    before: Option<EventCursor>,
}

impl Page {
    fn finish(self, (mut rows, byte_limited): ReadRows) -> (Vec<StoredEvent>, Option<String>) {
        let cursor = if rows.len() > self.limit as usize || byte_limited {
            rows.truncate(self.limit as usize);
            rows.last().map(encode_cursor)
        } else {
            None
        };
        (rows, cursor)
    }
}

enum Filter<'a> {
    None,
    From(&'a str),
    To(&'a str),
    Both(&'a str),
}

type ReadRows = (Vec<StoredEvent>, bool);

fn read_query_rows(mut rows: rusqlite::Rows<'_>) -> Result<ReadRows, StorageError> {
    let mut events = Vec::new();
    let mut used = 0;
    while let Some(row) = rows.next()? {
        let payload = row.get_ref(2)?.as_blob().map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Blob, Box::new(err))
        })?;
        if payload.len() > ROW_BYTES_LIMIT - used {
            if events.is_empty() {
                return Err(StorageError::QueryRowTooLarge);
            }
            return Ok((events, true));
        }
        used += payload.len();
        events.push(StoredEvent {
            height: row.get(0)?,
            ordinal: row.get(1)?,
            payload: serde_json::from_slice(payload)?,
        });
    }
    Ok((events, false))
}

fn history_rows(
    conn: &Connection,
    table: HistoryTable,
    page: Page,
    filter: Filter<'_>,
    coin_kind: Option<u64>,
) -> Result<ReadRows, StorageError> {
    let id = schema::table_id(table);
    let before = match page.before {
        Some(cursor) => history::sequence_before(conn, id, cursor)?,
        None => i64::MAX as u64,
    };
    let limit = page.limit + 1;
    let restrict_coin = match (table, coin_kind) {
        (HistoryTable::CoinTransfer, Some(kind @ 1..=4)) => format!(" AND coin_kind={kind}"),
        (HistoryTable::CoinTransfer, Some(0)) => " AND coin_kind BETWEEN 1 AND 3".to_owned(),
        _ => String::new(),
    };
    let coin_index = if matches!(coin_kind, Some(1..=4)) {
        " INDEXED BY history_coin_kind"
    } else {
        ""
    };
    let (query, address) = match filter {
        Filter::None => (format!("SELECT height,ordinal,payload FROM history_event{coin_index}
            WHERE table_id=?1 AND seq<=?2{restrict_coin} ORDER BY seq DESC LIMIT ?3 OFFSET ?4"), None),
        Filter::From(address) => (format!("SELECT height,ordinal,payload FROM history_event INDEXED BY history_transfer_sender
            WHERE table_id=?1 AND seq<=?2 AND sender=?5{restrict_coin} ORDER BY seq DESC LIMIT ?3 OFFSET ?4"), Some(address)),
        Filter::To(address) => (format!("SELECT height,ordinal,payload FROM history_event INDEXED BY history_transfer_receiver
            WHERE table_id=?1 AND seq<=?2 AND receiver=?5{restrict_coin} ORDER BY seq DESC LIMIT ?3 OFFSET ?4"), Some(address)),
        Filter::Both(address) => (format!("WITH sent AS (
            SELECT seq FROM history_event INDEXED BY history_transfer_sender WHERE table_id=?1 AND seq<=?2 AND sender=?5{restrict_coin} ORDER BY seq DESC LIMIT ?6
        ), received AS (
            SELECT seq FROM history_event INDEXED BY history_transfer_receiver WHERE table_id=?1 AND seq<=?2 AND receiver=?5{restrict_coin} ORDER BY seq DESC LIMIT ?6
        ), matches AS (
            SELECT seq FROM sent UNION SELECT seq FROM received ORDER BY seq DESC LIMIT ?3 OFFSET ?4
        ) SELECT event.height,event.ordinal,event.payload FROM matches JOIN history_event AS event
            ON event.table_id=?1 AND event.seq=matches.seq ORDER BY matches.seq DESC"), Some(address)),
    };
    let mut stmt = conn.prepare_cached(&query)?;
    let rows = match stmt.parameter_count() {
        4 => stmt.query(params![id, before, limit, page.offset])?,
        5 => stmt.query(params![id, before, limit, page.offset, address])?,
        _ => stmt.query(params![
            id,
            before,
            limit,
            page.offset,
            address,
            limit + page.offset
        ])?,
    };
    read_query_rows(rows)
}

fn directory_rows(
    conn: &Connection,
    table: HistoryTable,
    page: Page,
) -> Result<ReadRows, StorageError> {
    let cursor = page.before.unwrap_or(EventCursor {
        height: i64::MAX as u64,
        ordinal: i64::MAX as u64,
    });
    let mut stmt = conn.prepare_cached("SELECT height,ordinal,payload FROM query_directory
        WHERE table_id=?1 AND (height,ordinal)<(?2,?3) ORDER BY height DESC,ordinal DESC LIMIT ?4 OFFSET ?5")?;
    read_query_rows(stmt.query(params![
        schema::table_id(table),
        cursor.height,
        cursor.ordinal,
        page.limit + 1,
        page.offset
    ])?)
}

fn directory_detail(
    conn: &Connection,
    table: HistoryTable,
    key: &str,
) -> Result<Option<StoredEvent>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT height,ordinal,payload FROM query_directory WHERE table_id=?1 AND entity=?2",
    )?;
    Ok(
        read_query_rows(stmt.query(params![schema::table_id(table), key])?)?
            .0
            .pop(),
    )
}

fn hex_hash(hash: BlockHash) -> String {
    hash.into_iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Default)]
struct Addresses(BTreeMap<String, u64>);

impl Addresses {
    fn id(&mut self, raw: &Value) -> Value {
        let Some(address) = raw.as_str().filter(|address| !address.is_empty()) else {
            return json!(0);
        };
        let next = self.0.len() as u64 + 1;
        json!(*self.0.entry(address.to_owned()).or_insert(next))
    }

    fn wire(self) -> BTreeMap<u64, String> {
        self.0
            .into_iter()
            .map(|(address, id)| (id, address))
            .collect()
    }
}

fn address(raw: &str) -> QueryResult<&str> {
    let raw = raw.trim();
    if !(25..=50).contains(&raw.len())
        || !bs58::decode(raw)
            .with_check(None)
            .into_vec()
            .is_ok_and(|payload| payload.len() == 21 && matches!(payload[0], 0 | 1 | 5))
    {
        return Err(bad("address format invalid"));
    }
    Ok(raw)
}
