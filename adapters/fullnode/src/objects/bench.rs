//! Release-only acceptance harness. Restart mode does not open the chain export.
use super::*;
use base::state::MemState;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::PathBuf,
    time::Instant,
};
pub(super) fn memory(label: &str) {
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        println!(
            "{label} {}",
            s.lines()
                .filter(|l| l.starts_with("VmRSS")
                    || l.starts_with("VmHWM")
                    || l.starts_with("RssAnon"))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
}
fn frame(f: &mut impl Read) -> Vec<u8> {
    let mut n = [0; 4];
    f.read_exact(&mut n).unwrap();
    let mut v = vec![0; u32::from_be_bytes(n) as usize];
    f.read_exact(&mut v).unwrap();
    v
}
#[test]
#[ignore = "requires HASCAN_OBJECT_DIR and HASCAN_REPLAY_DIR for the first run"]
fn paged_mainnet() {
    use engine::receipts::BlockReceipts;
    use mainnet::BlockRef;
    let path = PathBuf::from(std::env::var_os("HASCAN_OBJECT_DIR").unwrap());
    let sample = std::env::var_os("HASCAN_OBJECT_BASELINE");
    let mut cfg = CacheConfig::default();
    if let Ok(n) = std::env::var("HASCAN_TEST_DISK") {
        cfg.max_disk_bytes = n.parse().unwrap()
    }
    memory("before");
    let start = Instant::now();
    let mut svc = ObjectHistory::persistent(super::both_histories(), &path, cfg).unwrap();
    let mut x = svc.0.write().unwrap();
    let tip = 812542;
    let hex = "000000000035ece21a150b3389e0401f2af4439cfb0df3372df72f87de7a5a45";
    let anchor = std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap());
    x.restore([0; 32], tip, |h| {
        assert_eq!(h, tip);
        Ok(anchor)
    })
    .unwrap();
    if x.height == 0 {
        let dir = PathBuf::from(
            std::env::var_os("HASCAN_REPLAY_DIR").expect("expected existing cache on restart"),
        );
        let open = |name: &str| BufReader::new(File::open(dir.join(name)).unwrap());
        let (mut blocks, mut receipts) = (open("chain.bin"), open("strict.receipts"));
        let policy = mainnet::params::address_policy();
        let mut loaded = 0;
        let split = std::env::var_os("HASCAN_OBJECT_SPLIT").is_some();
        let mut resume = None;
        for h in 1..=tip {
            let mut hash = [0; 32];
            blocks.read_exact(&mut hash).unwrap();
            let bytes = frame(&mut blocks);
            let r = BlockReceipts::decode(&frame(&mut receipts)).unwrap();
            assert_eq!(&hash, r.block_hash.as_array());
            x.apply(h, &r, || {
                loaded += 1;
                BlockRef::decode_exact(&bytes, mainnet::block_hash, policy.context())
            })
            .unwrap();
            x.height = h;
            x.hash = hash;
            if h == tip {
                x.tip_time = Some(
                    BlockRef::decode_exact(&bytes, mainnet::block_hash, policy.context())
                        .unwrap()
                        .block()
                        .header
                        .timestamp
                        .value(),
                )
            }
            x.maintain().unwrap_or_else(|e| panic!("{h}: {e}"));
            if split && h == tip - 100 {
                x.commit().unwrap();
                drop(x);
                drop(svc);
                let t = Instant::now();
                svc = ObjectHistory::persistent(super::both_histories(), &path, cfg).unwrap();
                x = svc.0.write().unwrap();
                x.restore([0; 32], tip, |saved| {
                    assert_eq!(saved, h);
                    Ok(hash)
                })
                .unwrap();
                assert_eq!(x.height, h);
                println!("resume height={h} reload={:?}", t.elapsed());
                resume = Some(Instant::now());
            }
        }
        if let Some(t) = resume {
            println!(
                "incremental 100 receipts before state check {:?}",
                t.elapsed()
            );
        }
        assert_eq!(x.hash, anchor);
        println!("scan {:?} blocks={loaded}", start.elapsed());
        memory("after scan before state fixture");
        let snapshot = MemState::new(policy.context());
        let mut f = open("strict.812542.bin");
        while !f.fill_buf().unwrap().is_empty() {
            let k = frame(&mut f);
            let v = frame(&mut f);
            if matches!(k[0], 11 | 17) {
                snapshot.put(k, v);
            }
        }
        x.reconcile(CoreStateRead::wrap(&snapshot), |_| {
            panic!("unexpected holder overflow")
        })
        .unwrap();
        x.commit().unwrap();
        println!("build including fixture and sync {:?}", start.elapsed());
    } else {
        println!("restart {:?} old receipts=0", start.elapsed());
        memory("after restore");
    }
    let d = x.disk.as_ref().unwrap();
    for segments in [&x.diamonds.segments, &x.assets.segments] {
        println!(
            "event_bytes={} postings_bytes={}",
            segments
                .iter()
                .flat_map(|s| s.events.iter())
                .map(|p| p.packed as u64)
                .sum::<u64>(),
            segments
                .iter()
                .flat_map(|s| s.posts.iter())
                .map(|p| p.packed as u64)
                .sum::<u64>()
        );
    }
    let directory = std::fs::read_dir(path.join("objects-v3"))
        .unwrap()
        .map(|v| v.unwrap().metadata().unwrap().len())
        .sum::<u64>();
    let dia = x
        .diamonds
        .stats(Some(&d.reader), x.diamonds.pruned)
        .unwrap();
    let asset = x.assets.stats(Some(&d.reader), x.assets.pruned).unwrap();
    println!(
        "files={directory} peak_charged={} dir_bytes={} pending={} d={} cut={} a={} cut={} pairs={}",
        d.peak,
        x.diamonds
            .segments
            .iter()
            .chain(&x.assets.segments)
            .map(|s| s.pages() * size_of::<pages::Page>())
            .sum::<usize>(),
        x.diamonds.bytes + x.assets.bytes,
        dia.count,
        x.diamonds.pruned,
        asset.count,
        x.assets.pruned,
        x.pairs
    );
    assert!(directory <= cfg.max_disk_bytes as u64 && d.peak <= cfg.max_disk_bytes);
    assert_eq!(x.pairs, 237);
    if cfg.max_disk_bytes >= 16 << 20 {
        assert_eq!(dia.count, 194383);
        assert_eq!(asset.count, 6972);
        assert_eq!(dia.bytes, 37922204);
        assert_eq!(asset.bytes, 976080);
    }
    drop(x);
    let mut got = Vec::new();
    for (route, key, val) in [
        ("diamond/history", "name", "XXITVK"),
        ("asset/analysis", "serial", "1025"),
    ] {
        let mut args = vec![(key.to_string(), val.to_string())];
        let mut us = Vec::new();
        for _ in 0..501 {
            let t = Instant::now();
            let reply = svc.query(route, &args);
            assert!(reply.ok);
            std::hint::black_box(serde_json::to_vec(&reply).unwrap());
            us.push(t.elapsed().as_micros());
        }
        let cold = us.remove(0);
        us.sort_unstable();
        println!(
            "{route} first={cold}us p50={}us p95={}us p99={}us",
            us[249], us[474], us[494]
        );
        if key == "name" {
            args.push(("limit".into(), "100".into()));
        }
        got.push(svc.query(route, &args));
    }
    if let Some(file) = sample {
        let expected: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&got).unwrap(), expected);
    }
    memory("after queries");
    let keys = {
        let x = svc.0.read().unwrap();
        x.diamonds
            .segments
            .iter()
            .flat_map(|s| s.posts.iter())
            .map(|p| DiamondName::key(p.first).unwrap().to_readable())
            .collect::<Vec<_>>()
    };
    let mut us = Vec::new();
    let mut hits = 0;
    for name in keys.iter().step_by(3).take(400) {
        let t = Instant::now();
        let q = svc.query("diamond/history", &[("name".into(), name.clone())]);
        assert!(q.ok);
        std::hint::black_box(serde_json::to_vec(&q).unwrap());
        hits += usize::from(q.data.unwrap()["total"].as_u64().unwrap() > 0);
        us.push(t.elapsed().as_micros());
    }
    us.sort_unstable();
    if !us.is_empty() {
        println!(
            "mixed HACD n={} hits={hits} p50={}us p95={}us p99={}us",
            us.len(),
            us[us.len() / 2],
            us[us.len() * 95 / 100],
            us[us.len() * 99 / 100]
        );
    }
    memory("after mixed workload");

    let x = svc.0.read().unwrap();
    let used = x.disk.as_ref().unwrap().reader.cache.lock().unwrap().used;
    println!("cache_charged={used}");
    assert!(used <= cfg.max_cache_bytes);
}

