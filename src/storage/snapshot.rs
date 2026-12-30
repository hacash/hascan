//! Logical snapshots of the full-history index. Event payloads and permanent
//! address bindings stay in SQLite. All other projections can be replaced.
use super::{
    BlockHash, Checkpoint, HistoryTable, StorageError, Store, read_checkpoint, schema::table_id,
};
use rusqlite::{Connection, TransactionBehavior, params};

mod v1;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};
use v1::DataV1;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

type Result<T> = std::result::Result<T, StorageError>;
fn require(ok: bool, reason: &str) -> Result<()> {
    if !ok {
        return Err(StorageError::Snapshot(reason.into()));
    }
    Ok(())
}

const VERSION: u32 = 1;
#[derive(Serialize, Deserialize)]
struct Manifest {
    #[serde(default)]
    managed: bool,
    snapshot_version: u32,
    database_id: [u8; 16],
    genesis_hash: BlockHash,
    projection: ProjectionId,
    height: u64,
    block_hash: BlockHash,
    account_max_id: u64,
    dictionary_sha256: [u8; 32],
    data_sha256: [u8; 32],
}

#[derive(Serialize, Deserialize, PartialEq)]
struct ProjectionId {
    name: String,
    table_names: String,
}

fn identity(db: &Connection) -> Result<([u8; 16], ProjectionId)> {
    Ok(db.query_row(
        "SELECT database_id,name,table_names FROM snapshot_state CROSS JOIN index_projection",
        [],
        |r| {
            Ok((
                r.get(0)?,
                ProjectionId {
                    name: r.get(1)?,
                    table_names: r.get(2)?,
                },
            ))
        },
    )?)
}

fn dictionary(db: &Connection, max: u64) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut q = db.prepare("SELECT id,address FROM account_id WHERE id<=?1 ORDER BY id")?;
    let mut rows = q.query([max])?;
    while let Some(r) = rows.next()? {
        let id: u64 = r.get(0)?;
        let address: String = r.get(1)?;
        hash.update(id.to_be_bytes());
        hash.update((address.len() as u64).to_be_bytes());
        hash.update(address.as_bytes());
    }
    Ok(hash.finalize().into())
}

fn checkpoint(db: &Connection) -> Result<Checkpoint> {
    match read_checkpoint(db)? {
        Some((1, cp)) => Ok(cp),
        _ => Err(StorageError::Snapshot(
            "no complete scan from height 1".into(),
        )),
    }
}

fn check_block(db: &Connection, cp: Checkpoint) -> Result<()> {
    // The mainnet projection emits exactly one block summary per height.
    let payload: Vec<u8> = db.query_row(
        "SELECT payload FROM history_event WHERE table_id=?1 AND seq=?2 AND height=?2",
        params![table_id(HistoryTable::Block), cp.height],
        |r| r.get(0),
    )?;
    let block: serde_json::Value = serde_json::from_slice(&payload)?;
    let hex: String = cp.hash.iter().map(|b| format!("{b:02x}")).collect();
    require(
        block["hash"].as_str() == Some(hex.as_str()),
        "block history differs from snapshot",
    )
}

fn write_zip(dir: &Path, manifest: &Manifest, data: &[u8]) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    let mut zip = ZipWriter::new(temp.as_file_mut());
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file("manifest.json", opts)?;
    serde_json::to_writer(&mut zip, manifest)?;
    zip.start_file("data.json", opts)?;
    zip.write_all(data)?;
    zip.finish()?.sync_all()?;
    temp.persist(dir.join(format!("{}.zip", manifest.height)))
        .map_err(|e| e.error)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

