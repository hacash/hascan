use super::*;
use base::state::MemState;
use engine::EngineConfig;
use engine::receipts::BlockReceipts;
use mainnet::BlockRef;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::PathBuf,
};

fn frame(f: &mut impl Read) -> Vec<u8> {
    let mut n = [0; 4];
    f.read_exact(&mut n).unwrap();
    let mut v = vec![0; u32::from_be_bytes(n) as usize];
    f.read_exact(&mut v).unwrap();
    v
}

#[test]
#[ignore = "requires HASCAN_REPLAY_DIR chain, strict receipts and state at 812542"]
fn objects_mainnet() {
    super::bench::memory("before");
    let dir = PathBuf::from(std::env::var_os("HASCAN_REPLAY_DIR").unwrap());
    let open = |file: &str| BufReader::new(File::open(dir.join(file)).unwrap());
    let mut blocks = open("chain.bin");
    let mut records = open("strict.receipts");
    let policy = mainnet::params::address_policy();
    let start = std::time::Instant::now();
    let service = ObjectHistory::new(super::both_histories());
    let mut index = service.0.write().unwrap();
    let mut loaded = 0;
    for h in 1..=812542 {
        let mut hash = [0; 32];
        blocks.read_exact(&mut hash).unwrap();
        let bytes = frame(&mut blocks);
        let r = BlockReceipts::decode(&frame(&mut records)).unwrap();
        assert_eq!(&hash, r.block_hash.as_array());
        index
            .apply(h, &r, || {
                loaded += 1;
                BlockRef::decode_exact(&bytes, mainnet::block_hash, policy.context())
            })
            .unwrap_or_else(|e| panic!("{h}: {e}"));
        if h == 812542 {
            index.tip_time = Some(
                BlockRef::decode_exact(&bytes, mainnet::block_hash, policy.context())
                    .unwrap()
                    .block()
                    .header
                    .timestamp
                    .value(),
            );
        }
        index.height = h;
        index.hash = hash;
    }
    println!(
        "elapsed {:?}, blocks loaded {loaded}, diamond rows {} bytes {} gap {}, assets {} bytes {} gap {}",
        start.elapsed(),
        index.diamonds.rows.len(),
        index.diamonds.bytes,
        index.diamonds.gap,
        index.assets.rows.len(),
        index.assets.bytes,
        index.assets.gap
    );
    super::bench::memory("after scan before state fixture");
    let snapshot = MemState::new(policy.context());
    let mut f = open("strict.812542.bin");
    while !f.fill_buf().unwrap().is_empty() {
        let k = frame(&mut f);
        let v = frame(&mut f);
        if matches!(k[0], 11 | 13 | 17) {
            snapshot.put(k, v);
        }
    }
    let state = CoreStateRead::wrap(&snapshot);
    let mut transfers = 0;
    let d = &index.diamonds;
    assert_eq!(d.gap, 0);
    assert_eq!(d.pruned, 0);
    assert_eq!(d.posts.len(), 142572);
    for (name, posts) in &d.posts {
        let mut owner = None;
        for &pos in posts {
            let row = &d.rows[pos as usize].0;
            if row.kind.transfer() {
                assert_eq!(owner, row.from, "{} at {}", name.to_readable(), row.height);
                transfers += 1;
            }
            if row.kind == Kind::Mint || row.kind.transfer() {
                owner = row.to;
            }
        }
        assert_eq!(owner, Some(state.diamond(name).unwrap().unwrap().address));
    }
    assert_eq!(transfers, 1152228);
    assert_eq!(index.assets.gap, 0);
    assert_eq!(index.assets.rows.len(), 6972);
    index
        .reconcile(state, |_| panic!("unexpected holder overflow"))
        .unwrap();
    assert_eq!(index.holdings.len(), 18);
    assert_eq!(index.pairs, 237);
    for m in index.holdings.values() {
        assert_eq!(m.supply, m.balances.values().sum::<u64>());
    }
    drop(index);
    let diamond = service.query(
        "diamond/history",
        &[
            ("name".into(), "XXITVK".into()),
            ("limit".into(), "100".into()),
        ],
    );
    let asset = service.query("asset/analysis", &[("serial".into(), "1025".into())]);
    assert_eq!(asset.data.as_ref().unwrap()["distribution"]["holders"], 97);
    let rows = diamond.data.as_ref().unwrap()["list"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| r["height"] == 809854 && r["tx_index"] == 6)
            .count(),
        2
    );
    assert!(
        rows.iter()
            .any(|r| r["height"] == 809854 && r["held_seconds"] == 0)
    );
    assert!(rows[0]["held_seconds"].as_u64().is_some_and(|s| s > 0));
    let before = asset.data.as_ref().unwrap()["distribution"].clone();
    for (route, key, value) in [
        ("asset/analysis", "serial", "1025"),
        ("diamond/history", "name", "XXITVK"),
    ] {
        let args = [(key.to_owned(), value.to_owned())];
        let mut us = Vec::new();
        for _ in 0..100 {
            let start = std::time::Instant::now();
            let reply = service.query(route, &args);
            assert!(reply.ok);
            std::hint::black_box(serde_json::to_vec(&reply).unwrap());
            us.push(start.elapsed().as_micros());
        }
        us.sort_unstable();
        println!("{route} p50={}us p95={}us", us[49], us[94]);
    }
    for scope in ["asset", "diamond"] {
        let reply = service.query(
            "prune",
            &[
                ("scope".into(), scope.into()),
                ("through".into(), "812542".into()),
            ],
        );
        assert_eq!(reply.data.unwrap()["retained_bytes"], 0);
    }
    let after = service
        .query("asset/analysis", &[("serial".into(), "1025".into())])
        .data
        .unwrap();
    assert_eq!(after["distribution"], before);
    assert_eq!(after["transfers"], 0);
    assert!(service.0.read().unwrap().diamonds.posts.is_empty());
    if let Some(path) = std::env::var_os("HASCAN_OBJECT_SAMPLE") {
        std::fs::write(path, serde_json::to_vec(&[diamond, asset]).unwrap()).unwrap();
    }
}

