//! Optional offline tests using a mainnet block and receipt export, with no
//! access to a running node. The benchmark includes JSON response encoding.
use super::*;
use std::{
    fs::File,
    io::{BufReader, Read},
    path::PathBuf,
    time::Instant,
};

fn frame(reader: &mut impl Read) -> Vec<u8> {
    let mut n = [0; 4];
    reader.read_exact(&mut n).unwrap();
    let mut bytes = vec![0; u32::from_be_bytes(n) as usize];
    reader.read_exact(&mut bytes).unwrap();
    bytes
}

fn export() -> (BufReader<File>, BufReader<File>) {
    let dir = PathBuf::from(std::env::var_os("HASCAN_REPLAY_DIR").unwrap());
    let filename =
        std::env::var_os("HASCAN_REPLAY_FILE").unwrap_or_else(|| "strict.receipts".into());
    (
        BufReader::new(File::open(dir.join("chain.bin")).unwrap()),
        BufReader::new(File::open(dir.join(filename)).unwrap()),
    )
}

struct Sample {
    key: (u64, [u8; 32]),
    block: Vec<u8>,
    raw: Vec<u8>,
    cache: cache::Cache,
}
impl ReceiptSource for Sample {
    fn load(&self, height: u64, _: Option<&str>) -> Result<Arc<ReceiptBlock>, ReceiptError> {
        assert_eq!(height, self.key.0);
        let record = BlockReceipts::decode(&self.raw).unwrap();
        assert_eq!(record.block_hash.as_array(), &self.key.1);
        self.cache.get(height, record.encode(), || {
            let block = BlockRef::decode_exact(
                &self.block,
                mainnet::block_hash,
                mainnet::params::address_policy().context(),
            )
            .unwrap();
            Ok(Arc::new(project(&block, &record).unwrap()))
        })
    }
}

fn timed(count: usize, mut run: impl FnMut() -> Vec<u8>) -> (u128, u128) {
    let expected = run();
    let mut times = Vec::new();
    for _ in 0..count {
        let start = Instant::now();
        let b = run();
        times.push(start.elapsed().as_nanos());
        assert_eq!(b, expected);
    }
    times.sort_unstable();
    (times[count / 2], times[count * 95 / 100])
}

#[test]
#[ignore = "requires HASCAN_REPLAY_DIR; use release mode"]
fn receipt_latency() {
    let (mut blocks, mut records) = export();
    for h in 1..=805704 {
        let mut hash = [0; 32];
        blocks.read_exact(&mut hash).unwrap();
        let block = frame(&mut blocks);
        let raw = frame(&mut records);
        if ![1, 24, 63448, 767851, 805425, 805704].contains(&h) {
            continue;
        }
        let mut source = Sample {
            key: (h, hash),
            block,
            raw,
            cache: cache::Cache::new(ReceiptCacheConfig {
                enable: false,
                ..Default::default()
            }),
        };
        let block_args = vec![("height".to_owned(), h.to_string())];
        let mut tx_args = block_args.clone();
        tx_args.push(("tx_index".to_owned(), if h == 1 { "0" } else { "1" }.into()));
        let run = |s: &Sample, route, args: &[(String, String)]| {
            let reply = hascan::storage::receipts::reply(Some(s), route, args).unwrap();
            assert!(reply.ok);
            serde_json::to_vec(&reply).unwrap()
        };
        let cold = timed(50, || run(&source, "receipt/block", &block_args));
        let original_block = run(&source, "receipt/block", &block_args);
        let original = run(&source, "receipt/transaction", &tx_args);
        source.cache = cache::Cache::new(Default::default());
        assert_eq!(original, run(&source, "receipt/transaction", &tx_args));
        assert_eq!(original_block, run(&source, "receipt/block", &block_args));
        let hot = timed(500, || run(&source, "receipt/block", &block_args));
        let tx = timed(500, || run(&source, "receipt/transaction", &tx_args));
        let entry = source.load(h, None).unwrap();
        println!(
            "height={h} txs={} bytes={} p50/p95_ns cold_block={cold:?} hot_block={hot:?} hot_tx={tx:?}",
            entry.transactions.len() - 1,
            entry.bytes() + source.raw.len()
        );
        if h == 805425 {
            let mut positions = vec![];
            let mut args = block_args.clone();
            loop {
                let page = hascan::storage::receipts::reply(Some(&source), "receipt/block", &args)
                    .unwrap();
                for row in page.data.unwrap()["list"].as_array().unwrap() {
                    positions.push(row["tx_index"].as_u64().unwrap());
                }
                let Some(cursor) = page.next_cursor else {
                    break;
                };
                args = block_args.clone();
                args.push(("cursor".into(), cursor));
            }
            assert_eq!(positions, (1..=999).collect::<Vec<_>>());
        }
    }
}

