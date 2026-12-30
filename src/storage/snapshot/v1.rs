//! V1 stores each field once per table. SQL aliases and JSON keys use the
//! same names. Every column is required, including empty columns.
use super::{Checkpoint, HistoryTable, Manifest, Result, require, table_id};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

macro_rules! columns {
    ($name:ident { $key:ident: $key_ty:ty, $($field:ident: $ty:ty),+ $(,)? }) => {
        #[derive(Default, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct $name {
            $key: Vec<$key_ty>,
            $($field: Vec<$ty>,)+
        }

        impl $name {
            fn read(db: &Connection, budget: &mut usize, sql: &str) -> Result<Self> {
                let mut stmt = db.prepare(sql)?;
                let mut rows = stmt.query([])?;
                let mut columns = Self::default();
                while let Some(row) = rows.next()? {
                    // Charge column capacity growth and owned strings before
                    // allocating them. No history payloads are materialized.
                    let mut charge = 2 * (size_of::<$key_ty>() $(+ size_of::<$ty>())+);
                    for i in 0..row.as_ref().column_count() {
                        if let rusqlite::types::ValueRef::Text(s) = row.get_ref(i)? {
                            charge = charge.saturating_add(16 + s.len());
                        }
                    }
                    *budget = budget.checked_sub(charge).ok_or(super::StorageError::SnapshotBudget)?;
                    columns.$key.push(row.get(stringify!($key))?);
                    $(columns.$field.push(row.get(stringify!($field))?);)+
                }
                Ok(columns)
            }

            fn check_lengths(&self) -> Result<()> {
                let len = self.$key.len();
                $(require(self.$field.len() == len,
                    concat!(stringify!($name), ".", stringify!($field), " length mismatch"))?;)+
                Ok(())
            }
        }
    }
}

columns!(Accounts {
    id_delta: u64,
    timestamp: u64,
    minted_diamond: u64,
    block_reward: u64,
    used_fee: String,
});
columns!(Aggregates {
    scope: String,
    key: String,
    value: i64
});
columns!(Directory {
    table_id: i64,
    entity: String,
    height: u64,
    ordinal: u64,
    payload: String
});
columns!(Contracts {
    address: String,
    calls: u64,
    first_height: u64,
    last_height: u64
});
columns!(Recent {
    height: u64,
    calls: u64
});
columns!(Activity {
    section: u64,
    accounts: u64,
    transactions: u64,
    hac_count: u64,
    hac_volume: u64,
    sat_count: u64,
    sat_volume: u64,
    hacd_count: u64,
    hacd_volume: u64,
});
columns!(History {
    table_id: i64,
    last_seq: u64,
    total_bytes: u64
});

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DataV1 {
    accounts: Accounts,
    aggregates: Aggregates,
    directory: Directory,
    contracts: Contracts,
    recent: Recent,
    activity: Activity,
    history: History,
}

impl History {
    fn capture(db: &Connection, budget: &mut usize) -> Result<Self> {
        let saved = Self::read(
            db,
            budget,
            "SELECT table_id,last_seq,total_bytes FROM history_retention
             WHERE first_seq=1 AND prefix_bytes=0 AND incomplete_through_height IS NULL
             ORDER BY table_id",
        )?;
        require(
            saved.table_id.len() == HistoryTable::ALL.len(),
            "full unpruned history is required",
        )?;
        Ok(saved)
    }

    fn validate(&self, db: &Connection, height: u64) -> Result<()> {
        self.check_lengths()?;
        let mut budget = usize::MAX;
        let current = Self::capture(db, &mut budget)?;
        require(
            self.table_id == current.table_id,
            "incompatible history table list",
        )?;
        for (i, &id) in self.table_id.iter().enumerate() {
            let seq = self.last_seq[i];
            let bytes = self.total_bytes[i];
            let last = current.last_seq[i];
            require(seq <= last, "incompatible history cursor")?;
            if id == table_id(HistoryTable::Block) {
                require(seq == height, "block cursor differs from snapshot height")?;
            }
            if seq > 0 {
                let (end, size): (u64, u64) = db.query_row(
                    "SELECT height,end_byte FROM history_event WHERE table_id=?1 AND seq=?2",
                    params![id, seq],
                    |row| row.try_into(),
                )?;
                require(end <= height && size == bytes, "history boundary mismatch")?;
            } else {
                require(bytes == 0, "invalid empty history")?;
            }
            if seq < last {
                let next: u64 = db.query_row(
                    "SELECT height FROM history_event WHERE table_id=?1 AND seq=?2",
                    params![id, seq + 1],
                    |row| row.get(0),
                )?;
                require(next > height, "snapshot omits indexed events")?;
            }
        }
        Ok(())
    }

    fn truncate(&self, db: &Connection) -> Result<()> {
        for (i, &id) in self.table_id.iter().enumerate() {
            db.execute(
                "DELETE FROM history_event WHERE table_id=?1 AND seq>?2",
                params![id, self.last_seq[i]],
            )?;
            db.execute(
                "UPDATE history_retention SET last_seq=?2,total_bytes=?3 WHERE table_id=?1",
                params![id, self.last_seq[i], self.total_bytes[i]],
            )?;
        }
        Ok(())
    }
}

