//! Local HTTP server: dashboard, JSON API, live event stream and site gateway.
//!
//! Two ports are opened, both on loopback only.  The dashboard and API live on
//! one; hosted sites are served from the other, so a hosted page is a
//! different web origin and cannot read or drive the API.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures::stream::{self, Stream};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::TryRecvError;

use crate::bench;
use crate::error::{Error, Result};
use crate::network::Conditions;
use crate::sim::Simulation;
use crate::sites;

const DASHBOARD: &str = include_str!("../../pipernet/web/index.html");
const MAX_BODY: usize = 32 << 20;

type Sim = State<Arc<Simulation>>;
type Params = Query<HashMap<String, String>>;

/// Teach axum how to turn our error type into an HTTP response.
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Forbidden(_) => StatusCode::FORBIDDEN,
            Error::Bad(_) => StatusCode::BAD_REQUEST,
            Error::Unreachable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Error::Crypto(_) => StatusCode::UNPROCESSABLE_ENTITY,
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

/// Percent-encode everything except unreserved URL characters.
pub fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T> {
    let body: &[u8] = if body.is_empty() { b"{}" } else { body };
    serde_json::from_slice(body).map_err(|_| Error::Bad("body is not valid JSON, or has the wrong shape".into()))
}

/// Runs before every handler: only accept requests addressed to loopback,
/// and no cross-site writes.
async fn guard(req: Request, next: Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
    let hostname = host.rsplit_once(':').map_or(host.as_str(), |(name, _port)| name);
    if !["127.0.0.1", "localhost", "[::1]"].contains(&hostname) {
        return Error::Forbidden("this server only answers on localhost".into()).into_response();
    }
    if req.method() != Method::GET {
        if let Some(origin) = req.headers().get(header::ORIGIN) {
            if origin.to_str().ok() != Some(format!("http://{host}").as_str()) {
                return Error::Forbidden("cross-origin requests are not allowed".into()).into_response();
            }
        }
    }
    let mut resp = next.run(req).await;
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp
}

pub struct Server {
    pub port: u16,
    pub gateway_port: u16,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Server {
    /// Port 0 asks the operating system for any free port (used by the tests).
    pub async fn start(sim: Arc<Simulation>, port: u16, gateway_port: u16) -> std::io::Result<Server> {
        let not_found = || async { Error::NotFound("no such route".into()) };
        let api = Router::new()
            .route("/", get(|| async { Html(DASHBOARD) }))
            .route("/api/state", get(|State(sim): Sim| async move { Json(sim.snapshot()) }))
            .route("/api/log", get(|State(sim): Sim| async move { Json(json!(*sim.net.log.lock().unwrap())) }))
            .route("/api/events", get(events))
            .route("/api/messages", get(|State(sim): Sim| async move { Json(sim.messages()) }).post(send_message))
            .route("/api/nodes", post(add_node))
            .route("/api/nodes/:name", get(node_detail))
            .route("/api/nodes/:name/:action", post(node_power))
            .route("/api/files", post(put_file))
            .route("/api/files/:id/download", get(download))
            .route("/api/files/:id/link", get(file_link))
            .route("/api/get", post(get_by_link))
            .route("/api/sites", post(publish))
            .route("/api/resolve", get(resolve))
            .route("/api/samples", get(samples))
            .route("/api/bench", post(run_bench))
            .route("/api/config", post(config))
            .route("/site/*rest", get(to_gateway))
            .fallback(not_found)
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .layer(middleware::from_fn(guard))
            .with_state(sim.clone());
        let gate = Router::new()
            .route("/site/*rest", get(gateway))
            .fallback(not_found)
            .layer(middleware::from_fn(guard))
            .with_state(sim.clone());

        let api_listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let gate_listener = TcpListener::bind(("127.0.0.1", gateway_port)).await?;
        let (port, gateway_port) = (api_listener.local_addr()?.port(), gate_listener.local_addr()?.port());
        sim.gateway_port.store(gateway_port, Ordering::Relaxed);
        let serve = |listener, app| tokio::spawn(async move { axum::serve(listener, app).await.expect("server crashed") });
        Ok(Server { port, gateway_port, tasks: vec![serve(api_listener, api), serve(gate_listener, gate)] })
    }

    pub fn stop(&self) {
        self.tasks.iter().for_each(|t| t.abort());
    }
}

// ------------------------------------------------------------------ handlers

/// Server-sent events: batched network events ten times a second, plus a full
/// state snapshot once a second.
async fn events(State(sim): Sim) -> Sse<impl Stream<Item = std::result::Result<SseEvent, Infallible>>> {
    let rx = sim.net.events.subscribe();
    // `unfold` builds a stream from a state and an async step function.
    Sse::new(stream::unfold((rx, sim, 0u64), |(mut rx, sim, tick)| async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (mut batch, mut rpcs) = (Vec::new(), 0);
        loop {
            match rx.try_recv() {
                Ok(ev) => {
                    if ev["t"] == "rpc" {
                        rpcs += 1;
                        if rpcs > 120 {
                            continue; // drawing more than this per frame is just noise
                        }
                    }
                    batch.push(ev);
                }
                Err(TryRecvError::Lagged(_)) => continue, // we fell behind; skip what was dropped
                Err(_) => break,
            }
        }
        let mut msg = json!({"events": batch, "rpcs": rpcs});
        if tick % 10 == 0 {
            msg["state"] = sim.snapshot();
        }
        Some((Ok(SseEvent::default().data(msg.to_string())), (rx, sim, tick + 1)))
    }))
}

