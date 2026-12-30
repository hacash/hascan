use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{BlockBatch, StorageError, schema::table_id};
use crate::HistoryTable;

pub(crate) const COUNTERS: &str = "__hascan_query";
pub(crate) const SECTION_BLOCKS: u64 = 2_000;
const SECTIONS: u64 = 25;
const RECENT_CALL_BLOCKS: u64 = 200;

#[derive(Default)]
struct Activity {
    accounts: u64,
    transactions: u64,
    hac_count: u64,
    hac_volume: u64,
    sat_count: u64,
    sat_volume: u64,
    hacd_count: u64,
    hacd_volume: u64,
}

impl Activity {
    fn transfer(&mut self, kind: u64, amount: u64) {
        let (count, volume) = match kind {
            1 => (&mut self.hac_count, &mut self.hac_volume),
            2 => (&mut self.sat_count, &mut self.sat_volume),
            3 => (&mut self.hacd_count, &mut self.hacd_volume),
            _ => return,
        };
        *count += 1;
        *volume += amount;
    }
}

struct AccountChange {
    diamonds: u64,
    reward: u64,
    fee: String,
}

impl AccountChange {
    fn read(data: &Value) -> Option<Self> {
        Some(Self {
            diamonds: uint(&data["minted_diamond"]).unwrap_or_default(),
            reward: uint(&data["block_reward"]).unwrap_or_default(),
            fee: fee_decimal(&data["used_fee"])?,
        })
    }
}

// Fold the first 128 distinct addresses only. Consume at first occurrence
// (never in map order) to preserve account IDs, timestamps and activity sections.
// Use the sequential path for malformed inputs or overflowing counters.
fn grouped_accounts(batches: &[BlockBatch]) -> Option<BTreeMap<&str, Option<AccountChange>>> {
    let mut grouped = BTreeMap::<&str, Option<AccountChange>>::new();
    for event in batches
        .iter()
        .flat_map(|b| &b.events)
        .filter(|e| e.table == HistoryTable::Account)
    {
        let addr = event.payload["address"].as_str()?;
        if let Some(Some(total)) = grouped.get_mut(addr) {
            let change = AccountChange::read(&event.payload)?;
            total.diamonds = total.diamonds.checked_add(change.diamonds)?;
            total.reward = total.reward.checked_add(change.reward)?;
            if change.fee != "0" {
                total.fee = add_fee(&total.fee, &change.fee);
            }
        } else if grouped.len() < 128 {
            grouped.insert(addr, Some(AccountChange::read(&event.payload)?));
        }
    }
    Some(grouped)
}