/// The optional replay export has a 32-byte hash + be32-framed block per
/// height in chain.bin and a matching be32-framed V3 record in strict.receipts.
#[test]
#[ignore = "requires HASCAN_REPLAY_DIR with the mainnet 1..812542 audit export"]
fn historical_settlements() {
    let (mut blocks, mut records) = export();
    // Optional read-only export of the previous implementation's rows.
    let mut baseline =
        std::env::var_os("HASCAN_REPLAY_BASELINE").map(|p| BufReader::new(File::open(p).unwrap()));
    let mut checked = 0;
    let mut max_size = (0, 0);
    let policy = mainnet::params::address_policy();
    let mut totals = BTreeMap::<String, u64>::new();
    let mut projected = 0;
    let all = baseline.is_some() || std::env::var_os("HASCAN_REPLAY_ALL").is_some();
    for h in 1..=812542u64 {
        let mut hash = [0; 32];
        blocks.read_exact(&mut hash).unwrap();
        let bytes = frame(&mut blocks);
        let r = BlockReceipts::decode(&frame(&mut records)).unwrap();
        assert_eq!(&hash, r.block_hash.as_array());
        let relevant = r
            .transactions
            .iter()
            .flat_map(|tx| tx.events.iter())
            .any(|e| {
                matches!(
                    (e.kind.namespace, e.kind.code),
                    (5, 32..=36) | (6, _) | (8, _)
                )
            });
        if !all && !relevant && h != 63448 && h % 10000 != 0 {
            continue;
        }
        let block = BlockRef::decode_exact(&bytes, mainnet::block_hash, policy.context()).unwrap();
        let row = project(&block, &r).unwrap_or_else(|err| panic!("height {h}: {err}"));
        assert_eq!(row.at.height, h);
        if let Some(old) = baseline.as_mut() {
            let mut expected_hash = [0; 32];
            old.read_exact(&mut expected_hash).unwrap();
            assert_eq!(row.at.hash, expected_hash, "block hash at {h}");
            assert_eq!(&*row.data, frame(old), "block summary at {h}");
            for (i, tx) in row.transactions.iter().enumerate() {
                let mut id = [0; 64];
                old.read_exact(&mut id).unwrap();
                assert_eq!(tx.id.as_bytes(), id, "id at {h}/{i}");
                assert_eq!(&*tx.summary, frame(old), "summary at {h}/{i}");
                assert_eq!(&*tx.execution, frame(old), "execution at {h}/{i}");
                checked += 1;
            }
        }
        max_size = max_size.max((row.bytes() + r.encode().len(), h));
        if h.is_multiple_of(100000) {
            println!("checked through {h}");
        }
        if h == 63448 {
            assert_eq!(row.transactions[1].id, row.transactions[2].id);
        }
        let data: Value = serde_json::from_slice(&row.data).unwrap();
        for (name, count) in data["counts"].as_object().unwrap() {
            *totals.entry(name.clone()).or_default() += count.as_u64().unwrap();
        }
        projected += 1;
    }
    if let Some(mut old) = baseline {
        assert_eq!(checked, 1_572_693);
        assert_eq!(old.read(&mut [0]).unwrap(), 0);
        println!("matched {checked} transactions byte for byte, largest cache entry {max_size:?}");
    }
    if all {
        assert_eq!(projected, 812542);
        assert_eq!(totals["transfer"], 650433);
        assert_eq!(totals["gas_fee"], 28551);
    }
    assert_eq!(totals["pushed"] - totals["removed"], 9313);
    println!("812542 records checked, {projected} blocks projected: {totals:?}");
    for (name, expected) in [
        ("channel_open", 130),
        ("channel_close", 103),
        ("tex_directed", 21),
        ("tex_escrow", 932),
        ("inscription_push", 1002),
        ("inscription_clean", 2),
        ("pushed", 9316),
        ("removed", 3),
    ] {
        assert_eq!(totals[name], expected, "{name}");
    }
}
