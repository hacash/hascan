//! Read-only HTTP serving for the durable scan index and optional live receipts.

use crate::storage::receipts::{self, ReceiptSource};
use crate::{QueryReply, QueryStore, StorageError};
use http1::{Body, Method, Request, Response, StatusCode, header};
use runtime::{Runtime, Semaphore, TcpListener};
use std::{
    future::Future,
    io,
    path::Path,
    sync::{Arc, Mutex},
};

type ObjectQuery = dyn Fn(&str, &[(String, String)]) -> QueryReply + Send + Sync;

struct Readers {
    available: Mutex<Vec<QueryStore>>,
    slots: Semaphore,
}

#[derive(Clone)]
pub struct Router {
    runtime: Runtime,
    readers: Arc<Readers>,
    receipts: Option<Arc<dyn ReceiptSource>>,
    receipt_slots: Semaphore,
    object_slots: Semaphore,
    objects: Option<Arc<ObjectQuery>>,
    snapshot: Option<Arc<dyn Fn() -> Response + Send + Sync>>,
}

/// Opens a fixed number of read-only connections. The router may share an
/// index with a running scanner. No request holds a write transaction.
///
/// ```compile_fail,E0061
/// hascan::server::router("index.sqlite", 8);
/// ```
pub fn router(
    path: impl AsRef<Path>,
    readers: usize,
    runtime: Runtime,
) -> Result<Router, StorageError> {
    let size = readers.clamp(1, 32);
    let available = (0..size)
        .map(|_| QueryStore::open(path.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    let readers = Arc::new(Readers {
        available: Mutex::new(available),
        slots: Semaphore::new(size),
    });
    Ok(Router {
        runtime,
        readers,
        receipts: None,
        receipt_slots: Semaphore::new(16),
        object_slots: Semaphore::new(4),
        objects: None,
        snapshot: None,
    })
}

/// Runs a query router on an exclusively loopback listener until shutdown.
pub async fn serve_loopback(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send,
) -> io::Result<()> {
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "query listener must be loopback",
        ));
    }
    http1::serve(
        app.runtime.clone(),
        listener,
        move |request| {
            let app = app.clone();
            Box::pin(async move { app.dispatch(request).await })
        },
        shutdown,
    )
    .await
}

impl Router {
    /// Node-backed receipt reads run off the async runtime and do not take
    /// connections or slots from the declaration index.
    pub fn with_receipts(mut self, source: impl ReceiptSource + 'static) -> Self {
        self.receipts = Some(Arc::new(source));
        self
    }

    pub fn with_objects(
        mut self,
        query: impl Fn(&str, &[(String, String)]) -> QueryReply + Send + Sync + 'static,
    ) -> Self {
        self.objects = Some(Arc::new(query));
        self
    }

    /// Attach a blocking snapshot operation only for a full node with an indexer.
    pub fn with_snapshot(mut self, save: impl Fn() -> Response + Send + Sync + 'static) -> Self {
        self.snapshot = Some(Arc::new(save));
        self
    }