pub(super) fn write(conn: &Connection, batches: &[BlockBatch]) -> Result<(), StorageError> {
    let Some(last) = batches.last() else {
        return Ok(());
    };
    let mut stats = BTreeMap::<&str, u64>::new();
    let mut sections = BTreeMap::<u64, Activity>::new();
    let mut query = Statements::new(conn)?;
    let mut accounts = if batches.len() > 1 {
        grouped_accounts(batches).unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    for batch in batches {
        let mut calls = 0;
        let mut summary_txs = None;
        let mut tx_events = 0;
        let section = batch.height.saturating_sub(1) / SECTION_BLOCKS + 1;
        let activity = sections.entry(section).or_default();
        for (ordinal, event) in batch.events.iter().enumerate() {
            let data = &event.payload;
            match event.table {
                HistoryTable::Account => {
                    let address = required(data, "address", event.table)?;
                    let timestamp = uint(&data["timestamp"]).unwrap_or_default();
                    let change = match accounts.get_mut(address) {
                        Some(slot) => slot.take(),
                        None => Some(AccountChange::read(data).ok_or(
                            StorageError::MalformedFact {
                                dataset: HistoryTable::Account,
                                key: "used_fee",
                            },
                        )?),
                    };
                    if let Some(change) = change
                        && query.new_account(address, timestamp, change)?
                    {
                        activity.accounts += 1;
                    }
                    if data["script"].as_bool() == Some(true) && query.insert_directory(
                        HistoryTable::P2shProof, address, batch.height, ordinal,
                        &json!({"address": address, "first_ts": timestamp, "first_height": null, "first_tx_id": null}),
                    )? {
                        *stats.entry("p2sh").or_default() += 1;
                    }
                }
                HistoryTable::ContractCall => {
                    let address = required(data, "address", event.table)?;
                    query.call.execute(params![address, batch.height])?;
                    calls += 1;
                }
                HistoryTable::CoinTransfer => {
                    if let Some((kind, amount)) = coin_transfer(data) {
                        activity.transfer(kind, amount);
                        if kind == 4 {
                            *stats.entry("asset_transfer").or_default() += 1;
                        }
                    }
                }
                HistoryTable::AssetCreate => {
                    if let Some(serial) = uint(&data["serial"])
                        && query.insert_directory(
                            event.table,
                            &serial.to_string(),
                            batch.height,
                            ordinal,
                            data,
                        )?
                    {
                        *stats.entry("asset_create").or_default() += 1;
                    }
                }
                HistoryTable::ContractDeploy => {
                    if let Some(address) = data["address"].as_str()
                        && query.insert_directory(
                            event.table,
                            address,
                            batch.height,
                            ordinal,
                            data,
                        )?
                    {
                        *stats.entry("contract_deploy").or_default() += 1;
                    }
                }
                HistoryTable::ContractUpdate => *stats.entry("contract_update").or_default() += 1,
                HistoryTable::P2shProof => {
                    if let Some(address) = data["address"].as_str()
                        && query.proof(address, batch.height, ordinal, data)?
                    {
                        *stats.entry("p2sh").or_default() += 1;
                    }
                }
                HistoryTable::Block => {
                    let summary = &data["summary"];
                    summary_txs = uint(&summary["txs"]);
                    for (key, value) in [
                        ("channel_open", &summary["channel"]["open"]),
                        ("channel_close", &summary["channel"]["close"]),
                        ("insc_push", &summary["insc"]["push"]),
                        ("insc_clean", &summary["insc"]["clean"]),
                        ("insc_edit", &summary["insc"]["edit"]),
                        ("insc_move", &summary["insc"]["move"]),
                        ("insc_drop", &summary["insc"]["drop"]),
                        ("message", summary.get("message").unwrap_or(&summary["msg"])),
                        ("blob", &summary["blob"]),
                    ] {
                        if let Some(count) = uint(value).filter(|count| *count > 0) {
                            *stats.entry(key).or_default() += count;
                        }
                    }
                }
                HistoryTable::Transaction
                    if data["coinbase"].as_bool() != Some(true)
                        && uint(&data["type"]) != Some(0) =>
                {
                    tx_events += 1
                }
                _ => {}
            }
        }
        if let Some(count) = summary_txs.or_else(|| (tx_events > 0).then_some(tx_events)) {
            activity.transactions += count;
        }
        if calls > 0 {
            query.recent_calls.execute(params![batch.height, calls])?;
            *stats.entry("maincall").or_default() += calls;
            query
                .max_total
                .execute(params![COUNTERS, "last_maincall", batch.height])?;
        }
    }
    for (name, value) in stats {
        query.add_total.execute(params![COUNTERS, name, value])?;
    }
    for (section, row) in sections {
        if row.accounts + row.transactions + row.hac_count + row.sat_count + row.hacd_count == 0 {
            continue;
        }
        query.activity.execute(params![
            section,
            row.accounts,
            row.transactions,
            row.hac_count,
            row.hac_volume,
            row.sat_count,
            row.sat_volume,
            row.hacd_count,
            row.hacd_volume
        ])?;
    }
    if let Some(old_height) = last.height.checked_sub(RECENT_CALL_BLOCKS) {
        conn.prepare_cached("DELETE FROM query_recent_calls WHERE height <= ?1")?
            .execute([old_height])?;
    }
    if let Some(old_section) =
        (last.height.saturating_sub(1) / SECTION_BLOCKS + 1).checked_sub(SECTIONS)
    {
        conn.prepare_cached("DELETE FROM query_activity WHERE section <= ?1")?
            .execute([old_section])?;
    }
    Ok(())
}

struct Statements<'a> {
    insert_entity: rusqlite::CachedStatement<'a>,
    get_entity: rusqlite::CachedStatement<'a>,
    update_entity: rusqlite::CachedStatement<'a>,
    insert_account: rusqlite::CachedStatement<'a>,
    add_account: rusqlite::CachedStatement<'a>,
    account_fee: rusqlite::CachedStatement<'a>,
    call: rusqlite::CachedStatement<'a>,
    recent_calls: rusqlite::CachedStatement<'a>,
    add_total: rusqlite::CachedStatement<'a>,
    max_total: rusqlite::CachedStatement<'a>,
    activity: rusqlite::CachedStatement<'a>,
}