fn row(height: u64, event: u32) -> Row {
    Row {
        height,
        timestamp: height * 300,
        tx: 1,
        event,
        id: [0; 32],
        kind: Kind::Transfer,
        from: Some(Address::default()),
        to: Some(Address::from([1; 21])),
        amount: 10,
    }
}

#[test]
fn intersect_limits_evict_whole_heights_and_shared_references() {
    let mut h = History::new(Limits {
        max_events: 2,
        keep_blocks: 3,
        prune_through: 1,
        enabled: true,
        ..Limits::asset()
    });
    h.base = u32::MAX;
    for n in 1..=3 {
        h.advance(n, true);
        h.push(row(n, 0), Box::new([1u64, 2]));
    }
    assert_eq!(h.posts[&1], VecDeque::from([u32::MAX, 0]));
    h.push(row(3, 1), Box::new([2]));
    assert_eq!(h.pruned, 2);
    assert_eq!(h.posts[&1], VecDeque::from([0]));
    h.push(row(3, 2), Box::new([2]));
    assert!(h.posts.is_empty());
    assert_eq!(h.bytes, 0);
    h.push(row(3, 3), Box::new([1]));
    assert!(h.rows.is_empty());
    h.push(row(4, 0), Box::new([1]));
    h.advance(7, true);
    assert!(h.posts.is_empty());
    h.limits.max_bytes = History::<u64>::charge(1) - 1;
    h.push(row(8, 0), Box::new([2]));
    assert_eq!(h.pruned, 8);
    assert_eq!(h.bytes, 0);
}

