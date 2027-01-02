use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use http1::{Body, Response, StatusCode};
use serde_json::{Value, json};

use hascan_fullnode::{
    CacheConfig, Hascan, Limits, LiveReceipts, ObjectConfig, ObjectHistory, ReceiptCacheConfig,
    SnapshotSettings, manual_snapshot,
};
use sys::{Ret, ini::Ini};

mod memory;

struct Settings {
    small_machine: bool,
    memory: bool,
    data_dir: PathBuf,
    synchronous: String,
    batch: usize,
    catchup: bool,
    sparse: bool,
    stop_at: u64,
    receipt_cache: ReceiptCacheConfig,
    objects: ObjectConfig,
    object_cache: CacheConfig,
    snapshots: SnapshotSettings,
    server: bool,
    listener: Listener,
}

#[derive(Clone, Copy)]
enum Listener {
    Standalone(SocketAddr),
    Shared,
}

fn configure(host: &mut fullnode::FullnodeConfig, settings: &mut Settings) -> sys::Rerr {
    if settings.server {
        let api = host.server_config();
        match settings.listener {
            Listener::Shared if !api.enable || !api.listen_ip.is_loopback() => {
                return Err(sys::errf!(
                    "[hascan.server].mode=shared requires [server] enabled on a loopback address"
                ));
            }
            Listener::Standalone(addr)
                if api.enable
                    && api.listen_port == addr.port()
                    && (api.listen_ip == addr.ip() || api.listen_ip.is_unspecified()) =>
            {
                return Err(sys::errf!(
                    "HTTP listeners overlap: choose a different [hascan.server].listen_port or mode=shared"
                ));
            }
            _ => {}
        }
    }
    memory::apply(host, settings)
}

fn history_limits(ini: &mut Ini<'_>, name: &'static str, defaults: Limits) -> Ret<Limits> {
    let mut section = ini.take(name);
    let limits = Limits {
        enabled: section.flag("enable")?,
        keep_blocks: section.value("keep_blocks", 0u64)?,
        prune_through: section.value("prune_through", 0u64)?,
        max_events: section.value("max_events", defaults.max_events)?,
        max_bytes: section.value("max_bytes", defaults.max_bytes)?,
    };
    section.finish()?;
    Ok(limits)
}

fn parse(ini: &mut Ini<'_>, memory: bool, features: &engine::receipts::Features) -> Ret<Settings> {
    let mut section = ini.take("hascan");
    let data_dir =
        sys::ini::executable_path(section.take("data_dir").unwrap_or("./hacash_scan_data"))?;
    if data_dir.as_os_str().is_empty() {
        return Err(section.invalid("data_dir"));
    }
    let synchronous = section
        .take("synchronous")
        .unwrap_or("NORMAL")
        .to_ascii_uppercase();
    if !matches!(synchronous.as_str(), "OFF" | "NORMAL" | "FULL" | "EXTRA") {
        return Err(section.invalid("synchronous"));
    }
    let catchup = !section.flag("disable_catchup")?;
    let sparse = !section.flag("catchup_exact_snapshots")?;
    let batch = section.value("scan_batch_blocks", 200usize)?;
    if !(1..=1000).contains(&batch) {
        return Err(section.invalid("scan_batch_blocks"));
    }
    let stop_at = section.value("stop_at_height", 0u64)?;
    let snapshots = SnapshotSettings {
        pause: section.flag("pause")?,
        interval: section.value("snapshot_interval", SnapshotSettings::default().interval)?,
        restore: section.value("restore_snapshot", 0u64)?,
    };
    if snapshots.restore != 0 && (!snapshots.pause || memory) {
        return Err(sys::errf!(
            "[hascan].restore_snapshot requires pause=true and file storage"
        ));
    }
    section.finish()?;

    let mut section = ini.take("hascan.receipt_cache");
    let defaults = ReceiptCacheConfig::default();
    let receipt_cache = ReceiptCacheConfig {
        enable: !section.flag("disable")?,
        max_memory_mb: section.value("max_memory_mb", defaults.max_memory_mb)?,
        max_blocks: section.value("max_blocks", defaults.max_blocks)?,
        ttl_seconds: section.value("ttl_seconds", defaults.ttl_seconds)?,
        max_block_kb: section.value("max_block_kb", defaults.max_block_kb)?,
    };
    section.finish()?;
    let mut section = ini.take("hascan.object_cache");
    let c = CacheConfig::default();
    let object_cache = CacheConfig {
        enable: !section.flag("disable")?,
        max_disk_bytes: section.value("max_disk_bytes", c.max_disk_bytes)?,
        max_cache_bytes: section.value("max_cache_bytes", c.max_cache_bytes)?,
        max_pending_bytes: section.value("max_pending_bytes", c.max_pending_bytes)?,
        checkpoint_interval: section.value("checkpoint_interval", c.checkpoint_interval)?,
        compression_level: section.value("compression_level", c.compression_level)?,
    }
    .validate()?;
    section.finish()?;
    let objects = ObjectConfig {
        max_pairs: {
            let mut section = ini.take("hascan.holders");
            let n = section.value("max_pairs", ObjectConfig::default().max_pairs)?;
            section.finish()?;
            n
        },
        diamond: history_limits(ini, "hascan.diamond_history", Limits::diamond())?,
        asset: history_limits(ini, "hascan.asset_history", Limits::asset())?,
    };
    objects.validate_receipts(features)?;
    let mut section = ini.take("hascan.server");
    let server = section.flag("enable")?;
    let ip: IpAddr = section.value("listen_ip", IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))?;
    if !ip.is_loopback() {
        return Err(section.invalid("listen_ip"));
    }
    let port = section.value("listen_port", 18082u16)?;
    if port == 0 {
        return Err(section.invalid("listen_port"));
    }
    let listener = match section.take("mode").unwrap_or("standalone") {
        "standalone" => Listener::Standalone(SocketAddr::new(ip, port)),
        "shared" => Listener::Shared,
        _ => return Err(section.invalid("mode")),
    };
    section.finish()?;
    if server && memory {
        return Err(sys::errf!("[hascan.server].enable requires file storage"));
    }
    Ok(Settings {
        small_machine: false,
        memory,
        data_dir,
        synchronous,
        batch,
        catchup,
        sparse,
        stop_at,
        receipt_cache,
        objects,
        object_cache,
        snapshots,
        server,
        listener,
    })
}

