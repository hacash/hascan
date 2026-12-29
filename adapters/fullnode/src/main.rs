use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use http1::{Body, Response, StatusCode};
use serde_json::{Value, json};

use hascan_fullnode::{Hascan, SnapshotSettings, manual_snapshot};
use sys::{Ret, ini::Ini};

struct Settings {
    memory: bool,
    enabled: bool,
    data_dir: PathBuf,
    synchronous: String,
    batch: usize,
    stop_at: u64,
    snapshots: SnapshotSettings,
    server: bool,
    address: SocketAddr,
}

fn parse(ini: &mut Ini<'_>, memory: bool) -> Ret<Settings> {
    let mut section = ini.take("hascan");
    let enabled = section.flag("enable", true)?;
    let data_dir = PathBuf::from(section.take("data_dir").unwrap_or("./hacash_scan_data"));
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
    let batch = section.value("scan_batch_blocks", 200usize)?;
    if !(1..=1000).contains(&batch) {
        return Err(section.invalid("scan_batch_blocks"));
    }
    let stop_at = section.value("stop_at_height", 0u64)?;
    let snapshots = SnapshotSettings {
        pause: section.flag("pause", false)?,
        interval: section.value("snapshot_interval", SnapshotSettings::default().interval)?,
        restore: section.value("restore_snapshot", 0u64)?,
    };
    if snapshots.restore != 0 && (!enabled || !snapshots.pause || memory) {
        return Err(sys::errf!(
            "[hascan].restore_snapshot requires enable=true, pause=true and file storage"
        ));
    }
    section.finish()?;

    let mut section = ini.take("hascan_server");
    let server = section.flag("enable", false)?;
    let ip: IpAddr = section.value("listen_ip", IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))?;
    if !ip.is_loopback() {
        return Err(section.invalid("listen_ip"));
    }
    let port = section.value("listen_port", 18082u16)?;
    section.finish()?;
    if server && (!enabled || memory) {
        return Err(sys::errf!(
            "[hascan_server].enable requires [hascan].enable=true and file storage"
        ));
    }
    Ok(Settings {
        memory,
        enabled,
        data_dir,
        synchronous,
        batch,
        stop_at,
        snapshots,
        server,
        address: SocketAddr::new(ip, port),
    })
}

fn print(settings: &Settings) {
    println!(
        "\n[hascan]\nenable = {}\ndata_dir = \"{}\"\nsynchronous = {}\nscan_batch_blocks = {}\nstop_at_height = {}\npause = {}\nsnapshot_interval = {}\nrestore_snapshot = {}",
        settings.enabled,
        settings.data_dir.display(),
        settings.synchronous,
        settings.batch,
        settings.stop_at,
        settings.snapshots.pause,
        settings.snapshots.interval,
        settings.snapshots.restore
    );
    println!(
        "\n[hascan_server]\nenable = {}\nlisten_ip = {}\nlisten_port = {}",
        settings.server,
        settings.address.ip(),
        settings.address.port()
    );
}

fn assemble(mut host: fullnode::FullnodeConfig, settings: Settings) -> Ret<fullnode::Fullnode> {
    // The host's memory mode is supplied separately through the parsed settings.
    let path = settings.data_dir.join("hascan.sqlite3");
    if settings.enabled {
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
        });
    }
    let runtime = fullnode::tokio_host::build(host.runtime_config())?;
    let app = fullnode::tokio_host::with_signals(runtime)?;
    let runtime = app.runtime().clone();
    let mut opened = host.open(app)?;
    if settings.server {
        let reader = opened.node().node.reader().clone();
        opened = opened.with_service(move |shutdown| {
            let queries = hascan::server::router(&path, 4, runtime.clone())
                .map_err(|error| sys::errf!("open hascan query readers: {error}"))?;
            let manual = ManualSnapshot {
                path,
                reader,
                last: Mutex::new(None),
            };
            let router = queries.with_snapshot(move || manual.save());
            let listener = runtime
                .block_on(runtime.bind(settings.address))
                .map_err(|error| sys::errf!("bind hascan server: {error}"))?;
            Ok(async move {
                hascan::server::serve_loopback(listener, router, shutdown.cancelled())
                    .await
                    .map_err(|error| sys::errf!("hascan server: {error}"))
            })
        });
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
                eprintln!("[hascan] manual snapshot: {e}");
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
    fullnode::launch(
        "hascan",
        "hascan.config.ini",
        default_backend,
        parse,
        print,
        assemble,
    )
}
