use std::{net::SocketAddr, path::PathBuf};

const HELP: &str = "Usage: hascan-query serve --db FILE [--bind 127.0.0.1:18082] [--readers 8]";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let Some(command) = args.next() else {
        return Err(HELP.into());
    };
    if command == "--help" || command == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    if command != "serve" {
        return Err(HELP.into());
    }
    let mut path = None;
    let mut bind: SocketAddr = "127.0.0.1:18082".parse()?;
    let mut readers = 8usize;
    while let Some(key) = args.next() {
        let key = key.to_str().ok_or("invalid argument")?;
        if key == "--help" || key == "-h" {
            println!("{HELP}");
            return Ok(());
        }
        let value = args
            .next()
            .ok_or_else(|| format!("{key} requires a value"))?;
        match key {
            "--db" => path = Some(PathBuf::from(value)),
            "--bind" => bind = value.to_str().ok_or("invalid --bind")?.parse()?,
            "--readers" => readers = value.to_str().ok_or("invalid --readers")?.parse()?,
            _ => return Err(format!("unknown option {key}\n{HELP}").into()),
        }
    }
    if !bind.ip().is_loopback() {
        return Err("bind must be a loopback address".into());
    }
    if !(1..=32).contains(&readers) {
        return Err("readers must be between 1 and 32".into());
    }
    let runtime = runtime_tokio::owned(tokio::runtime::Runtime::new()?);
    let router =
        hascan::server::router(path.ok_or("--db is required")?, readers, runtime.clone())?;
    let listener = runtime.block_on(runtime.bind(bind))?;
    println!(
        "Hascan query API listening on http://{}",
        listener.local_addr()?
    );
    runtime.block_on(hascan::server::serve_loopback(
        listener,
        router,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    ))?;
    Ok(())
}
