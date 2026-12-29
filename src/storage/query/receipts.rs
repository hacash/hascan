//! Live execution projection. No SQLite connection or declaration checkpoint
//! is required to answer a receipt request.
use super::*;
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptError {
    Disabled,
    NotStable(u64),
    Missing,
    Mismatch,
    Busy,
    Read,
}

pub trait ReceiptSource: Send + Sync {
    fn load(
        &self,
        height: u64,
        expected_hash: Option<&str>,
    ) -> Result<Arc<ReceiptBlock>, ReceiptError>;
}

// Keep compact, individually addressable records. A single transaction lookup
// never clones the other transactions or serializes the entire block.
pub struct ReceiptTransaction {
    pub id: Box<str>,
    pub summary: Box<[u8]>,
    pub execution: Box<[u8]>,
}

impl ReceiptTransaction {
    pub fn new(id: String, summary: &Value, execution: &Value) -> Self {
        Self {
            id: id.into_boxed_str(),
            summary: encoded(summary),
            execution: encoded(execution),
        }
    }
}

fn encoded(value: &Value) -> Box<[u8]> {
    serde_json::to_vec(value)
        .expect("serializable receipt JSON")
        .into_boxed_slice()
}

pub struct ReceiptBlock {
    pub at: Checkpoint,
    pub data: Box<[u8]>,
    pub transactions: Box<[ReceiptTransaction]>,
    revision: String,
}

impl ReceiptBlock {
    pub fn new(at: Checkpoint, data: &Value, transactions: Vec<ReceiptTransaction>) -> Self {
        let data = encoded(data);
        // Paging stays valid across cache eviction and restarts. Change the
        // cursor when the block or the collected events for that block change.
        let mut hash = Sha256::new();
        hash.update(at.hash);
        hash.update(&data);
        for tx in &transactions {
            hash.update(tx.id.as_bytes());
            hash.update(&tx.summary);
            hash.update(&tx.execution);
        }
        let revision = format!(
            "{:016X}",
            u64::from_be_bytes(hash.finalize()[..8].try_into().unwrap())
        );
        Self {
            at,
            data,
            transactions: transactions.into_boxed_slice(),
            revision,
        }
    }

    pub fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.revision.capacity()
            + self.data.len()
            + size_of_val(&*self.transactions)
            + self
                .transactions
                .iter()
                .map(|t| t.id.len() + t.summary.len() + t.execution.len())
                .sum::<usize>()
    }
}

pub fn is_route(route: &str) -> bool {
    matches!(route, "receipt/block" | "receipt/transaction")
}

pub fn reply(
    source: Option<&dyn ReceiptSource>,
    route: &str,
    params: &[(String, String)],
) -> Result<QueryReply, StorageError> {
    if !is_route(route) {
        return Ok(QueryReply::error(
            "not_found",
            "unknown receipt query",
            None,
        ));
    }
    finish(query(
        source,
        &Params(params),
        route == "receipt/transaction",
    ))
}