fn print(settings: &Settings) {
    println!(
        "\n[hascan]\ndata_dir = \"{}\"\nsynchronous = {}\nscan_batch_blocks = {}\ndisable_catchup = {}\ncatchup_exact_snapshots = {}\nstop_at_height = {}\npause = {}\nsnapshot_interval = {}\nrestore_snapshot = {}",
        settings.data_dir.display(),
        settings.synchronous,
        settings.batch,
        !settings.catchup,
        !settings.sparse,
        settings.stop_at,
        settings.snapshots.pause,
        settings.snapshots.interval,
        settings.snapshots.restore
    );
    for (name, c) in [
        ("diamond", settings.objects.diamond),
        ("asset", settings.objects.asset),
    ] {
        println!(
            "\n[hascan.{name}_history]\nenable = {}\nkeep_blocks = {}\nprune_through = {}\nmax_events = {}\nmax_bytes = {}",
            c.enabled, c.keep_blocks, c.prune_through, c.max_events, c.max_bytes
        );
    }
    println!(
        "\n[hascan.holders]\nmax_pairs = {}",
        settings.objects.max_pairs
    );
    let c = settings.object_cache;
    println!(
        "\n[hascan.object_cache]\ndisable = {}\nmax_disk_bytes = {}\nmax_cache_bytes = {}\nmax_pending_bytes = {}\ncheckpoint_interval = {}\ncompression_level = {}",
        !c.enable,
        c.max_disk_bytes,
        c.max_cache_bytes,
        c.max_pending_bytes,
        c.checkpoint_interval,
        c.compression_level
    );
    let cache = settings.receipt_cache;
    println!(
        "\n[hascan.receipt_cache]\ndisable = {}\nmax_memory_mb = {}\nmax_blocks = {}\nttl_seconds = {}\nmax_block_kb = {}",
        !cache.enable, cache.max_memory_mb, cache.max_blocks, cache.ttl_seconds, cache.max_block_kb
    );
    println!("\n[hascan.server]\nenable = {}", settings.server);
    match settings.listener {
        Listener::Standalone(addr) => println!(
            "mode = standalone\nlisten_ip = {}\nlisten_port = {}",
            addr.ip(),
            addr.port()
        ),
        Listener::Shared => println!("mode = shared"),
    }
}