    pub async fn dispatch(&self, request: Request) -> Response {
        let path = request.uri().path();
        if path == "/v1/hascan/prune" && self.objects.is_some() {
            if request.method() != Method::POST {
                return method_not_allowed("POST");
            }
            if request
                .headers()
                .get("x-hascan-confirm")
                .is_none_or(|h| h != "prune")
            {
                return respond(QueryReply::error(
                    "bad_request",
                    "expected X-Hascan-Confirm: prune",
                    None,
                ));
            }
            return self
                .query("prune".into(), request.uri().query().unwrap_or_default())
                .await;
        }
        if path == "/v1/hascan/snapshot"
            && let Some(save) = &self.snapshot
        {
            if request.method() != Method::POST {
                return method_not_allowed("POST");
            }
            let save = save.clone();
            return self
                .runtime
                .spawn_blocking(move || save())
                .await
                .unwrap_or_else(|_| {
                    let mut response =
                        Response::new(Body::from_static(br#"{"error":"snapshot_failed"}"#));
                    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                    response.headers_mut().insert(
                        header::CONTENT_TYPE,
                        http1::header::HeaderValue::from_static("application/json"),
                    );
                    response
                });
        }
        let route = path
            .strip_prefix("/v1/query/")
            .filter(|route| !route.is_empty());
        if path != "/v1/status" && route.is_none() {
            return respond(QueryReply::error("not_found", "unknown API route", None));
        }
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return method_not_allowed("GET,HEAD");
        }
        match route {
            Some(route) => {
                let Ok(route) = percent_encoding::percent_decode_str(route).decode_utf8() else {
                    let mut response = Response::new(Body::new());
                    *response.status_mut() = StatusCode::BAD_REQUEST;
                    return response;
                };
                if route == "prune" {
                    return respond(QueryReply::error("not_found", "unknown query", None));
                }
                self.query(
                    route.into_owned(),
                    request.uri().query().unwrap_or_default(),
                )
                .await
            }
            None => self.execute("status".into(), vec![]).await,
        }
    }

    async fn query(&self, route: String, raw: &str) -> Response {
        if raw.len() > 16 * 1024 {
            return respond(QueryReply::error(
                "bad_request",
                "query parameters too large",
                None,
            ));
        }
        let params = url::form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .take(201)
            .collect::<Vec<_>>();
        if params.len() > 200 {
            return respond(QueryReply::error(
                "bad_request",
                "too many query parameters",
                None,
            ));
        }
        self.execute(route, params).await
    }

    async fn execute(&self, route: String, params: Vec<(String, String)>) -> Response {
        if matches!(
            route.as_str(),
            "diamond/history" | "asset/analysis" | "prune"
        ) && let Some(objects) = self.objects.clone()
        {
            let Some(permit) = self.object_slots.try_acquire(1) else {
                return respond(QueryReply::error("busy", "object readers are busy", None));
            };
            return respond(
                self.runtime
                    .spawn_blocking(move || {
                        let _permit = permit;
                        objects(&route, &params)
                    })
                    .await
                    .unwrap_or_else(|_| {
                        QueryReply::error("storage_error", "object query failed", None)
                    }),
            );
        }
        if receipts::is_route(&route) {
            let Some(permit) = self.receipt_slots.try_acquire(1) else {
                return respond(QueryReply::error("busy", "receipt readers are busy", None));
            };
            let source = self.receipts.clone();
            let result = self
                .runtime
                .spawn_blocking(move || {
                    let _permit = permit;
                    receipts::reply(source.as_deref(), &route, &params)
                })
                .await;
            return match result {
                Ok(Ok(reply)) => respond(reply),
                _ => respond(QueryReply::error(
                    "storage_error",
                    "receipt query failed",
                    None,
                )),
            };
        }
        let readers = self.readers.clone();
        let Some(permit) = readers.slots.try_acquire(1) else {
            return respond(QueryReply::error("busy", "query readers are busy", None));
        };
        let result = self
            .runtime
            .spawn_blocking(move || {
                let _permit = permit;
                let reader = readers.available.lock().ok()?.pop()?;
                let result = reader.query(&route, &params);
                readers.available.lock().ok()?.push(reader);
                Some(result)
            })
            .await;
        match result {
            Ok(Some(Ok(reply))) => respond(reply),
            _ => respond(QueryReply::error(
                "storage_error",
                "index query failed",
                None,
            )),
        }
    }
}

fn method_not_allowed(allow: &'static str) -> Response {
    let mut response = Response::new(Body::new());
    *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    response
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static(allow));
    response
}

fn respond(reply: QueryReply) -> Response {
    let mut response = Response::new(Body::from(serde_json::to_vec(&reply).expect("query JSON")));
    *response.status_mut() =
        StatusCode::from_u16(reply.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}