#[test]
fn paging_pruning_gaps_and_unverified_supply() {
    let service = ObjectHistory::new(super::both_histories());
    let name = DiamondName::from_readable("XXITVK").unwrap();
    let mut x = service.0.write().unwrap();
    x.height = 6;
    x.assets.advance(1, false);
    x.assets.push(row(2, 0), Box::new([1025]));
    x.assets.push(row(3, 1), Box::new([1025]));
    x.diamonds.push(row(4, 0), Box::new([name]));
    x.verified_at = Some(6);
    x.holdings.insert(
        1025,
        Holdings {
            limited: false,
            issuer: Some(Address::default()),
            supply: 30,
            balances: BTreeMap::from([(Address::default(), 20)]),
        },
    );
    let d = x.distribution(1025);
    assert_eq!(d["verified"], false);
    assert_eq!(d["difference"], "10");
    assert!(d.get("top").is_none());
    x.holdings.get_mut(&1025).unwrap().supply = 20;
    drop(x);
    let mut args = vec![
        ("serial".into(), "1025".into()),
        ("limit".into(), "1".into()),
    ];
    let query = |p: &[(String, String)]| service.query("asset/analysis", p);
    let first = query(&args);
    assert_eq!(first.coverage.unwrap().reason, Some("receipt_gap"));
    let first_data = first.data.unwrap();
    assert_eq!(first_data["volume"], "20");
    assert_eq!(first_data["distribution"]["holders"], 1);
    args.push(("cursor".into(), first.next_cursor.unwrap()));
    let last = query(&args);
    assert_eq!(last.data.unwrap()["list"][0]["height"], 2);
    assert!(last.next_cursor.is_none());
    assert!(
        service
            .query(
                "prune",
                &[
                    ("scope".into(), "asset".into()),
                    ("through".into(), "3".into())
                ]
            )
            .ok
    );
    assert_eq!(query(&args).http_status(), 409);
    args.pop();
    let empty = query(&args);
    let cov = empty.coverage.unwrap();
    assert_eq!(cov.complete_from_height, Some(4));
    assert_eq!(cov.reason, Some("history_pruned"));
    let v = empty.data.unwrap();
    assert_eq!(v["total"], 0);
    assert_eq!(v["distribution"], first_data["distribution"]);
    assert_eq!(
        service
            .query("diamond/history", &[("name".into(), "XXITVK".into())])
            .data
            .unwrap()["total"],
        1
    );
    args.push(("serial".into(), "1025".into()));
    assert_eq!(query(&args).http_status(), 400);
    let mut x = service.0.write().unwrap();
    x.max_pairs = 0;
    x.touch(1025, Address::from([1; 21]));
    assert!(x.limited(1025));
    assert!(x.distribution(1025).get("top").is_none());
}

#[test]
fn named_delivery_and_inscriptions_are_indexed_in_execution_order() {
    use base::{
        action::TransferAsset,
        types::{BlockBuilder, TX_TYPE_3, TxBuilder},
    };
    use engine::receipts::{self as r, ActionPath, Event, EventData, Features, TxReceipt};
    use field::{Amount, DiamondInscript, DiamondNameListMax200};
    use mainnet::{
        MainnetAction,
        receipt::{self as m, MainnetEvent as M},
    };
    let policy = mainnet::params::address_policy();
    let a = Address::default();
    let b = Address::from([1; 21]);
    let genesis = mainnet::Mainnet.genesis().unwrap();
    let mut tx = TxBuilder::standard_by(TX_TYPE_3, a, Amount::zhu(1), 1).unwrap();
    for action in [
        r#"{"kind":35,"from_diamond":"XXITVK","to_diamond":"WTYUIA","index":1,"protocol_cost":"0:0"}"#,
        r#"{"kind":36,"diamond":"XXITVK","index":0,"protocol_cost":"0:0"}"#,
    ] {
        tx.push_action(MainnetAction::from_json(action, policy.context()).unwrap())
            .unwrap();
    }
    let mut builder = BlockBuilder::new(genesis.block().header);
    builder.set_height(1);
    builder
        .push_transaction(genesis.block().txs[0].clone())
        .unwrap();
    builder
        .push_transaction(tx.finalize(policy.context()).unwrap())
        .unwrap();
    builder.update_mrklroot();
    let block = builder
        .finalize(mainnet::block_hash, policy.context())
        .unwrap();
    let delivery = |to| {
        Event::new(
            ActionPath::default(),
            EventData::TexDelivery {
                from: a,
                to,
                asset: TransferAsset::Diamond(
                    DiamondNameListMax200::from_readable("XXITVK").unwrap(),
                ),
            },
        )
    };
    let edit = M::InscriptionEdit(m::InscriptionEdit {
        payer: a,
        owner: b,
        cost: Amount::zero(),
        diamond: DiamondName::from_readable("XXITVK").unwrap(),
        index: 1.into(),
        inscription: DiamondInscript::default(),
    });
    let moved = M::InscriptionMove(m::InscriptionMove {
        from_owner: a,
        to_owner: b,
        target_index: 2.into(),
        inscription: DiamondInscript::default(),
    });
    let drop_event = M::InscriptionDrop(m::InscriptionDrop { owner: a });
    let ext = |i, x: M| Event::new(ActionPath::from_slice(&[i]), x.into_event());
    let events = vec![
        delivery(a),
        delivery(b),
        ext(2, edit),
        ext(0, moved),
        ext(1, drop_event),
    ];
    let tx = |events: Vec<Event>| TxReceipt {
        gas_used: 0,
        gas_charged: 0,
        events: events.into(),
    };
    let record = BlockReceipts {
        block_hash: block.hash(),
        features: Features::from_groups([
            r::TRANSFER,
            r::BURN,
            r::TEX,
            m::DIAMOND_MINT,
            m::INSCRIPTION,
        ]),
        transactions: vec![tx(vec![]), tx(events)],
        block_events: vec![],
    };
    let service = ObjectHistory::new(super::both_histories());
    let mut x = service.0.write().unwrap();
    x.apply(1, &record, || Ok(block)).unwrap();
    x.height = 1;
    drop(x);
    let q = |s: &str| {
        service
            .query("diamond/history", &[("name".into(), s.into())])
            .data
            .unwrap()
    };
    let v = q("XXITVK");
    assert_eq!(v["total"], 4);
    assert_eq!(v["transfers"], 1);
    assert_eq!(v["list"][0]["type"], "inscription_drop");
    assert_eq!(v["list"][1]["target"], "WTYUIA");
    assert_eq!(v["list"][2]["type"], "inscription_edit");
    assert_eq!(v["list"][3]["type"], "tex_delivery");
    assert_eq!(q("WTYUIA")["list"][0]["source"], "XXITVK");
}