fn assemble(mut host: fullnode::FullnodeConfig, settings: Settings) -> Ret<fullnode::Fullnode> {
    // The host's memory mode is supplied separately through the parsed settings.
    let path = settings.data_dir.join("hascan.sqlite3");
    let objects = if settings.memory {
        ObjectHistory::new(settings.objects)
    } else {
        ObjectHistory::persistent(settings.objects, &settings.data_dir, settings.object_cache)?
    };
    {
        let history = objects.clone();
        let index_path = path.clone();
        host = host.with_indexer(move || {
            if !settings.memory {
                std::fs::create_dir_all(&settings.data_dir)
                    .map_err(|error| sys::errf!("create hascan directory: {error}"))?;
            }
            Hascan::open(
                (!settings.memory).then_some(index_path.as_path()),
                &settings.synchronous,
                settings.batch,
                settings.stop_at,
                settings.snapshots,
            )
            .map(|scan| {
                scan.with_small_machine(settings.small_machine)
                    .with_catchup(settings.catchup, settings.sparse)
                    .with_objects(history.clone())
            })
        });
    }
    let runtime = fullnode::tokio_host::build(host.runtime_config())?;
    let app = fullnode::tokio_host::with_signals(runtime)?;
    let runtime = app.runtime().clone();
    let mut opened = host.open(app)?;
    if settings.server {
        let reader = opened.node().node.reader().clone();
        let queries = hascan::server::router(
            &path,
            if settings.small_machine { 2 } else { 4 },
            runtime.clone(),
        )
        .map_err(|error| sys::errf!("open hascan query readers: {error}"))?;
        let queries =
            queries.with_receipts(LiveReceipts::new(reader.clone(), settings.receipt_cache));
        let manual = ManualSnapshot {
            path,
            reader: reader.clone(),
            last: Mutex::new(None),
        };
        let router = queries
            .with_objects(move |route, params| objects.live_query(&reader, route, params))
            .with_snapshot(move || manual.save());
        opened = match settings.listener {
            Listener::Shared => opened.with_routes(move |routes| {
                routes.mount("/v1/", move |request| {
                    let router = router.clone();
                    async move { router.dispatch(request).await }
                });
            }),
            Listener::Standalone(address) => opened.with_service(move |shutdown| {
                let listener = runtime
                    .block_on(runtime.bind(address))
                    .map_err(|error| sys::errf!("bind hascan server: {error}"))?;
                Ok(async move {
                    hascan::server::serve_loopback(listener, router, shutdown.cancelled())
                        .await
                        .map_err(|error| sys::errf!("hascan server: {error}"))
                })
            }),
        };
    }
    Ok(opened)
}

struct ManualSnapshot {
    path: PathBuf,
    reader: chain::ChainReader<mainnet::MainnetChain>,
    last: Mutex<Option<Instant>>,
}

impl ManualSnapshot {
    fn save(&self) -> Response {
        const COOLDOWN: Duration = Duration::from_secs(8 * 3600);
        let Ok(mut last) = self.last.try_lock() else {
            return snapshot_error(StatusCode::TOO_MANY_REQUESTS, "snapshot_busy");
        };
        if let Some(left) = last.and_then(|t| COOLDOWN.checked_sub(t.elapsed())) {
            return snapshot_response(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error":"snapshot_rate_limit", "retry_after_seconds":left.as_secs()+1}),
            );
        }
        match manual_snapshot(&self.path, &self.reader) {
            Ok(cp) => {
                *last = Some(Instant::now());
                snapshot_response(
                    StatusCode::OK,
                    json!({"height":cp.height, "file":format!("{}.zip",cp.height)}),
                )
            }
            Err(e)
                if e.is("snapshot_empty") || e.is("snapshot_mismatch") || e.is("index_retry") =>
            {
                snapshot_error(StatusCode::CONFLICT, "snapshot_unavailable")
            }
            Err(e) => {
                sys::notice!("[hascan] manual snapshot: {e}");
                snapshot_error(StatusCode::INTERNAL_SERVER_ERROR, "snapshot_failed")
            }
        }
    }
}

fn snapshot_response(status: StatusCode, value: Value) -> Response {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    response
}

fn snapshot_error(status: StatusCode, code: &str) -> Response {
    snapshot_response(status, json!({ "error": code }))
}

fn main() -> ExitCode {
    let default_backend = if cfg!(feature = "redb") && !cfg!(feature = "leveldb") {
        fullnode::Backend::Redb
    } else {
        fullnode::Backend::LevelDb
    };
    memory::init_process();
    fullnode::launch_with_policy(
        "hascan",
        "hascan.config.ini",
        default_backend,
        parse,
        configure,
        print,
        assemble,
    )
}