#[derive(Deserialize)]
struct SendBody {
    #[serde(default)]
    from: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    text: String,
}

async fn send_message(State(sim): Sim, body: Bytes) -> Result<Response> {
    let p: SendBody = parse(&body)?;
    let text = p.text.trim();
    if text.is_empty() || text.len() > 2000 {
        return Err(Error::Bad("message text must be 1-2000 characters".into()));
    }
    Ok(Json(sim.send(&p.from, &p.to, text).await?).into_response())
}

async fn add_node(State(sim): Sim, body: Bytes) -> Result<Response> {
    let p: Value = parse(&body)?;
    if sim.nodes().len() >= 80 {
        return Err(Error::Bad("the simulation is capped at 80 nodes".into()));
    }
    let node = sim.add_node(p["kind"].as_str()).await?;
    Ok(Json(json!({ "name": node.name })).into_response())
}

async fn node_detail(State(sim): Sim, Path(name): Path<String>) -> Result<Response> {
    let n = sim.node(&name)?;
    let st = n.state.lock().unwrap();
    let mut peers: Vec<String> = st.table.all().into_iter().map(|c| c.name).collect();
    peers.sort();
    let tail = |len: usize| len.saturating_sub(50);
    Ok(Json(json!({
        "name": n.name, "kind": n.kind, "id": n.id.hex(), "online": n.is_online(), "peers": peers,
        "blocks": st.blocks.len(), "bytes": st.stored_bytes(),
        "inbox": st.inbox[tail(st.inbox.len())..], "sent": st.sent[tail(st.sent.len())..],
    }))
    .into_response())
}

async fn node_power(State(sim): Sim, Path((name, action)): Path<(String, String)>) -> Result<Response> {
    match action.as_str() {
        "kill" => sim.kill(&name)?,
        "revive" => sim.revive(&name).await?,
        _ => return Err(Error::NotFound("unknown action".into())),
    }
    Ok(Json(json!({"name": name, "online": sim.node(&name)?.is_online()})).into_response())
}

async fn put_file(State(sim): Sim, Query(q): Params, body: Bytes) -> Result<Response> {
    let name = q.get("name").map(|n| n.trim()).filter(|n| !n.is_empty()).unwrap_or("untitled");
    let name: String = name.chars().take(200).collect();
    let e = sim.put_file(&name, &body, q.get("via").map(String::as_str)).await?;
    Ok(Json(json!({"id": e.id, "link": e.info.link, "name": e.info.name, "size": e.info.size,
                   "stored": e.info.stored, "via": e.via, "chunks": e.info.blocks.len() - 1}))
    .into_response())
}

fn send_file(name: &str, data: Vec<u8>) -> Response {
    let leaf = name.rsplit('/').next().unwrap_or(name);
    let safe: String = leaf.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    let disposition = format!("attachment; filename=\"{safe}\"; filename*=UTF-8''{}", url_encode(leaf));
    (
        [
            (header::CONTENT_TYPE.as_str(), "application/octet-stream".to_string()),
            (header::CONTENT_DISPOSITION.as_str(), disposition),
            ("x-piper-name", url_encode(name)),
        ],
        data,
    )
        .into_response()
}

async fn download(State(sim): Sim, Path(id): Path<String>, Query(q): Params) -> Result<Response> {
    let id: u64 = id.parse().map_err(|_| Error::NotFound("no such file".into()))?;
    let (manifest, data) = sim.get_file(&sim.file(id)?.info.link, q.get("via").map(String::as_str)).await?;
    Ok(send_file(&manifest.name, data))
}

async fn file_link(State(sim): Sim, Path(id): Path<String>) -> Result<Response> {
    let id: u64 = id.parse().map_err(|_| Error::NotFound("no such file".into()))?;
    Ok(Json(json!({ "link": sim.file(id)?.info.link })).into_response())
}

async fn get_by_link(State(sim): Sim, body: Bytes) -> Result<Response> {
    let p: Value = parse(&body)?;
    let (manifest, data) = sim.get_file(p["link"].as_str().unwrap_or(""), p["via"].as_str()).await?;
    Ok(send_file(&manifest.name, data))
}