fn cache() -> CacheConfig {
    CacheConfig {
        max_disk_bytes: 1 << 20,
        max_pending_bytes: 16384,
        max_cache_bytes: 8192,
        checkpoint_interval: 1000,
        ..CacheConfig::default()
    }
}
fn open_cache(dir: &tempfile::TempDir, config: ObjectConfig, opts: CacheConfig) -> ObjectHistory {
    let svc = ObjectHistory::persistent(config, dir.path(), opts).unwrap();
    svc.0
        .write()
        .unwrap()
        .restore([7; 32], u64::MAX, |h| Ok([h as u8; 32]))
        .unwrap();
    svc
}
fn add_rows(svc: &ObjectHistory, end: u64) {
    let mut x = svc.0.write().unwrap();
    let a = DiamondName::from_readable("XXITVK").unwrap();
    let b = DiamondName::from_readable("WTYUIA").unwrap();
    for h in x.height + 1..=end {
        x.diamonds.advance(h, true);
        x.assets.advance(h, true);
        x.diamonds.push(row(h, 0), Box::new([a, b]));
        let mut mv = row(h, 1);
        mv.kind = Kind::Move;
        x.diamonds.push(mv, Box::new([b, a]));
        x.assets.push(row(h, 2), Box::new([1025]));
        x.height = h;
        x.tip_time = Some(h * 300);
        x.hash = [h as u8; 32];
        x.maintain().unwrap();
    }
    x.commit().unwrap();
}
fn view(svc: &ObjectHistory, diamond: bool) -> serde_json::Value {
    let (route, key, value) = if diamond {
        ("diamond/history", "name", "XXITVK")
    } else {
        ("asset/analysis", "serial", "1025")
    };
    let reply = svc.query(route, &[(key.into(), value.into())]);
    assert!(reply.ok);
    serde_json::to_value(reply).unwrap()
}
#[test]
fn paged_matches_live_after_restart_append_manual_and_automatic_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = super::both_histories();
    config.asset.keep_blocks = 811;
    config.diamond.max_events = 1501;
    let memory = ObjectHistory::new(config);
    let paged = open_cache(&dir, config, cache());
    for svc in [&memory, &paged] {
        add_rows(svc, 1279);
    }
    for dia in [false, true] {
        assert_eq!(view(&memory, dia), view(&paged, dia))
    }
    let before = view(&paged, true);
    assert_eq!(before["data"]["total"], 1500);
    let reply = paged.query(
        "prune",
        &[
            ("through".into(), "1270".into()),
            ("scope".into(), "diamond".into()),
        ],
    );
    assert_eq!(reply.data.unwrap()["persistent"], false);
    assert_eq!(view(&paged, true)["data"]["total"], 18);
    paged.0.write().unwrap().commit().unwrap();
    drop(paged);
    let paged = open_cache(&dir, config, cache());
    assert_eq!(before, view(&paged, true));
    for svc in [&memory, &paged] {
        add_rows(svc, 1461);
    }
    for dia in [false, true] {
        assert_eq!(view(&memory, dia), view(&paged, dia))
    }
    let x = paged.0.read().unwrap();
    let d = x.disk.as_ref().unwrap();
    assert!(d.peak <= cache().max_disk_bytes);
    assert!(d.reader.cache.lock().unwrap().used <= cache().max_cache_bytes);
}