// New managed archives only. Legacy and manual files are never candidates.
// The SQLite writer reservation serializes rotation with manual snapshots.
fn rotate(dir: &Path, id: [u8; 16], tip: u64) -> Result<()> {
    let mut newest = std::collections::BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(h) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".zip"))
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        if h > tip || name.to_str() != Some(&format!("{h}.zip")) || !entry.file_type()?.is_file() {
            continue;
        }
        let Some(m) = ZipArchive::new(File::open(entry.path())?)
            .ok()
            .and_then(|mut zip| {
                let f = zip.by_name("manifest.json").ok()?;
                serde_json::from_reader::<_, Manifest>(f.take(4096)).ok()
            })
        else {
            continue;
        };
        if m.managed && m.snapshot_version == VERSION && m.database_id == id && m.height == h {
            newest.insert(h);
            if newest.len() > 3 {
                let old = newest.pop_first().unwrap();
                fs::remove_file(dir.join(format!("{old}.zip")))?;
            }
        }
    }
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn read_zip(dir: &Path, height: u64) -> Result<(Manifest, DataV1)> {
    let mut zip = ZipArchive::new(File::open(dir.join(format!("{height}.zip")))?)?;
    let manifest: Manifest = serde_json::from_reader(zip.by_name("manifest.json")?)?;
    require(
        manifest.snapshot_version == VERSION,
        "unsupported snapshot version",
    )?;
    let mut bytes = Vec::new();
    zip.by_name("data.json")?.read_to_end(&mut bytes)?;
    require(
        <[u8; 32]>::from(Sha256::digest(&bytes)) == manifest.data_sha256,
        "snapshot checksum mismatch",
    )?;
    Ok((manifest, serde_json::from_slice(&bytes)?))
}