fn query(
    source: Option<&dyn ReceiptSource>,
    p: &Params<'_>,
    single: bool,
) -> QueryResult<QueryReply> {
    let height = p
        .number("height")?
        .filter(|h| (1..=i64::MAX as u64).contains(h))
        .ok_or_else(|| bad("expected a positive height"))?;
    let index = p.number("tx_index")?;
    if single != index.is_some() || index.is_some_and(|i| i > u32::MAX as u64) {
        return Err(bad("tx_index is required only for receipt/transaction"));
    }
    let event = p.get("event")?;
    if single && (event.is_some() || p.get("limit")?.is_some() || p.get("cursor")?.is_some()) {
        return Err(bad("event, limit and cursor require receipt/block"));
    }
    let required: &[&str] = match event {
        None => &[],
        Some("movements") => &["transfer", "tex"],
        Some("transfer") => &["transfer"],
        Some("tex_escrow" | "tex_directed" | "tex_delivery") => &["tex"],
        Some("channel_open" | "channel_close") => &["channel"],
        Some(
            "inscription_push" | "inscription_clean" | "inscription_move" | "inscription_edit"
            | "inscription_drop" | "pushed" | "removed",
        ) => &["inscription"],
        Some("contract_log") => &["contract_log"],
        Some("maincall_return") => &["maincall_return"],
        Some("ast_if" | "ast_select") => &["ast"],
        Some("burn") => &["burn"],
        Some("gas_fee") => &["gas_fee"],
        _ => return Err(bad("unsupported receipt event filter")),
    };
    let requested = p.get("block_hash")?;
    if requested.is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(bad("invalid block_hash"));
    }
    let limit = p.limit(50, 200)?;
    let cursor = p
        .get("cursor")?
        .map(|raw| {
            let (position, revision) = raw
                .rsplit_once(':')
                .ok_or_else(|| bad("invalid receipt cursor"))?;
            let c = parse_cursor(position)?;
            if c.height != height || c.ordinal == 0 {
                return Err(bad("cursor outside this block"));
            }
            Ok((c.ordinal, revision))
        })
        .transpose()?;
    let mut coverage = QueryCoverage {
        scope: Some("block_receipts"),
        state: CoverageState::Unavailable,
        first_indexed_height: None,
        indexed_through_height: None,
        complete_from_height: None,
        reason: None,
        oldest_retained_height: None,
        retained_rows: None,
    };
    let missing = |mut c: QueryCoverage, reason, message| {
        c.reason = Some(reason);
        c.state = CoverageState::Unavailable;
        Failure::Unavailable(
            Box::new(c),
            if reason == "not_projected" {
                "not_projected"
            } else {
                "height_unavailable"
            },
            message,
        )
    };
    let row = match source
        .ok_or(ReceiptError::Disabled)
        .and_then(|s| s.load(height, requested))
    {
        Ok(block) if block.at.height == height => block,
        Ok(_) | Err(ReceiptError::Read) => {
            return Ok(QueryReply::error(
                "storage_error",
                "receipt read failed",
                None,
            ));
        }
        Err(ReceiptError::Busy) => {
            return Ok(QueryReply::error("busy", "receipt readers are busy", None));
        }
        Err(ReceiptError::Disabled) => {
            return Err(missing(
                coverage,
                "not_projected",
                "receipt source unavailable",
            ));
        }
        Err(ReceiptError::NotStable(tip)) => {
            coverage.indexed_through_height = Some(tip);
            return Err(missing(
                coverage,
                "not_scanned",
                "receipt height is not stable",
            ));
        }
        Err(ReceiptError::Missing) => {
            return Err(missing(
                coverage,
                "receipt_unavailable",
                "no collected receipt for this block",
            ));
        }
        Err(ReceiptError::Mismatch) => {
            return Err(missing(
                coverage,
                "hash_mismatch",
                "receipt block hash mismatch",
            ));
        }
    };
    let hash = hex_hash(row.at.hash);
    if requested.is_some_and(|s| !s.eq_ignore_ascii_case(&hash)) {
        return Err(missing(
            coverage,
            "hash_mismatch",
            "receipt block hash mismatch",
        ));
    }
    if cursor.is_some_and(|(_, version)| version != row.revision) {
        return Err(bad("expired receipt cursor"));
    }
    let mut block: Value = serde_json::from_slice(&row.data)?;
    if required.iter().any(|key| {
        !block["features"]
            .as_array()
            .is_some_and(|features| features.iter().any(|v| v == key))
    }) {
        return Err(missing(
            coverage,
            "feature_unavailable",
            "requested event was not collected",
        ));
    }
    let mut next = None;
    coverage.first_indexed_height = Some(height);
    coverage.indexed_through_height = Some(height);
    coverage.complete_from_height = Some(height);
    coverage.state = CoverageState::Complete;
    let mut data = if let Some(i) = index {
        let tx = row
            .transactions
            .get(i as usize)
            .ok_or_else(|| bad("tx_index outside this block"))?;
        if tx.execution.len() > ROW_BYTES_LIMIT {
            return Err(StorageError::QueryRowTooLarge.into());
        }
        let positions: Vec<_> = row
            .transactions
            .iter()
            .enumerate()
            .filter_map(|(i, other)| (other.id == tx.id).then_some(i))
            .collect();
        let mut value: Value = serde_json::from_slice(&tx.execution)?;
        value["tx_index"] = json!(i);
        value["tx_id"] = json!(tx.id);
        value["positions"] = json!(positions);
        value["features"] = block["features"].take();
        value
    } else {
        let start = cursor.map_or(1, |(i, _)| usize::try_from(i).unwrap_or(usize::MAX));
        let mut list = vec![];
        for (i, tx) in row.transactions.iter().enumerate().skip(start) {
            let mut item: Value = serde_json::from_slice(&tx.summary)?;
            if event.is_some_and(|e| item["counts"][e].as_u64().unwrap_or(0) == 0) {
                continue;
            }
            if list.len() == limit as usize {
                next = Some(format!("{height}:{i}:{}", row.revision));
                break;
            }
            item["tx_index"] = json!(i);
            item["tx_id"] = json!(tx.id);
            list.push(item);
        }
        block["list"] = Value::Array(list);
        if let Some(name) = event {
            block["filter"] = json!(name);
        }
        block
    };
    data["height"] = json!(height);
    data["block_hash"] = json!(hash);
    data["available"] = json!(true);
    Ok(QueryReply::success(data, coverage, next))
}