#[test]
fn damaged_pages_interrupted_write_anchor_and_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = super::both_histories();
    let open = || open_cache(&dir, cfg, cache());
    let svc = open();
    add_rows(&svc, 300);
    let other = ObjectHistory::persistent(cfg, dir.path(), cache()).unwrap();
    assert!(
        other
            .0
            .write()
            .unwrap()
            .restore([7; 32], 300, |_| Ok([44; 32]))
            .is_err()
    );
    drop(other);
    let path = dir.path().join("objects-v3");
    std::fs::write(path.join("current.new"), b"interrupted").unwrap();
    std::fs::write(path.join("0000000000012345.seg"), b"uncommitted").unwrap();
    drop(svc);
    let svc = open();
    assert_eq!(view(&svc, true)["data"]["total"], 600);
    assert!(!path.join("current.new").exists());
    assert!(!path.join("0000000000012345.seg").exists());
    drop(svc);
    let file = path.join("0000000000000001.seg");
    let mut data = std::fs::read(&file).unwrap();
    data[0] ^= 1;
    std::fs::write(file, data).unwrap();
    let svc = open();
    assert_eq!(svc.0.read().unwrap().height, 0);
    add_rows(&svc, 200);
    drop(svc);
    let svc = ObjectHistory::persistent(cfg, dir.path(), cache()).unwrap();
    svc.0
        .write()
        .unwrap()
        .restore([7; 32], 200, |_| Ok([0; 32]))
        .unwrap();
    assert_eq!(svc.0.read().unwrap().height, 0);
    add_rows(&svc, 10);
    drop(svc);
    std::fs::write(path.join("current"), b"broken").unwrap();
    assert_eq!(open().0.read().unwrap().height, 0);
}

#[test]
fn disk_pressure_expels_whole_segments_and_preserves_pending_balances() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = super::both_histories();
    let open = || open_cache(&dir, cfg, cache());
    let svc = open();
    add_rows(&svc, 15001);
    {
        let mut x = svc.0.write().unwrap();
        x.touch(1025, Address::default());
        x.verified_at = Some(14500);
        x.assets.gap = 14800;
        x.commit().unwrap();
        assert!(x.disk.as_ref().unwrap().peak <= cache().max_disk_bytes);
        assert!(x.diamonds.pruned > 0);
    }
    let expected = view(&svc, true);
    assert_eq!(expected["coverage"]["state"], "partial");
    drop(svc);
    let svc = open();
    assert_eq!(expected, view(&svc, true));
    let x = svc.0.read().unwrap();
    assert!(x.dirty.contains(&(1025, Address::default())));
    assert_eq!(x.assets.gap, 14800);
    assert_eq!(x.verified_at, Some(14500));
}

#[test]
fn stricter_limits_reuse_anchor_and_cut_exact_page_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = super::both_histories();
    let opts = CacheConfig {
        max_pending_bytes: 256 << 10,
        ..cache()
    };
    let svc = open_cache(&dir, cfg, opts);
    add_rows(&svc, 900);
    drop(svc);
    cfg.diamond.max_events = 1800 - pages::ROWS;
    cfg.asset.prune_through = 17;
    let svc = open_cache(&dir, cfg, opts);
    assert_eq!(svc.0.read().unwrap().height, 900);
    assert_eq!(view(&svc, true)["data"]["total"], 1800 - pages::ROWS);
    assert_eq!(view(&svc, false)["data"]["total"], 883);
    drop(svc);
    let svc = open_cache(&dir, cfg, opts);
    assert_eq!(view(&svc, true)["data"]["total"], 1800 - pages::ROWS);
    drop(svc);
    // Restoring more history than the stored policy requires backfill.
    assert_eq!(
        open_cache(&dir, super::both_histories(), opts)
            .0
            .read()
            .unwrap()
            .height,
        0
    );
}

