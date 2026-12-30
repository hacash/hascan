use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use hascan::CoverageState;
use hascan::{
    BlockBatch, BlockHash, BlockSource, Checkpoint, HistoryEvent, HistoryTable, IndexPolicy,
    Indexer, Projection, QueryReply, QueryStore, SourceError, Store, TableRetention,
};
use serde_json::{Value, json};

const ADDR: &str = "1271438866CSDpJUqrnchoJAiGGBFSQhjd";
const CONTRACT: &str = "XFfLWaUpJR5KqrYg4Fh2BiyEMRdHA48ki";
const SCRIPT: &str = "3JnaTy2z2uFPPXGrVH6Q66HeoNfv8Cnnp5";
const TX_ID: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("hascan-query-{}-{now}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Source(Vec<BlockBatch>);

#[test]
fn an_empty_scanned_activity_section_has_zeroes_and_unsupported_address_versions_are_rejected() {
    let dir = Temp::new();
    let path = dir.0.join("index.db");
    let mut writer = Store::open(&path).unwrap();
    let source = Source(vec![block(
        41_000,
        vec![event(HistoryTable::Block, json!({"summary":{"txs":0}}))],
    )]);
    let policy = IndexPolicy {
        scan: hascan::ScanMode::Recent(1),
        ..Default::default()
    };
    Indexer::new(&source, &mut writer, policy).run().unwrap();
    let reader = QueryStore::open(path).unwrap();
    let active = query(&reader, "chain/active", &[]);
    assert_eq!(active.coverage.unwrap().state, CoverageState::Partial);
    assert_eq!(
        active.data.unwrap()["list"],
        json!([[21, 0, 0, 0, 0, 0, 0, 0, 0]])
    );
    let mut version_two = [0u8; 21];
    version_two[0] = 2;
    let invalid = bs58::encode(version_two).with_check().into_string();
    assert_eq!(
        query(&reader, "address/count", &[("address", &invalid)]).http_status(),
        400
    );
}

#[test]
fn payload_limit_returns_a_continuation_and_rejects_one_oversized_row() {
    let dir = Temp::new();
    let path = dir.0.join("index.db");
    let mut writer = Store::open(&path).unwrap();
    let payload = "x".repeat(1_100_000);
    let source = Source(vec![block(
        1,
        vec![
            event(
                HistoryTable::Transaction,
                json!({"hex": "x".repeat(2_200_000)}),
            ),
            event(HistoryTable::Transaction, json!({"hex": payload})),
            event(HistoryTable::Transaction, json!({"hex": payload})),
        ],
    )]);
    Indexer::new(&source, &mut writer, IndexPolicy::default())
        .run()
        .unwrap();
    let reader = QueryStore::open(path).unwrap();
    let page = query(&reader, "history/transaction", &[("limit", "20")]);
    assert_eq!(page.data.unwrap()["list"].as_array().unwrap().len(), 1);
    let cursor = page.next_cursor.unwrap();
    assert_eq!(cursor, "1:2");
    let next = query(
        &reader,
        "history/transaction",
        &[("limit", "20"), ("cursor", &cursor)],
    );
    assert_eq!(next.next_cursor.as_deref(), Some("1:1"));
    let last = query(
        &reader,
        "history/transaction",
        &[("limit", "20"), ("cursor", "1:1")],
    );
    assert_eq!(last.http_status(), 413);
}
const TABLES: &[HistoryTable] = &[
    HistoryTable::Account,
    HistoryTable::CoinTransfer,
    HistoryTable::DefiOperate,
    HistoryTable::AssetCreate,
    HistoryTable::ContractDeploy,
    HistoryTable::ContractUpdate,
    HistoryTable::Block,
    HistoryTable::P2shProof,
    HistoryTable::ContractCall,
    HistoryTable::Transaction,
];

impl BlockSource for Source {
    fn projection(&self) -> Option<Projection> {
        Some(Projection {
            name: "query-fixture/v1",
            tables: TABLES,
        })
    }
    fn stable_tip(&self) -> Result<Checkpoint, SourceError> {
        let block = self.0.last().unwrap();
        Ok(Checkpoint {
            height: block.height,
            hash: block.hash,
        })
    }
    fn hash_at(&self, height: u64) -> Result<Option<BlockHash>, SourceError> {
        Ok(Some([height as u8; 32]))
    }
    fn block_at(&self, height: u64) -> Result<Option<BlockBatch>, SourceError> {
        Ok(self.0.iter().find(|block| block.height == height).cloned())
    }
}

fn event(table: HistoryTable, payload: Value) -> HistoryEvent {
    HistoryEvent { table, payload }
}
fn block(height: u64, events: Vec<HistoryEvent>) -> BlockBatch {
    BlockBatch {
        height,
        hash: [height as u8; 32],
        parent_hash: [(height - 1) as u8; 32],
        events,
        aggregates: vec![],
    }
}
fn query(store: &QueryStore, token: &str, params: &[(&str, &str)]) -> QueryReply {
    store
        .query(
            token,
            &params
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect::<Vec<_>>(),
        )
        .unwrap()
}

fn fixture() -> Source {
    use HistoryTable::*;
    Source(vec![
        block(
            1,
            vec![
                event(
                    Account,
                    json!({"address":ADDR,"timestamp":10,"used_fee":"0.1000000000000000001","minted_diamond":1}),
                ),
                event(
                    Account,
                    json!({"address":SCRIPT,"timestamp":10,"script":true}),
                ),
                event(
                    CoinTransfer,
                    json!({"from":ADDR,"to":CONTRACT,"coin_type":1,"coin_amt":5}),
                ),
                event(
                    AssetCreate,
                    json!({"serial":10,"issuer":ADDR,"ticket":"TC","name":"Token","decimal":3,"supply":"10000000","protocol_cost":"1:248"}),
                ),
                event(
                    ContractDeploy,
                    json!({"address":CONTRACT,"deployer":ADDR,"nonce":0,"code_size":16,"protocol_cost":"1:248","deploy_tx_id":TX_ID}),
                ),
                event(
                    Block,
                    json!({"summary":{"txs":2,"hac":"0.00000005","message":1,"msg":2,"blob":1}}),
                ),
            ],
        ),
        block(
            2,
            vec![
                event(
                    Account,
                    json!({"address":ADDR,"timestamp":20,"used_fee":"2:247","block_reward":4}),
                ),
                event(
                    CoinTransfer,
                    json!({"from":ADDR,"to":ADDR,"coin_type":1,"coin_amt":10}),
                ),
                event(
                    CoinTransfer,
                    json!({"from":CONTRACT,"to":ADDR,"coin_type":2,"coin_amt":20}),
                ),
                event(
                    CoinTransfer,
                    json!({"from":CONTRACT,"to":ADDR,"coin_type":4,"coin_amt":50,"serial":10}),
                ),
                event(
                    P2shProof,
                    json!({"address":SCRIPT,"timestamp":20,"tx_id":TX_ID}),
                ),
                event(
                    DefiOperate,
                    json!({"kind":1,"addr1":ADDR,"addr2":CONTRACT,"tarid":"abcdef","data":"1:248,2:248"}),
                ),
                event(
                    ContractUpdate,
                    json!({"address":CONTRACT,"updater":ADDR,"edit_size":2,"tx_id":TX_ID,"protocol_cost":"1:248"}),
                ),
                event(ContractCall, json!({"address":CONTRACT})),
                event(
                    Block,
                    json!({"hash":"ab".repeat(32),"summary":{"txs":3,"hac":"0.00000010"}}),
                ),
            ],
        ),
    ])
}

#[test]
fn directory_and_exact_cumulative_data_survive_history_retention() {
    let dir = Temp::new();
    let path = dir.0.join("index.db");
    assert!(QueryStore::open(&path).is_err());
    assert!(!path.exists());
    let mut writer = Store::open(&path).unwrap();
    let mut policy = IndexPolicy::default();
    policy.retention.rolling_blocks = Some(1);
    policy.retention.tables.insert(
        HistoryTable::CoinTransfer,
        TableRetention {
            max_rows: Some(2),
            ..Default::default()
        },
    );
    Indexer::new(&fixture(), &mut writer, policy).run().unwrap();
    let reader = QueryStore::open(&path).unwrap();
    let q = |route, params: &[(&str, &str)]| query(&reader, route, params);
    assert_eq!(q("status", &[]).data.unwrap()["checkpoint"]["height"], 2);
    let account = q("address/count", &[("address", ADDR)]).data.unwrap()["list"][0].clone();
    assert_eq!(account["used_fee"], "0.3000000000000000001");
    assert_eq!(account["timestamp"], 10);
    assert_eq!(account["minted_diamond"], 1);
    assert_eq!(account["block_reward"], 4);
    assert_eq!(
        q(
            "address/count",
            &[("address", "1271438866CSDpJUqrnchoJAiGGBFSQhjc")]
        )
        .http_status(),
        400
    );
    let asset = q("ecosystem/asset", &[("serial", "10")]);
    assert_eq!(asset.coverage.unwrap().state, CoverageState::Complete);
    assert_eq!(asset.data.unwrap()["list"][0]["height"], 1);
    assert_eq!(
        q(
            "ecosystem/asset/issuers",
            &[("serial", "10"), ("serial", "11")]
        )
        .data
        .unwrap()["issuers"],
        json!({"10":ADDR})
    );
    assert_eq!(
        q("ecosystem/asset", &[("serial", "11")]).data.unwrap()["list"],
        json!([])
    );
    let contract = q("ecosystem/contract/detail", &[("address", CONTRACT)])
        .data
        .unwrap();
    assert_eq!(contract["contract"]["deploy_tx_id"], format!("0x{TX_ID}"));
    assert_eq!(contract["contract"]["calls"], 1);
    assert_eq!(
        contract["updates"]["list"][0]["tx_id"],
        format!("0x{TX_ID}")
    );
    let scripts = q("p2sh/list", &[]).data.unwrap();
    assert_eq!(scripts["total"], 1);
    assert_eq!(scripts["list"][0]["first_ts"], 10);
    assert_eq!(scripts["list"][0]["first_height"], 2);
    assert_eq!(scripts["list"][0]["first_tx_id"], format!("0x{TX_ID}"));
    assert_eq!(
        q("ecosystem/stats", &[]).data.unwrap()["messages"],
        json!({"message_total":1,"blob_total":1})
    );
    assert_eq!(q("chain/active", &[]).data.unwrap()["list"][0][2], 5);
    let first = q("block/summary", &[("height", "1")]);
    assert_eq!(first.http_status(), 409);
    assert_eq!(first.coverage.unwrap().reason, Some("history_pruned"));
    let summary = q("block/summary", &[("height", "2")]).data.unwrap();
    assert_eq!(summary["txs"], 3);
    assert_eq!(summary["block_hash"], "ab".repeat(32));
    assert_eq!(
        q("history/vm_log", &[]).error.unwrap().code,
        "not_projected"
    );
    let transfers = q("coin/transfer", &[("both", ADDR)]);
    assert_eq!(transfers.coverage.unwrap().complete_from_height, None);
    assert_eq!(transfers.data.unwrap()["list"].as_array().unwrap().len(), 1);
    assert_eq!(
        q("coin/transfer", &[("coin_type", "4")]).data.unwrap()["list"][0][5],
        10
    );
    assert_eq!(
        q("defi/operate", &[("both", CONTRACT)]).data.unwrap()["list"][0][4],
        "ABCDEF"
    );
}

#[test]
fn cursors_deduplicate_self_transfers_and_rank_snapshots_are_atomic() {
    use hascan::{RankBalance, RankCoin};
    let dir = Temp::new();
    let path = dir.0.join("index.db");
    let mut writer = Store::open(&path).unwrap();
    Indexer::new(&fixture(), &mut writer, IndexPolicy::default())
        .run()
        .unwrap();
    let reader = QueryStore::open(path).unwrap();
    let q = |route, params: &[(&str, &str)]| query(&reader, route, params);
    let mut cursor = None;
    for amount in [20, 10, 5] {
        let mut params = vec![("both", ADDR), ("limit", "1")];
        if let Some(before) = cursor.as_deref() {
            params.push(("cursor", before));
        }
        let response = q("coin/transfer", &params);
        let list = response.data.unwrap()["list"].clone();
        assert_eq!(list[0][4], amount);
        if amount == 10 {
            assert_eq!(list[0][1], list[0][2]);
        }
        cursor = response.next_cursor;
    }
    assert!(cursor.is_none());
    assert_eq!(q("coin/transfer", &[("page", "1002")]).http_status(), 400);
    assert_eq!(
        q("coin/transfer", &[("page", "2"), ("cursor", "1:2")]).http_status(),
        400
    );
    let anchor = writer.checkpoint().unwrap().unwrap();
    let wrong = Checkpoint {
        height: 2,
        hash: [0; 32],
    };
    let head = Checkpoint {
        height: 3,
        hash: [3; 32],
    };
    let ranks = [
        RankBalance {
            address: ADDR.to_owned(),
            coin: RankCoin::Btc,
            atomic: 42,
        },
        RankBalance {
            address: CONTRACT.to_owned(),
            coin: RankCoin::Btc,
            atomic: 420,
        },
    ];
    assert_eq!(q("ranking/top100", &[]).http_status(), 409);
    assert!(writer.replace_rankings(&head, &wrong, &ranks).is_err());
    writer.replace_rankings(&head, &anchor, &ranks).unwrap();
    let response = q("ranking/top100", &[("coin", "BTC")]).data.unwrap();
    assert_eq!(response["ranking_height"], 3);
    assert_eq!(response["ranking_anchor_height"], 2);
    assert_eq!(response["list"][0], json!([CONTRACT, 0.0000042]));
    assert_eq!(response["atomic"][0], "420");
    let hac = [ADDR, CONTRACT].map(|address| RankBalance {
        address: address.to_owned(),
        coin: RankCoin::Hac,
        atomic: 0,
    });
    let fractions = [
        (ADDR.to_owned(), "03".into()),
        (CONTRACT.to_owned(), "031".into()),
    ]
    .into();
    writer
        .replace_rankings_precise(&head, &anchor, &hac, &fractions)
        .unwrap();
    assert!(writer.has_precise_rankings().unwrap());
    let response = q("ranking/top100", &[("coin", "HAC")]).data.unwrap();
    assert_eq!(response["list"][0][0], CONTRACT);
    assert_eq!(response["zhu_fraction"], json!(["031", "03"]));
    let bad = [(ADDR.to_owned(), "30".into())].into();
    assert!(
        writer
            .replace_rankings_precise(&head, &anchor, &hac, &bad)
            .is_err()
    );
    assert_eq!(
        q("ranking/top100", &[("coin", "HAC")]).data.unwrap(),
        response
    );
    let old = rusqlite::Connection::open(dir.0.join("index.db")).unwrap();
    old.execute_batch("DROP TRIGGER clear_hac_fraction; DROP TABLE query_hac_fraction;")
        .unwrap();
    assert!(!writer.has_precise_rankings().unwrap());
    let legacy = q("ranking/top100", &[("coin", "HAC")]).data.unwrap();
    assert_eq!(legacy["zhu_fraction"], json!(["", ""]));
    writer.replace_rankings(&head, &anchor, &ranks).unwrap();
    assert_eq!(writer.account_addresses_after(None, 1).unwrap(), vec![ADDR]);
    assert_eq!(
        writer.account_addresses_after(Some(ADDR), 20).unwrap(),
        vec![SCRIPT]
    );
}

#[test]
fn transfer_scope_covers_every_page_including_empty_and_pruned_histories() {
    for pruned in [false, true] {
        let dir = Temp::new();
        let path = dir.0.join("index.db");
        let mut writer = Store::open(&path).unwrap();
        let mut policy = IndexPolicy::default();
        if pruned {
            policy.retention.rolling_blocks = Some(1);
        }
        Indexer::new(&fixture(), &mut writer, policy).run().unwrap();
        let reader = QueryStore::open(path).unwrap();
        let check = |params: &[(&str, &str)]| {
            let response = query(&reader, "coin/transfer", params);
            let json = serde_json::to_value(&response).unwrap();
            assert_eq!(json["data"]["scope"], "top_level_declarations");
            assert_eq!(json["coverage"]["scope"], "top_level_declarations");
            let coverage = response.coverage.as_ref().unwrap();
            assert_eq!(
                coverage.state,
                if pruned {
                    CoverageState::Partial
                } else {
                    CoverageState::Complete
                }
            );
            assert_eq!(
                coverage.complete_from_height,
                Some(if pruned { 2 } else { 1 })
            );
            response
        };
        let outgoing = check(&[("from", ADDR)]);
        assert_eq!(
            outgoing.data.unwrap()["list"].as_array().unwrap().len(),
            if pruned { 1 } else { 2 }
        );
        let incoming = check(&[("to", ADDR), ("limit", "1")]);
        assert_eq!(incoming.data.unwrap()["list"][0][4], 20);
        let after = incoming.next_cursor.unwrap();
        let next = check(&[("to", ADDR), ("limit", "1"), ("cursor", &after)]);
        assert_eq!(next.data.unwrap()["list"][0][4], 10);
        assert!(next.next_cursor.is_none());
        assert_eq!(check(&[("both", SCRIPT)]).data.unwrap()["list"], json!([]));
        let status = serde_json::to_value(query(&reader, "status", &[])).unwrap();
        assert!(status["coverage"].get("scope").is_none());
    }
}

#[test]
fn standalone_receipts_ignore_existing_sidecars() {
    let dir = Temp::new();
    let path = dir.0.join("index.db");
    let _writer = Store::open(&path).unwrap();
    let reader = QueryStore::open(&path).unwrap();
    let old = dir.0.join("index.db.receipts.sqlite3");
    fs::write(&old, b"obsolete").unwrap();
    let reply = query(&reader, "receipt/block", &[("height", "1")]);
    assert_eq!(reply.http_status(), 409);
    assert_eq!(reply.error.unwrap().code, "not_projected");
    assert_eq!(fs::read(old).unwrap(), b"obsolete");
}

#[test]
fn live_receipt_scope_gaps_duplicate_ids_pagination_and_filters() {
    use hascan::storage::receipts::{
        self, ReceiptBlock, ReceiptError, ReceiptSource, ReceiptTransaction,
    };
    use std::sync::Arc;
    struct Source(bool);
    impl ReceiptSource for Source {
        fn load(&self, h: u64, _: Option<&str>) -> Result<Arc<ReceiptBlock>, ReceiptError> {
            if h == 1 {
                return Err(ReceiptError::Missing);
            }
            if h > 2 {
                return Err(ReceiptError::NotStable(2));
            }
            let rows = (0..4)
                .map(|i| {
                    let events = if i == 3 {
                        json!([{"data":"a".repeat(2*1024*1024)}])
                    } else {
                        json!([])
                    };
                    ReceiptTransaction::new(
                        if i == 1 || i == 2 {
                            TX_ID.into()
                        } else {
                            "00".repeat(32)
                        },
                        &json!({"gas_charged":i,"counts":{"channel_close":u32::from(i==2)}}),
                        &json!({"events":events,"gas_used":10+i,"gas_charged":i}),
                    )
                })
                .collect();
            Ok(Arc::new(ReceiptBlock::new(
                Checkpoint {
                    height: h,
                    hash: [2; 32],
                },
                &json!({"features":["gas","channel"],"tx_count":3,"block_events":[],"updated":self.0}),
                rows,
            )))
        }
    }
    let get = |updated, route, params: &[(&str, &str)]| {
        let args = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<Vec<_>>();
        receipts::reply(Some(&Source(updated)), route, &args).unwrap()
    };
    let block = |p: &[(&str, &str)]| get(false, "receipt/block", p);
    assert_eq!(
        block(&[("height", "1")]).coverage.unwrap().reason,
        Some("receipt_unavailable")
    );
    let gap = block(&[("height", "3")]).coverage.unwrap();
    assert_eq!(gap.reason, Some("not_scanned"));
    assert_eq!(gap.indexed_through_height, Some(2));
    let page = block(&[("height", "2"), ("limit", "1")]);
    assert_eq!(page.data.unwrap()["list"][0]["tx_index"], 1);
    let cursor = page.next_cursor.unwrap();
    let params = [("height", "2"), ("cursor", cursor.as_str())];
    let next = block(&params);
    assert_eq!(next.data.unwrap()["list"][0]["gas_charged"], 2);
    assert_eq!(next.next_cursor, None);
    assert_eq!(get(true, "receipt/block", &params).http_status(), 400);
    let filtered = block(&[("height", "2"), ("event", "channel_close")])
        .data
        .unwrap();
    assert_eq!(filtered["list"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["list"][0]["tx_index"], 2);
    assert_eq!(filtered["tx_count"], 3);
    assert_eq!(
        block(&[("height", "2"), ("event", "tex_delivery")])
            .coverage
            .unwrap()
            .reason,
        Some("feature_unavailable")
    );
    assert_eq!(
        block(&[("height", "2"), ("block_hash", &"ff".repeat(32))]).http_status(),
        409
    );
    assert_eq!(
        block(&[("height", "2"), ("cursor", "1:2:fake")]).http_status(),
        400
    );
    let at = |i| {
        get(
            false,
            "receipt/transaction",
            &[("height", "2"), ("tx_index", i)],
        )
    };
    assert_eq!(at("4").http_status(), 400);
    assert_eq!(at("3").http_status(), 413);
    let second = at("2").data.unwrap();
    assert_eq!(second["positions"], json!([1, 2]));
    assert_eq!(second["gas_used"], 12);
    assert_eq!(second["features"], json!(["gas", "channel"]));
    assert_eq!(second["tx_id"], TX_ID);
}
