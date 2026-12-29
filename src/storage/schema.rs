use rusqlite::{Connection, TransactionBehavior};

use super::StorageError;
use crate::policy::HistoryTable;

const APPLICATION_ID: i64 = 0x4853434e;
const SCHEMA_VERSION: i64 = 2;

// Keep these identifiers stable within SCHEMA_VERSION.
pub(super) const fn table_id(table: HistoryTable) -> i64 {
    match table {
        HistoryTable::CoinTransfer => 1,
        HistoryTable::DefiOperate => 2,
        HistoryTable::AssetCreate => 3,
        HistoryTable::ContractDeploy => 4,
        HistoryTable::ContractUpdate => 5,
        HistoryTable::Transaction => 6,
        HistoryTable::VmLog => 7,
        HistoryTable::Block => 8,
        HistoryTable::P2shProof => 9,
        HistoryTable::Account => 10,
        HistoryTable::ContractCall => 11,
    }
}

pub(super) fn initialize(conn: &mut Connection) -> Result<(), StorageError> {
    // SQLite only installs the pointer map before the first schema write.
    // Leave preexisting databases untouched, even when they use auto-vacuum.
    let page_count = conn.pragma_query_value(None, "page_count", |row| row.get::<_, u64>(0))?;
    if page_count == 0 {
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (application_id, version) = version(&tx)?;
    if application_id == APPLICATION_ID && version == SCHEMA_VERSION {
        tx.commit()?;
        return Ok(());
    }
    let has_schema: bool =
        tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", (), |row| {
            row.get(0)
        })?;
    if application_id != 0 || version != 0 || has_schema {
        return Err(StorageError::UnsupportedSchema {
            application_id,
            version,
        });
    }
    tx.execute_batch(
        "CREATE TABLE index_checkpoint (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            first_height INTEGER NOT NULL CHECK (first_height >= 0),
            height INTEGER NOT NULL CHECK (height >= first_height),
            hash BLOB NOT NULL CHECK (length(hash) = 32)
        ) STRICT;
        CREATE TABLE index_projection (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            name TEXT NOT NULL,
            table_names TEXT NOT NULL
        ) STRICT;
        CREATE TABLE index_aggregate (
            scope TEXT NOT NULL,
            key TEXT NOT NULL,
            value INTEGER NOT NULL,
            PRIMARY KEY (scope, key)
        ) STRICT, WITHOUT ROWID;
        CREATE TABLE history_retention (
            table_id INTEGER PRIMARY KEY,
            incomplete_through_height INTEGER,
            first_seq INTEGER NOT NULL DEFAULT 1 CHECK (first_seq >= 1),
            last_seq INTEGER NOT NULL DEFAULT 0 CHECK (last_seq >= first_seq - 1),
            prefix_bytes INTEGER NOT NULL DEFAULT 0 CHECK (prefix_bytes >= 0),
            total_bytes INTEGER NOT NULL DEFAULT 0 CHECK (total_bytes >= prefix_bytes)
        ) STRICT;
        CREATE TABLE history_event (
            table_id INTEGER NOT NULL,
            seq INTEGER NOT NULL CHECK (seq >= 1),
            height INTEGER NOT NULL CHECK (height >= 0),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            end_byte INTEGER NOT NULL CHECK (end_byte > 0),
            payload BLOB NOT NULL,
            sender TEXT,
            receiver TEXT,
            coin_kind INTEGER,
            PRIMARY KEY (table_id, seq)
        ) STRICT, WITHOUT ROWID;
        CREATE INDEX history_transfer_sender
            ON history_event (table_id, sender, seq) WHERE sender IS NOT NULL;
        CREATE INDEX history_transfer_receiver
            ON history_event (table_id, receiver, seq) WHERE receiver IS NOT NULL;
        CREATE INDEX history_coin_kind ON history_event (coin_kind, seq) WHERE coin_kind IS NOT NULL;
        CREATE TABLE query_directory (
            table_id INTEGER NOT NULL,
            entity TEXT NOT NULL,
            height INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            payload BLOB NOT NULL,
            PRIMARY KEY (table_id, entity)
        ) STRICT, WITHOUT ROWID;
        CREATE UNIQUE INDEX query_directory_height ON query_directory (table_id, height, ordinal);
        CREATE TABLE query_account (
            address TEXT PRIMARY KEY,
            timestamp INTEGER NOT NULL,
            minted_diamond INTEGER NOT NULL,
            block_reward INTEGER NOT NULL,
            used_fee TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
        CREATE TABLE query_contract_calls (
            address TEXT PRIMARY KEY,
            calls INTEGER NOT NULL,
            first_height INTEGER NOT NULL,
            last_height INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
        CREATE INDEX query_contract_calls_rank ON query_contract_calls (calls DESC, last_height DESC, address);
        CREATE TABLE query_recent_calls (
            height INTEGER PRIMARY KEY,
            calls INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE query_activity (
            section INTEGER PRIMARY KEY,
            accounts INTEGER NOT NULL,
            transactions INTEGER NOT NULL,
            hac_count INTEGER NOT NULL,
            hac_volume INTEGER NOT NULL,
            sat_count INTEGER NOT NULL,
            sat_volume INTEGER NOT NULL,
            hacd_count INTEGER NOT NULL,
            hacd_volume INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE query_ranking_head (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            height INTEGER NOT NULL,
            hash BLOB NOT NULL CHECK (length(hash) = 32),
            anchor_height INTEGER NOT NULL,
            anchor_hash BLOB NOT NULL CHECK (length(anchor_hash) = 32)
        ) STRICT;
        CREATE TABLE query_ranking (
            coin INTEGER NOT NULL,
            address TEXT NOT NULL,
            amount INTEGER NOT NULL CHECK (amount >= 0),
            PRIMARY KEY (coin, address)
        ) STRICT, WITHOUT ROWID;
        CREATE INDEX query_ranking_value ON query_ranking (coin, amount DESC, address);
        -- Address bindings survive rewinds. Only active addresses have query_account rows.
        CREATE TABLE account_id (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            address TEXT NOT NULL UNIQUE
        ) STRICT;
        CREATE TRIGGER remember_address AFTER INSERT ON query_account
        WHEN NOT EXISTS(SELECT 1 FROM account_id WHERE address=NEW.address)
        BEGIN
            INSERT INTO account_id(address) VALUES(NEW.address);
        END;
        CREATE TABLE snapshot_state (
            id INTEGER PRIMARY KEY CHECK(id=1),
            database_id BLOB NOT NULL CHECK(length(database_id)=16),
            last_auto INTEGER,
            cleanup_above INTEGER
        ) STRICT;
        INSERT INTO snapshot_state(id,database_id) VALUES(1,randomblob(16));",
    )?;
    {
        let mut insert = tx.prepare("INSERT INTO history_retention (table_id) VALUES (?1)")?;
        for table in HistoryTable::ALL {
            insert.execute([table_id(table)])?;
        }
    }
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn version(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    Ok((
        conn.pragma_query_value(None, "application_id", |row| row.get(0))?,
        conn.pragma_query_value(None, "user_version", |row| row.get(0))?,
    ))
}

pub(super) fn validate_reader(conn: &Connection) -> Result<(), StorageError> {
    let (application_id, version) = version(conn)?;
    if application_id != APPLICATION_ID || version != SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchema {
            application_id,
            version,
        });
    }
    Ok(())
}
