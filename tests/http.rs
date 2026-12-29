#![cfg(feature = "http-api")]

use hascan::{Store, server};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

#[test]
fn query_server_on_injected_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.sqlite");
    let _store = Store::open(&path).unwrap();
    let runtime = runtime_async::runtime();
    let router = server::router(&path, 2, runtime.clone()).unwrap();
    let listener = runtime
        .block_on(runtime.bind("127.0.0.1:0".parse().unwrap()))
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = std::sync::mpsc::channel();
    let signal = runtime.spawn_blocking(move || stopped.recv().unwrap());
    let task = runtime.spawn(server::serve_loopback(listener, router, async move {
        signal.await.unwrap();
    }));
    let request = |method: &str, path: &str, code: u16| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut data = String::new();
        stream.read_to_string(&mut data).unwrap();
        assert!(data.starts_with(&format!("HTTP/1.1 {code} ")), "{data}");
        let (header, body) = data.split_once("\r\n\r\n").unwrap();
        if code == 405 {
            assert!(header.contains("allow: GET,HEAD"));
            return;
        }
        assert!(header.contains("cache-control: no-store"));
        assert!(header.contains("content-type: application/json"));
        if method == "HEAD" {
            assert!(body.is_empty());
        } else {
            let result: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(result["ok"], code == 200);
        }
    };
    request("GET", "/v1/status", 200);
    request("HEAD", "/v1/status", 200);
    request("GET", "/v1/query/%73tatus", 200);
    request("POST", "/v1/status", 405);
    request("GET", "/v1/query/unknown", 404);
    request("GET", "/v1/hascan/snapshot", 404);
    request(
        "GET",
        &format!("/v1/query/status?{}", "a=1&".repeat(201)),
        400,
    );
    request(
        "GET",
        &format!("/v1/query/status?x={}", "z".repeat(16385)),
        400,
    );
    stop.send(()).unwrap();
    runtime.block_on(task).unwrap().unwrap();
    std::net::TcpListener::bind(address).unwrap();
}

#[test]
fn rejects_non_loopback_listener() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.sqlite");
    let _store = Store::open(&path).unwrap();
    let runtime = runtime_async::runtime();
    let router = server::router(&path, 1, runtime.clone()).unwrap();
    let listener = runtime
        .block_on(runtime.bind("0.0.0.0:0".parse().unwrap()))
        .unwrap();
    let error = runtime
        .block_on(server::serve_loopback(
            listener,
            router,
            std::future::pending(),
        ))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}