impl<'a> Statements<'a> {
    fn new(conn: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            insert_entity: conn.prepare_cached("INSERT INTO query_directory VALUES (?1,?2,?3,?4,?5) ON CONFLICT(table_id,entity) DO NOTHING")?,
            get_entity: conn.prepare_cached("SELECT payload FROM query_directory WHERE table_id=?1 AND entity=?2")?,
            update_entity: conn.prepare_cached("UPDATE query_directory SET payload=?3 WHERE table_id=?1 AND entity=?2")?,
            insert_account: conn.prepare_cached("INSERT INTO query_account VALUES (?1,?2,?3,?4,?5) ON CONFLICT(address) DO NOTHING")?,
            add_account: conn.prepare_cached("UPDATE query_account SET minted_diamond=minted_diamond+?2,block_reward=block_reward+?3,used_fee=COALESCE(?4,used_fee) WHERE address=?1")?,
            account_fee: conn.prepare_cached("SELECT used_fee FROM query_account WHERE address=?1")?,
            call: conn.prepare_cached("INSERT INTO query_contract_calls VALUES (?1,1,?2,?2) ON CONFLICT(address) DO UPDATE SET calls=calls+1,last_height=excluded.last_height")?,
            recent_calls: conn.prepare_cached("INSERT INTO query_recent_calls VALUES (?1,?2)")?,
            add_total: conn.prepare_cached("INSERT INTO index_aggregate VALUES (?1,?2,?3) ON CONFLICT(scope,key) DO UPDATE SET value=value+excluded.value")?,
            max_total: conn.prepare_cached("INSERT INTO index_aggregate VALUES (?1,?2,?3) ON CONFLICT(scope,key) DO UPDATE SET value=MAX(value,excluded.value)")?,
            activity: conn.prepare_cached("INSERT INTO query_activity VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                ON CONFLICT(section) DO UPDATE SET accounts=accounts+excluded.accounts,transactions=transactions+excluded.transactions,
                hac_count=hac_count+excluded.hac_count,hac_volume=hac_volume+excluded.hac_volume,sat_count=sat_count+excluded.sat_count,
                sat_volume=sat_volume+excluded.sat_volume,hacd_count=hacd_count+excluded.hacd_count,hacd_volume=hacd_volume+excluded.hacd_volume")?,
        })
    }

    fn new_account(
        &mut self,
        addr: &str,
        timestamp: u64,
        change: AccountChange,
    ) -> Result<bool, StorageError> {
        let AccountChange {
            diamonds,
            reward,
            fee,
        } = change;
        let inserted = self
            .insert_account
            .execute(params![addr, timestamp, diamonds, reward, fee])?
            > 0;
        if !inserted && (diamonds > 0 || reward > 0 || fee != "0") {
            let total = if fee != "0" {
                let stored = self
                    .account_fee
                    .query_row([addr], |row| row.get::<_, String>(0))?;
                Some(add_fee(&stored, &fee))
            } else {
                None
            };
            self.add_account
                .execute(params![addr, diamonds, reward, total])?;
        }
        Ok(inserted)
    }

    fn insert_directory(
        &mut self,
        table: HistoryTable,
        key: &str,
        height: u64,
        ordinal: usize,
        value: &Value,
    ) -> Result<bool, StorageError> {
        let encoded = serde_json::to_vec(value)?;
        Ok(self
            .insert_entity
            .execute(params![table_id(table), key, height, ordinal, encoded])?
            > 0)
    }

    fn proof(
        &mut self,
        address: &str,
        height: u64,
        ordinal: usize,
        event: &Value,
    ) -> Result<bool, StorageError> {
        let table = HistoryTable::P2shProof;
        let tx_id = transaction_id(&event["tx_id"]);
        let timestamp = uint(&event["first_ts"])
            .or_else(|| uint(&event["timestamp"]))
            .unwrap_or_default();
        let proof = json!({"address": address, "first_ts": timestamp, "first_height": height, "first_tx_id": tx_id});
        let inserted = self.insert_directory(table, address, height, ordinal, &proof)?;
        if !inserted && let Some(tx_id) = tx_id {
            let encoded = self
                .get_entity
                .query_row(params![table_id(table), address], |row| {
                    row.get::<_, Vec<u8>>(0)
                })
                .optional()?;
            if let Some(encoded) = encoded {
                let mut saved: Value = serde_json::from_slice(&encoded)?;
                if saved["first_tx_id"].is_null() {
                    saved["first_tx_id"] = json!(tx_id);
                    saved["first_height"] = json!(height);
                    self.update_entity.execute(params![
                        table_id(table),
                        address,
                        serde_json::to_vec(&saved)?
                    ])?;
                }
            }
        }
        Ok(inserted)
    }
}

fn required<'a>(
    data: &'a Value,
    key: &'static str,
    dataset: HistoryTable,
) -> Result<&'a str, StorageError> {
    data[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or(StorageError::MalformedFact { dataset, key })
}