// Optional exhaustive comparison during construction. Kept out of timing runs.
pub(super) fn audit<K: Key>(h: &History<K>, s: &pages::Segment, data: &[u8]) {
    if std::env::var_os("HASCAN_OBJECT_AUDIT").is_none() {
        return;
    }
    let page = |p: &pages::Page| {
        let i = p.offset as usize;
        codec::unpack(&data[i..i + p.packed as usize], p.raw as usize).unwrap()
    };
    let mut refs = Vec::new();
    let mut offset = 0;
    for p in &s.events {
        for e in codec::decode::<K>(&page(p), false).unwrap() {
            let (r, k) = &h.rows[offset];
            assert_eq!(r, &e.row);
            assert_eq!(e.count, k.len());
            if r.kind == Kind::Move {
                assert!(k.as_ref() == e.keys.as_slice())
            }
            for key in k.iter() {
                refs.push((key.code(), offset))
            }
            offset += 1;
        }
    }
    assert_eq!(offset, h.rows.len());
    refs.sort_unstable();
    assert_eq!(s.posts.len(), refs.len().div_ceil(pages::REFS));
    for (chunk, p) in refs.chunks(pages::REFS).zip(&s.posts) {
        let raw = page(p);
        for group in chunk.chunk_by(|a, b| a.0 == b.0) {
            let got = pages::find(&raw, group[0].0).unwrap();
            assert!(got.iter().copied().eq(group.iter().map(|v| v.1)));
        }
    }
    println!("verified {} rows {} references", offset, refs.len());
}