impl DataV1 {
    pub(super) fn capture(db: &Connection, mut budget: usize) -> Result<Self> {
        Ok(Self {
            accounts: Accounts::read(
                db,
                &mut budget,
                "SELECT id-lag(id,1,0) OVER (ORDER BY id) AS id_delta,
                 timestamp,minted_diamond,block_reward,used_fee
                 FROM query_account LEFT JOIN account_id USING(address) ORDER BY id",
            )?,
            aggregates: Aggregates::read(
                db,
                &mut budget,
                "SELECT scope,key,value FROM index_aggregate",
            )?,
            directory: Directory::read(
                db,
                &mut budget,
                "SELECT table_id,entity,height,ordinal,CAST(payload AS TEXT) AS payload FROM query_directory",
            )?,
            contracts: Contracts::read(
                db,
                &mut budget,
                "SELECT address,calls,first_height,last_height FROM query_contract_calls",
            )?,
            recent: Recent::read(
                db,
                &mut budget,
                "SELECT height,calls FROM query_recent_calls",
            )?,
            activity: Activity::read(
                db,
                &mut budget,
                "SELECT section,accounts,transactions,hac_count,hac_volume,sat_count,sat_volume,hacd_count,hacd_volume FROM query_activity",
            )?,
            history: History::capture(db, &mut budget)?,
        })
    }

    // All reads run under the same writer reservation as the subsequent restore.
    pub(super) fn validate(&self, db: &Connection, m: &Manifest) -> Result<()> {
        self.accounts.check_lengths()?;
        self.aggregates.check_lengths()?;
        self.directory.check_lengths()?;
        self.contracts.check_lengths()?;
        self.recent.check_lengths()?;
        self.activity.check_lengths()?;
        self.history.validate(db, m.height)?;

        let mut ids = db.prepare("SELECT id FROM account_id WHERE id<=?1 ORDER BY id")?;
        let mut rows = ids.query([m.account_max_id])?;
        let mut id = 0u64;
        for &delta in &self.accounts.id_delta {
            require(
                delta > 0 && delta <= m.account_max_id - id,
                "invalid account sequence",
            )?;
            id += delta;
            // Inactive accounts and permanent gaps need not appear in the snapshot.
            loop {
                let Some(row) = rows.next()? else {
                    return Err(super::StorageError::Snapshot("unknown account ID".into()));
                };
                let known: u64 = row.get(0)?;
                require(known <= id, "unknown account ID")?;
                if known == id {
                    break;
                }
            }
        }
        for (i, &first) in self.contracts.first_height.iter().enumerate() {
            let last = self.contracts.last_height[i];
            require(
                first <= last && last <= m.height,
                "invalid contract height range",
            )?;
        }
        require(
            self.directory
                .height
                .iter()
                .chain(&self.recent.height)
                .all(|&h| h <= m.height),
            "snapshot row exceeds checkpoint",
        )?;
        Ok(())
    }

    pub(super) fn write(self, db: &Connection, target: Checkpoint) -> Result<()> {
        self.history.truncate(db)?;
        db.execute_batch("DELETE FROM query_ranking; DELETE FROM query_ranking_head;
            DELETE FROM query_account; DELETE FROM index_aggregate; DELETE FROM query_directory;
            DELETE FROM query_contract_calls; DELETE FROM query_recent_calls; DELETE FROM query_activity;")?;

        let mut insert = db.prepare(
            "INSERT INTO query_account(address,timestamp,minted_diamond,block_reward,used_fee)
             SELECT address,?2,?3,?4,?5 FROM account_id WHERE id=?1",
        )?;
        let mut id = 0u64;
        let a = self.accounts;
        for (i, delta) in a.id_delta.iter().enumerate() {
            id += delta;
            insert.execute(params![
                id,
                a.timestamp[i],
                a.minted_diamond[i],
                a.block_reward[i],
                a.used_fee[i]
            ])?;
        }

        macro_rules! insert_rows {
            ($table:ident, $sql:literal, $first:ident $(,$field:ident)+) => {{
                let t = self.$table;
                let mut stmt = db.prepare($sql)?;
                for i in 0..t.$first.len() {
                    stmt.execute(params![t.$first[i], $(t.$field[i]),+])?;
                }
            }};
        }
        insert_rows!(
            aggregates,
            "INSERT INTO index_aggregate(scope,key,value) VALUES(?,?,?)",
            scope,
            key,
            value
        );
        insert_rows!(
            directory,
            "INSERT INTO query_directory(table_id,entity,height,ordinal,payload) VALUES(?,?,?,?,CAST(? AS BLOB))",
            table_id,
            entity,
            height,
            ordinal,
            payload
        );
        insert_rows!(
            contracts,
            "INSERT INTO query_contract_calls(address,calls,first_height,last_height) VALUES(?,?,?,?)",
            address,
            calls,
            first_height,
            last_height
        );
        insert_rows!(
            recent,
            "INSERT INTO query_recent_calls(height,calls) VALUES(?,?)",
            height,
            calls
        );
        insert_rows!(
            activity,
            "INSERT INTO query_activity(section,accounts,transactions,hac_count,hac_volume,sat_count,sat_volume,hacd_count,hacd_volume) VALUES(?,?,?,?,?,?,?,?,?)",
            section,
            accounts,
            transactions,
            hac_count,
            hac_volume,
            sat_count,
            sat_volume,
            hacd_count,
            hacd_volume
        );
        db.execute(
            "UPDATE index_checkpoint SET height=?1,hash=?2 WHERE id=1",
            params![target.height, target.hash],
        )?;
        db.execute(
            "UPDATE snapshot_state SET last_auto=?1,cleanup_above=?1 WHERE id=1",
            [target.height],
        )?;
        Ok(())
    }
}