async fn publish(State(sim): Sim, Query(q): Params, body: Bytes) -> Result<Response> {
    #[derive(Deserialize)]
    struct Body {
        files: BTreeMap<String, String>, // path -> base64
    }
    let p: Body = parse(&body).map_err(|_| Error::Bad("expected {'files': {path: base64}}".into()))?;
    let mut content = BTreeMap::new();
    for (path, b64) in p.files {
        let data = STANDARD.decode(b64).map_err(|_| Error::Bad("file contents must be base64".into()))?;
        content.insert(path, data);
    }
    let name = q.get("name").map_or("", String::as_str);
    let e = sim.publish(name, &content, q.get("via").map(String::as_str)).await?;
    Ok(Json(json!({"name": e.info.name, "link": e.info.link, "files": e.info.files, "size": e.info.size,
                   "stored": e.info.stored, "via": e.via}))
    .into_response())
}

async fn resolve(State(sim): Sim, Query(q): Params) -> Result<Response> {
    let name = q.get("name").map_or("", String::as_str);
    let node = sim.pick(q.get("via").map(String::as_str))?;
    Ok(Json(json!({"name": name, "link": sites::resolve(&node, name).await?})).into_response())
}

async fn samples() -> Json<Value> {
    Json(bench::SAMPLES.iter().map(|(id, label)| json!({"id": id, "label": label})).collect())
}

async fn run_bench(Query(q): Params, body: Bytes) -> Result<Response> {
    let (data, label, truncated) = match q.get("sample") {
        Some(id) => {
            let (data, label) = bench::sample(id, 64 * 1024).ok_or_else(|| Error::NotFound(format!("no sample named '{id}'")))?;
            (data, label.to_string(), false)
        }
        None => {
            let label = q.get("name").cloned().unwrap_or_else(|| "upload".into());
            (body[..body.len().min(bench::BENCH_LIMIT)].to_vec(), label, body.len() > bench::BENCH_LIMIT)
        }
    };
    if data.is_empty() {
        return Err(Error::Bad("nothing to benchmark".into()));
    }
    // Compression is CPU work: run it on a thread meant for blocking jobs so
    // the async workers stay free to serve other requests.
    let size = data.len();
    let rows = tokio::task::spawn_blocking(move || bench::run(&data)).await.expect("benchmark panicked");
    Ok(Json(json!({"label": label, "size": size, "truncated": truncated, "rows": rows})).into_response())
}

async fn config(State(sim): Sim, body: Bytes) -> Result<Response> {
    #[derive(Deserialize)]
    struct Body {
        latency_ms: Option<(u64, u64)>,
        loss: Option<f64>,
    }
    let p: Body = parse(&body)?;
    let mut cond: Conditions = *sim.net.conditions.lock().unwrap();
    if let Some((lo, hi)) = p.latency_ms {
        if lo > hi || hi > 2000 {
            return Err(Error::Bad("latency must satisfy 0 <= low <= high <= 2000".into()));
        }
        (cond.lat_lo, cond.lat_hi) = (lo, hi);
    }
    if let Some(loss) = p.loss {
        if !(0.0..=0.5).contains(&loss) {
            return Err(Error::Bad("loss must be between 0 and 0.5".into()));
        }
        cond.loss = loss;
    }
    *sim.net.conditions.lock().unwrap() = cond;
    Ok(Json(json!({"latency_ms": [cond.lat_lo, cond.lat_hi], "loss": cond.loss})).into_response())
}

/// Split "name/some/path" into a valid site name and the rest (None when there is no slash).
fn split_site(rest: &str) -> Result<(&str, Option<&str>)> {
    let (name, path) = match rest.split_once('/') {
        Some((name, path)) => (name, Some(path)),
        None => (rest, None),
    };
    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok { Ok((name, path)) } else { Err(Error::NotFound("no such page".into())) }
}

fn redirect(to: String) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
}

/// Sites are not served from the API's origin; send the browser to the gateway port.
async fn to_gateway(State(sim): Sim, Path(rest): Path<String>, req: Request) -> Result<Response> {
    let (name, path) = split_site(&rest)?;
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("127.0.0.1");
    let hostname = host.rsplit_once(':').map_or(host, |(name, _)| name);
    let port = sim.gateway_port.load(Ordering::Relaxed);
    let path: Vec<String> = path.unwrap_or("").split('/').map(url_encode).collect();
    Ok(redirect(format!("http://{hostname}:{port}/site/{name}/{}", path.join("/"))))
}

async fn gateway(State(sim): Sim, Path(rest): Path<String>, Query(q): Params) -> Result<Response> {
    let (name, path) = split_site(&rest)?;
    let Some(path) = path else { return Ok(redirect(format!("/site/{name}/"))) };
    let data = sim.site_file(name, path, q.get("via").map(String::as_str)).await?;
    let leaf = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let ctype = match leaf.rsplit_once('.').map(|(_, ext)| ext) {
        None | Some("html") => "text/html; charset=utf-8", // directories serve their index.html
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    };
    Ok(([(header::CONTENT_TYPE, ctype)], data).into_response())
}