#[test]
fn excluded_asset_rows_never_prune_diamonds() {
    use base::{
        action::{ResolvedTransfer, TransferAsset},
        types::BlockBuilder,
    };
    use engine::receipts::{self as r, ActionPath, Event, EventData, Features, TxReceipt};
    use field::{AssetAmt, DiamondNameListMax200};
    use mainnet::receipt as m;
    let policy = mainnet::params::address_policy();
    let genesis = mainnet::Mainnet.genesis().unwrap();
    let mut builder = BlockBuilder::new(genesis.block().header);
    builder.set_height(2);
    builder
        .push_transaction(genesis.block().txs[0].clone())
        .unwrap();
    builder.update_mrklroot();
    let block = builder
        .finalize(mainnet::block_hash, policy.context())
        .unwrap();
    for (holders, max_events, through) in [
        (0, 0, 0),
        (100, 0, 0),
        (100, 100, 2),
        (100, 100, 0),
        (100, 10, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = super::both_histories();
        cfg.asset.max_events = max_events;
        cfg.asset.max_bytes = 0;
        cfg.asset.prune_through = through;
        cfg.max_pairs = holders;
        let mut opts = cache();
        // With no event limit both projections are retained, so budget for both.
        if max_events == 0 {
            opts.max_pending_bytes = 65536;
        }
        let svc = open_cache(&dir, cfg, opts);
        let mut x = svc.0.write().unwrap();
        x.height = 1;
        if through == 0 && max_events == 100 {
            x.assets.prune(2);
        }
        x.diamonds.push(
            row(1, 0),
            Box::new([DiamondName::from_readable("XXITVK").unwrap()]),
        );
        let mut events = Vec::new();
        for i in 0..130 {
            let (a, b) = (Address::from([1; 21]), Address::default());
            let (from, to) = if i % 2 == 0 { (a, b) } else { (b, a) };
            let asset = if i < 80 {
                TransferAsset::Diamond(DiamondNameListMax200::from_readable("XXITVK").unwrap())
            } else {
                TransferAsset::Asset(AssetAmt {
                    serial: Fold64::from(1025).unwrap(),
                    amount: Fold64::from(1).unwrap(),
                })
            };
            events.push(Event::new(
                ActionPath::default(),
                EventData::Transfer {
                    transfer: ResolvedTransfer {
                        from,
                        to,
                        asset,
                        action_kind: if i < 80 { 5 } else { 17 },
                    },
                },
            ));
        }
        let record = BlockReceipts {
            block_hash: block.hash(),
            features: Features::from_groups([
                r::TRANSFER,
                r::BURN,
                r::TEX,
                m::DIAMOND_MINT,
                m::INSCRIPTION,
                m::ASSET_CREATE,
            ]),
            transactions: vec![TxReceipt {
                gas_used: 0,
                gas_charged: 0,
                events: events.into(),
            }],
            block_events: vec![],
        };
        x.apply(2, &record, || Ok(block.clone())).unwrap();
        x.height = 2;
        x.maintain().unwrap();
        assert_eq!(x.diamonds.pruned, 0);
        assert_eq!(x.diamonds.rows.len(), 81);
        assert_eq!(x.assets.rows.len(), if max_events == 0 { 50 } else { 0 });
        assert_eq!(x.pairs, 2);
        assert!(x.diamonds.bytes <= cache().max_pending_bytes);
    }
}

#[test]
fn holder_recovery_is_batch_independent_and_isolates_real_limits() {
    use base::corestate::{asset_key, balance_key};
    use field::{AssetAmt, AssetSmelt, Balance, Encode};
    let policy = mainnet::params::address_policy();
    let addr = |i| {
        let mut a = [0; 21];
        a[20] = i;
        Address::from(a)
    };
    let cfg = ObjectConfig {
        max_pairs: 2,
        ..super::both_histories()
    };
    let serial = Fold64::from(1025).unwrap();
    let n = Fold64::from(100).unwrap();
    let meta = AssetSmelt {
        serial,
        supply: n,
        issuer: addr(1),
        decimal: Default::default(),
        ticket: Default::default(),
        name: Default::default(),
    };
    let mut b = Balance::default();
    b.asset_set(AssetAmt { serial, amount: n }).unwrap();
    for live in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let svc = open_cache(&dir, cfg, cache());
        let mut x = svc.0.write().unwrap();
        for i in 1u8..=3 {
            if i > 1 {
                x.touch(1025, addr(i - 1));
            }
            x.touch(1025, addr(i));
            x.height = i as u64;
            x.hash = [i; 32];
            if live || i == 3 {
                let st = MemState::new(policy.context());
                st.put(asset_key(&serial), meta.encode());
                st.put(balance_key(&addr(i)).to_vec(), b.encode());
                x.reconcile(CoreStateRead::wrap(&st), |visit| {
                    assert!(!live);
                    visit(&balance_key(&addr(i)), &b.encode())
                })
                .unwrap();
            }
        }
        assert_eq!(x.distribution(1025)["balance_sum"], "100");
        assert_eq!(x.distribution(1025)["verified"], true);
        assert_eq!(x.pairs, 1);
        // A different serial really does exceed the remaining capacity.
        let other = x.holdings.entry(1026).or_default();
        other.supply = 100;
        other.issuer = Some(addr(7));
        other.balances.insert(addr(8), 50);
        x.pairs += 1;
        x.touch(1026, addr(9));
        x.commit().unwrap();
        drop(x);
        drop(svc);
        let svc = open_cache(&dir, cfg, cache());
        let x = svc.0.read().unwrap();
        assert!(x.limited(1026));
        assert_eq!(x.distribution(1026)["verified"], false);
        assert!(!x.limited(1025));
        assert_eq!(x.distribution(1025)["verified"], true);
        assert_eq!(x.pairs, 2);
    }
}