pub(crate) fn uint(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

pub(crate) fn transaction_id(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    let value = value.strip_prefix("0x").unwrap_or(value);
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("0x{}", value.to_ascii_lowercase()))
}

pub(crate) fn coin_transfer(payload: &Value) -> Option<(u64, u64)> {
    let kind = coin_kind(payload)?;
    let amount = uint(&payload["coin_amt"]).or_else(|| {
        if kind == 1 {
            hac_atomic(payload["amount"].as_str()?)
        } else {
            uint(&payload["amount"])
        }
    })?;
    Some((kind, amount))
}

pub(super) fn coin_kind(payload: &Value) -> Option<u64> {
    uint(&payload["coin_type"])
        .or_else(|| match payload["asset"].as_str()? {
            "HAC" => Some(1),
            "SAT" | "BTC" => Some(2),
            "HACD" => Some(3),
            _ => None,
        })
        .filter(|kind| (1..=4).contains(kind))
}

fn fee_decimal(value: &Value) -> Option<String> {
    let raw = match value {
        Value::Null => return Some("0".into()),
        Value::String(raw) => std::borrow::Cow::Borrowed(raw.trim()),
        Value::Number(raw) => std::borrow::Cow::Owned(raw.to_string()),
        _ => return None,
    };
    if raw.len() > 512 {
        return None;
    }
    let raw = raw.strip_prefix('ㄜ').unwrap_or(&raw);
    let (digits, scale) = if let Some((mantissa, unit)) = raw.split_once(':') {
        (
            mantissa.to_owned(),
            248_i32.checked_sub(unit.parse::<i32>().ok()?)?,
        )
    } else {
        let (decimal, exp) = raw
            .split_once(['e', 'E'])
            .map_or(Some((raw, 0)), |(decimal, exp)| {
                Some((decimal, exp.parse::<i32>().ok()?))
            })?;
        let (integer, decimals) = decimal.split_once('.').unwrap_or((decimal, ""));
        if integer.is_empty() {
            return None;
        }
        (
            format!("{integer}{decimals}"),
            (decimals.len() as i32).checked_sub(exp)?,
        )
    };
    if digits.is_empty()
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || scale.unsigned_abs() > 512
    {
        return None;
    }
    Some(if scale < 0 {
        normalized_fee(
            &format!("{digits}{}", "0".repeat(scale.unsigned_abs() as usize)),
            0,
        )
    } else {
        normalized_fee(&digits, scale as usize)
    })
}

fn normalized_fee(digits: &str, scale: usize) -> String {
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return "0".into();
    }
    if scale == 0 {
        return digits.to_owned();
    }
    let decimal = if scale >= digits.len() {
        format!("0.{}{digits}", "0".repeat(scale - digits.len()))
    } else {
        let (integer, fractional) = digits.split_at(digits.len() - scale);
        format!("{integer}.{fractional}")
    };
    decimal
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn add_fee(left: &str, right: &str) -> String {
    let (left, left_frac) = left.split_once('.').unwrap_or((left, ""));
    let (right, right_frac) = right.split_once('.').unwrap_or((right, ""));
    let scale = left_frac.len().max(right_frac.len());
    let width = left.len().max(right.len()) + scale;
    let digits = |integer: &str, fraction: &str| {
        format!("{integer}{fraction}{}", "0".repeat(scale - fraction.len()))
    };
    let left = digits(left, left_frac);
    let right = digits(right, right_frac);
    let aligned = |digits: &str| format!("{digits:0>width$}");
    let mut carry = 0;
    let mut result: Vec<_> = aligned(&left)
        .bytes()
        .rev()
        .zip(aligned(&right).bytes().rev())
        .map(|(a, b)| {
            let value = (a - b'0') + (b - b'0') + carry;
            carry = value / 10;
            b'0' + value % 10
        })
        .collect();
    if carry != 0 {
        result.push(b'0' + carry);
    }
    result.reverse();
    normalized_fee(
        std::str::from_utf8(&result).expect("sum consists of ASCII digits"),
        scale,
    )
}

fn hac_atomic(value: &str) -> Option<u64> {
    let value = value.strip_prefix('ㄜ').unwrap_or(value);
    let (mantissa, unit) = value.split_once(':')?;
    let amount = mantissa.parse::<u128>().ok()?;
    let exp = unit.parse::<i32>().ok()?.checked_sub(240)?;
    let factor = 10_u128.checked_pow(exp.unsigned_abs())?;
    let atomic = if exp < 0 {
        amount / factor
    } else {
        amount.checked_mul(factor)?
    };
    u64::try_from(atomic).ok()
}