impl Store {
    pub fn last_auto_snapshot(&self) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row("SELECT last_auto FROM snapshot_state WHERE id=1", [], |r| {
                r.get(0)
            })?)
    }

    /// A single writer reservation binds the archive to one committed prefix,
    /// including when the HTTP endpoint runs beside the scanning thread.
    pub fn save_snapshot(
        &mut self,
        dir: &Path,
        genesis: BlockHash,
        expected: Checkpoint,
        automatic: bool,
    ) -> Result<()> {
        self.save_archive(dir, genesis, expected, automatic, false)
    }

    /// Space-limited automatic backups. Manual snapshots remain user-owned.
    pub fn save_managed_snapshot(
        &mut self,
        dir: &Path,
        genesis: BlockHash,
        expected: Checkpoint,
    ) -> Result<()> {
        self.save_archive(dir, genesis, expected, true, true)
    }

    fn save_archive(
        &mut self,
        dir: &Path,
        genesis: BlockHash,
        expected: Checkpoint,
        automatic: bool,
        managed: bool,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cp = checkpoint(&tx)?;
        if cp != expected {
            return Err(StorageError::CheckpointChanged);
        }
        check_block(&tx, cp)?;
        let (database_id, projection) = identity(&tx)?;
        let account_max_id =
            tx.query_row("SELECT coalesce(max(id),0) FROM account_id", [], |r| {
                r.get(0)
            })?;
        let budget = if managed { 32 << 20 } else { usize::MAX };
        let data = DataV1::capture(&tx, budget)?;
        let mut bytes = Vec::new();
        let mut writer = super::history::LimitedPayload::new(&mut bytes, budget);
        let encoded = serde_json::to_writer(&mut writer, &data);
        if writer.exceeded() {
            return Err(StorageError::SnapshotBudget);
        }
        encoded?;
        drop(data);
        let manifest = Manifest {
            // Never turn an existing manual or pre-upgrade file into a
            // rotation candidate if it shares the selected height.
            managed: managed && !dir.join(format!("{}.zip", cp.height)).try_exists()?,
            snapshot_version: VERSION,
            database_id,
            genesis_hash: genesis,
            projection,
            height: cp.height,
            block_hash: cp.hash,
            account_max_id,
            dictionary_sha256: dictionary(&tx, account_max_id)?,
            data_sha256: Sha256::digest(&bytes).into(),
        };
        write_zip(dir, &manifest, &bytes)?;
        if managed {
            rotate(dir, database_id, cp.height)?;
        }
        if automatic {
            tx.execute(
                "UPDATE snapshot_state SET last_auto=?1 WHERE id=1",
                [cp.height],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Caller supplies the canonical hash from the captured stable chain.
    pub fn restore_snapshot(
        &mut self,
        dir: &Path,
        genesis: BlockHash,
        target: Checkpoint,
    ) -> Result<()> {
        let (m, data) = read_zip(dir, target.height)?;
        require(
            m.height == target.height && m.block_hash == target.hash && m.genesis_hash == genesis,
            "snapshot differs from stable chain",
        )?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (database_id, projection) = identity(&tx)?;
        require(
            database_id == m.database_id && projection == m.projection,
            "snapshot database or projection mismatch",
        )?;
        let current = checkpoint(&tx)?;
        require(current.height >= m.height, "cannot restore forward")?;
        check_block(&tx, target)?;
        require(
            dictionary(&tx, m.account_max_id)? == m.dictionary_sha256,
            "address dictionary mismatch",
        )?;
        data.validate(&tx, &m)?;
        if current == target {
            // A repeated paused startup must not rewrite an already restored index.
            return Ok(());
        }
        data.write(&tx, target)?;
        tx.commit()?;
        self.finish_snapshot_cleanup(dir)
    }

    /// SQLite commits the cleanup intent together with the rewind. Retry it
    /// before accepting any new scans if the process stopped during unlink.
    pub fn finish_snapshot_cleanup(&mut self, dir: &Path) -> Result<()> {
        let Some(height) = self.conn.query_row(
            "SELECT cleanup_above FROM snapshot_state WHERE id=1",
            [],
            |r| r.get::<_, Option<u64>>(0),
        )?
        else {
            return Ok(());
        };
        if dir.try_exists()? {
            for file in fs::read_dir(dir)? {
                let file = file?;
                let name = file.file_name();
                let Some(h) = name
                    .to_str()
                    .and_then(|s| s.strip_suffix(".zip"))
                    .and_then(|s| s.parse::<u64>().ok())
                else {
                    continue;
                };
                if h > height
                    && file.file_type()?.is_file()
                    && name.to_str() == Some(&format!("{h}.zip"))
                {
                    fs::remove_file(file.path())?;
                }
            }
            File::open(dir)?.sync_all()?;
        }
        self.conn.execute(
            "UPDATE snapshot_state SET cleanup_above=NULL WHERE id=1",
            [],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockBatch, HistoryEvent, Projection, RetentionPolicy};

    #[test]
    fn managed_snapshots_bound_generations_preserve_manual_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let projection = Projection {
            name: "snapshot-test",
            tables: &[HistoryTable::Block],
        };
        for h in 1..=7 {
            let cp = Checkpoint {
                height: h,
                hash: [h as u8; 32],
            };
            let block = BlockBatch {
                height: h,
                hash: cp.hash,
                parent_hash: [(h - 1) as u8; 32],
                events: vec![HistoryEvent {
                    table: HistoryTable::Block,
                    payload: serde_json::json!({"hash":format!("{h:02x}").repeat(32)}),
                }],
                aggregates: vec![],
            };
            store
                .apply_projected_blocks(&[block], 1, &RetentionPolicy::default(), Some(projection))
                .unwrap();
            if h == 1 {
                store.save_snapshot(dir.path(), [0; 32], cp, true).unwrap();
            } else {
                store
                    .save_managed_snapshot(dir.path(), [0; 32], cp)
                    .unwrap();
            }
            if h == 3 {
                store.save_snapshot(dir.path(), [0; 32], cp, false).unwrap();
            }
        }
        for h in 1..=7 {
            assert_eq!(
                dir.path().join(format!("{h}.zip")).exists(),
                matches!(h, 1 | 3 | 5..=7)
            );
        }
        assert_eq!(store.last_auto_snapshot().unwrap(), Some(7));
        assert!(matches!(
            DataV1::capture(&store.conn, 1),
            Err(StorageError::SnapshotBudget)
        ));
        let cp = Checkpoint {
            height: 5,
            hash: [5; 32],
        };
        store.restore_snapshot(dir.path(), [0; 32], cp).unwrap();
        assert_eq!(store.checkpoint().unwrap(), Some(cp));
        assert!(!dir.path().join("7.zip").exists());
    }
}