#[test]
fn receipt_revision_invalidates_only_incompatible_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let open = |revision| {
        let svc = ObjectHistory::persistent(super::both_histories(), dir.path(), cache()).unwrap();
        let mut x = svc.0.write().unwrap();
        x.bind_revision([revision; 16]).unwrap();
        x.restore([7; 32], 999, |h| Ok([h as u8; 32])).unwrap();
        drop(x);
        svc
    };
    let svc = open(1);
    add_rows(&svc, 300);
    drop(svc);
    let svc = open(1);
    assert_eq!(svc.0.read().unwrap().height, 300);
    drop(svc);
    let svc = open(2);
    assert_eq!(svc.0.read().unwrap().height, 0);
    add_rows(&svc, 300);
    let mut x = svc.0.write().unwrap();
    x.diamonds.temporary = 50;
    x.bind_revision([3; 16]).unwrap();
    assert_eq!(x.height, 0);
    assert_eq!(x.diamonds.temporary, 50);
    assert!(x.diamonds.segments.is_empty());
    assert!(x.assets.rows.is_empty());
}

#[test]
fn active_address_ceiling_is_independent_of_candidate_limit() {
    let dir = tempfile::tempdir().unwrap();
    let svc = open_cache(&dir, super::both_histories(), CacheConfig::default());
    for end in [4096, 4097] {
        let mut x = svc.0.write().unwrap();
        for h in x.height + 1..=end {
            let mut r = row(h, 0);
            let mut a = [0u8; 21];
            a[13..].copy_from_slice(&h.to_be_bytes());
            r.from = Some(Address::from(a));
            r.to = None;
            x.assets.push(r, Box::new([1025]));
            x.height = h;
            x.maintain().unwrap();
        }
        drop(x);
        let data = svc
            .query("asset/analysis", &[("serial".into(), "1025".into())])
            .data
            .unwrap();
        assert_eq!(data["candidate_limit"], false);
        if end == 4096 {
            assert_eq!(data["active_addresses"], 4096);
            assert!(data.get("active_address_limit").is_none());
        } else {
            assert!(data["active_addresses"].is_null());
            assert_eq!(data["active_address_limit"], true);
        }
    }
}

#[test]
fn catchup_checkpoint_bounds_survive_interrupted_tail() {
    let dir = tempfile::tempdir().unwrap();
    let svc = open_cache(&dir, super::both_histories(), cache());
    add_rows(&svc, 20);
    let saved = view(&svc, true);
    {
        let mut x = svc.0.write().unwrap();
        assert!(!x.catchup_due());
        x.height += 4095;
        assert!(!x.catchup_due());
        x.height += 1;
        assert!(x.catchup_due());
    }
    drop(svc);
    let restart = open_cache(&dir, super::both_histories(), cache());
    assert_eq!(view(&restart, true), saved);
    assert_eq!(restart.0.read().unwrap().height, 20);
}
