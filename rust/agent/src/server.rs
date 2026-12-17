//! HTTP server (axum on 0.0.0.0:<port>): GET /healthz open, /v1/* bearer-protected.
//!
//! All response bodies are Content-Length framed (axum sized bodies).
//! Exact response shapes per API-V2.md and main.zig handler bodies.

use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{delete, get, post, put},
    Router,
};
use std::sync::Arc;

use crate::config::authorized_either;
use crate::registration::NodeToken;
use crate::vm::{
    image, valid_vm_id, CreateSpec, ExecOutcome, ExecStreamOutcome, ExposeError, Manager,
    OpError, PoolSpec, RootfsError, DEFAULT_IMAGE, STOP_GAVE_UP,
};
use tracing::warn;

#[derive(Clone)]
pub struct AppState {
    pub mgr: Arc<Manager>,
    /// The shared token from this agent's own config.
    pub token: String,
    /// This node's own credential, minted by feluccad at enrollment and shared
    /// with the registration loop — so a rotation at re-enrollment is live on
    /// the inbound gate immediately, with no restart. Empty until issued.
    pub node_token: NodeToken,
}

fn json_response(status: StatusCode, body: &str) -> Response {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header("Content-Length", body.len().to_string())
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// `{"error": <msg>}` built with the serializer. Error messages interpolate
/// user-supplied ids, filesystem paths and OS strings, any of which can carry
/// a quote or a newline — a `format!`-built body lets those reshape the
/// document. Same reasoning as put_pools' validation errors.
fn error_response(status: StatusCode, msg: &str) -> Response {
    json_response(status, &serde_json::json!({ "error": msg }).to_string())
}

/// `{"error":"busy"}`: another lifecycle operation holds the sandbox, or it
/// is being stopped or deleted. No `state`: nothing was decided, try again.
fn busy_response() -> Response {
    json_response(StatusCode::CONFLICT, "{\"error\":\"busy\"}")
}

/// The answer to a lifecycle operation that did not do what it was asked.
/// A refusal for the state the sandbox is in carries that state, under the
/// key `state`: the control plane records it (a contract).
fn op_error_response(e: &OpError) -> Response {
    match e {
        OpError::Busy => busy_response(),
        OpError::InvalidState { msg, state } => json_response(
            StatusCode::CONFLICT,
            &serde_json::json!({ "error": msg, "state": state.as_str() }).to_string(),
        ),
        OpError::Other(msg) => error_response(StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

/// `op_error_response`, with an unknown id answered 404 (sleep and wake).
fn op_error_response_404(e: &OpError) -> Response {
    match e {
        OpError::Other(msg) if msg == "NotFound" => error_response(StatusCode::NOT_FOUND, msg),
        _ => op_error_response(e),
    }
}

fn empty_response(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .header("Content-Length", "0")
        .body(Body::empty())
        .unwrap()
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
}

/// The one inbound gate. It takes the whole state, never a token string, so no
/// handler can be written that checks only one of this node's two credentials
/// — the mistake that made every feluccad call to a join-enrolled node 401.
fn check_auth(state: &AppState, headers: &HeaderMap) -> bool {
    // A poisoned lock still holds the live credential; treating it as absent
    // would 401 the control plane for the rest of the process's life.
    let node = state.node_token.read().unwrap_or_else(|e| e.into_inner());
    authorized_either(&state.token, &node, extract_bearer(headers))
}

/// Reject an id that is not a plain path component, before it reaches the
/// manager. axum percent-decodes `{id}` captures, so `..%2F..%2Fetc%2Ffelucca`
/// arrives here already decoded — every VM path on this node is derived from
/// this string, so the check belongs at the edge as well as at the path build.
fn reject_bad_id(id: &str) -> Option<Response> {
    if valid_vm_id(id) {
        return None;
    }
    Some(json_response(
        StatusCode::BAD_REQUEST,
        "{\"error\":\"invalid id\"}",
    ))
}

/// Extract the X-Felucca-Request-Id header for structured log correlation.
fn req_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-felucca-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/vms", get(list_vms).post(create_vm))
        .route("/v1/vms/{id}/rootfs", get(vm_rootfs))
        .route("/v1/pools", put(put_pools))
        .route("/v1/images/prefetch", post(prefetch_image))
        .route("/v1/vms/{id}/sleep", post(sleep_vm))
        .route("/v1/vms/{id}/wake", post(wake_vm))
        .route("/v1/vms/{id}/fork", post(fork_vm))
        .route("/v1/vms/{id}/exec", post(exec_vm))
        .route("/v1/vms/{id}/expose", post(expose_vm).delete(unexpose_vm))
        .route("/v1/vms/{id}/pause", post(vm_pause))
        .route("/v1/vms/{id}/resume", post(vm_resume))
        .route("/v1/vms/{id}/stop", post(vm_stop))
        .route("/v1/vms/{id}/start", post(vm_start))
        .route("/v1/vms/{id}", delete(delete_vm))
        .with_state(state)
}

/// Open (unauthenticated) liveness probe. `ok` stays the process-is-up signal
/// the rollout scripts poll; `isolation` reports whether this node's guest
/// network fences are actually in force, so an operator can see a worker that
/// is serving tenants on a flat network. It is deliberately not folded into
/// `ok`: the agent refuses to start in that state, and a health check that
/// flips to unhealthy at runtime would restart-loop the unit instead.
async fn healthz(State(state): State<AppState>) -> Response {
    // Both values are literals, never strings, and `ok` stays the first key so
    // the body remains the documented contract with one field added.
    let body = format!("{{\"ok\":true,\"isolation\":{}}}", state.mgr.isolation_ok());
    json_response(StatusCode::OK, &body)
}

async fn list_vms(State(state): State<AppState>, req: Request) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    let body = state.mgr.list_json().await;
    json_response(StatusCode::OK, &body)
}

async fn create_vm(State(state): State<AppState>, req: Request) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    let body_bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let json: serde_json::Value = match serde_json::from_str(body_str) {
        Ok(v) => v,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad json\"}"),
    };

    let id = match json.get("id").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"id required\"}"),
    };
    // The id becomes {data_dir}/instances/<id> and every file under it, so it
    // is held to the same class as an image name before anything is created.
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let name = json.get("name").and_then(|v| v.as_str()).unwrap_or(&id).to_string();
    let vcpus = json.get("vcpus").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let mem_mib = json.get("mem_mib").and_then(|v| v.as_u64()).unwrap_or(256);
    let tenant_id = json.get("tenant_id").and_then(|v| v.as_str()).map(|s| s.to_string());

    // v4 P4: optional template image, expected sha and disk size. The image
    // name is interpolated into a filesystem path and a control-plane URL —
    // anything outside the strict class is rejected here, before it can move.
    let image_name = json.get("image").and_then(|v| v.as_str()).unwrap_or(DEFAULT_IMAGE).to_string();
    if !image::valid_image_name(&image_name) {
        return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"invalid image\"}");
    }
    let image_sha256 = match json.get("image_sha256") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) if image::valid_sha256(s) => Some(s.clone()),
        _ => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"invalid image_sha256\"}"),
    };
    let disk_gb = json.get("disk_gb").and_then(|v| v.as_u64()).unwrap_or(0);
    if disk_gb > 128 {
        return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"disk_gb above cap (128)\"}");
    }

    let spec = CreateSpec {
        id: id.clone(),
        name,
        vcpus,
        mem_mib,
        tenant_id,
        image: image_name,
        image_sha256,
        disk_gb: disk_gb as u32,
    };
    // tokio::spawn detaches the create from this request future: if the
    // client times out and drops the connection (e.g. feluccad's 30s cap
    // during a first image pull), the create still converges to
    // running/error instead of leaving the record stuck in Creating.
    let mgr = Arc::clone(&state.mgr);
    let create_spec = spec.clone();
    let result = match tokio::spawn(async move { mgr.create(&create_spec).await }).await {
        Ok(r) => r,
        Err(e) => Err(format!("create task: {}", e)),
    };
    match result {
        Ok(_) => {
            let ip = state.mgr.ip_of(&id).await;
            let resp = serde_json::json!({ "ok": true, "ip": ip }).to_string();
            json_response(StatusCode::CREATED, &resp)
        }
        Err(e) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, &e)
        }
    }
}

/// Run a lifecycle operation on its own task and wait for it.
///
/// A handler future is dropped when its client hangs up (feluccad gives up
/// after 30 s, or restarts), wherever it happens to be — and these operations
/// are sequences: pause, snapshot, kill, record. Cut in the middle, one leaves
/// a guest paused under a record that says running, or a Firecracker killed
/// under a record that still names it. On its own task the operation always
/// runs to its end; only the answer is lost. `create_vm` and `fork_vm` have
/// done this from the start.
async fn detached<T, E, F>(op: F) -> Result<T, E>
where
    F: std::future::Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: From<String> + Send + 'static,
{
    match tokio::spawn(op).await {
        Ok(result) => result,
        Err(e) => Err(E::from(format!("operation task: {}", e))),
    }
}

async fn sleep_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { mgr.sleep_vm(&vm).await }).await {
        Ok(_) => json_response(StatusCode::OK, "{\"ok\":true}"),
        Err(e) => op_error_response_404(&e),
    }
}

async fn wake_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { mgr.wake_vm(&vm).await }).await {
        Ok(ms) => {
            let body = format!("{{\"ok\":true,\"wake_ms\":{}}}", ms);
            json_response(StatusCode::OK, &body)
        }
        Err(e) => op_error_response_404(&e),
    }
}

async fn fork_vm(
    State(state): State<AppState>,
    Path(parent_id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&parent_id) {
        return resp;
    }
    let body_bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let json: serde_json::Value = match serde_json::from_str(body_str) {
        Ok(v) => v,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad json\"}"),
    };

    let child_id = match json.get("id").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"id required\"}"),
    };
    // The child id arrives in the body, not the URL — it becomes a path
    // component exactly like the parent's does.
    if let Some(resp) = reject_bad_id(&child_id) {
        return resp;
    }
    let child_name = json.get("name").and_then(|v| v.as_str()).unwrap_or(&child_id).to_string();

    // Same cancellation shield as create_vm: a dropped connection must not
    // abandon a half-built child record.
    let mgr = Arc::clone(&state.mgr);
    let (pid2, cid2, cname2) = (parent_id.clone(), child_id.clone(), child_name.clone());
    let result = match tokio::spawn(async move { mgr.fork_answer(&pid2, &cid2, &cname2).await }).await {
        Ok(r) => r,
        Err(e) => Err(OpError::Other(format!("fork task: {}", e))),
    };
    fork_response(result)
}

/// The answer to a fork. A refusal for the parent's state carries that
/// state under `state`, as sleep, wake, stop and start do (the control plane
/// records it); `busy` and `AlreadyExists` carry none.
fn fork_response(result: Result<Option<String>, OpError>) -> Response {
    match result {
        Ok(ip) => {
            let body = serde_json::json!({ "ok": true, "ip": ip }).to_string();
            json_response(StatusCode::CREATED, &body)
        }
        // The parent is held by another lifecycle operation; or the parent
        // is in a state that cannot be forked.
        Err(e @ (OpError::Busy | OpError::InvalidState { .. })) => op_error_response(&e),
        // The child id, or a directory of that name, is taken; nothing was
        // written.
        Err(OpError::Other(e)) if e == "AlreadyExists" => error_response(StatusCode::CONFLICT, &e),
        Err(OpError::Other(e)) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn exec_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let rid = req_id(req.headers()).unwrap_or_default();
    let body_bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let json: serde_json::Value = match serde_json::from_str(body_str) {
        Ok(v) => v,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad json\"}"),
    };

    // cmd must be a non-empty array of strings (§1).
    let cmd: Vec<String> = match json.get("cmd").and_then(|v| v.as_array()) {
        Some(arr) if !arr.is_empty() && arr.iter().all(|e| e.is_string()) => {
            arr.iter().map(|e| e.as_str().unwrap().to_string()).collect()
        }
        _ => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"cmd required\"}"),
    };

    // timeout_ms: default 30000, max 300000 (§1).
    let timeout_ms = json
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(30_000)
        .min(300_000);

    // v5 P5.1: "stream": true switches the response to chunked NDJSON — the
    // guest's frames forwarded verbatim. Setup failures keep the buffered
    // path's status mapping.
    if json.get("stream").and_then(|v| v.as_bool()) == Some(true) {
        return match state.mgr.exec_stream(&id, &cmd, timeout_ms).await {
            ExecStreamOutcome::Ok(guest, slot) => {
                // Bound the data phase: the guest kills the command at
                // timeout_ms and writes its done frame; +60s covers transfer
                // and scheduling. On expiry the body just ends — the absent
                // done frame is the consumer's error signal.
                let deadline = std::time::Duration::from_millis(timeout_ms + 60_000);
                let stream = DeadlineStream {
                    inner: tokio_util::io::ReaderStream::new(guest),
                    sleep: Box::pin(tokio::time::sleep(deadline)),
                    remaining: MAX_STREAM_BYTES,
                    _slot: Some(slot),
                };
                Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "application/x-ndjson")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
            ExecStreamOutcome::NotRunning => {
                json_response(StatusCode::CONFLICT, "{\"error\":\"not running\"}")
            }
            ExecStreamOutcome::Unavailable => json_response(
                StatusCode::NOT_IMPLEMENTED,
                "{\"error\":\"guest agent unavailable\"}",
            ),
            ExecStreamOutcome::Failed(reason) => {
                warn!(vm = %id, err = %reason, request_id = %rid, "exec stream failed (guest unreachable)");
                json_response(
                    StatusCode::NOT_IMPLEMENTED,
                    "{\"error\":\"guest agent unavailable\"}",
                )
            }
            ExecStreamOutcome::NotFound => {
                json_response(StatusCode::INTERNAL_SERVER_ERROR, "{\"error\":\"NotFound\"}")
            }
        };
    }

    match state.mgr.exec(&id, &cmd, timeout_ms).await {
        ExecOutcome::Ok(v) => json_response(StatusCode::OK, &v.to_string()),
        ExecOutcome::NotRunning => {
            json_response(StatusCode::CONFLICT, "{\"error\":\"not running\"}")
        }
        ExecOutcome::Unavailable => json_response(
            StatusCode::NOT_IMPLEMENTED,
            "{\"error\":\"guest agent unavailable\"}",
        ),
        ExecOutcome::Failed(reason) => {
            // Connect/handshake failure → same 501 body; log the cause server-side.
            warn!(vm = %id, err = %reason, request_id = %rid, "exec failed (guest unreachable)");
            json_response(
                StatusCode::NOT_IMPLEMENTED,
                "{\"error\":\"guest agent unavailable\"}",
            )
        }
        // Unknown id → 500 {"error":"NotFound"}, consistent with other handlers
        // (sleep/wake/etc. surface "NotFound" as a 500 error body).
        ExecOutcome::NotFound => {
            json_response(StatusCode::INTERNAL_SERVER_ERROR, "{\"error\":\"NotFound\"}")
        }
    }
}

/// Read + parse {"guest_port": n} from a request body. Err carries the
/// ready-made 400 response. guest_port 0 (or out of u16 range) is invalid.
async fn parse_guest_port(req: Request) -> Result<u16, Response> {
    let body_bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return Err(json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}")),
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => return Err(json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}")),
    };
    let json: serde_json::Value = match serde_json::from_str(body_str) {
        Ok(v) => v,
        Err(_) => return Err(json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad json\"}")),
    };
    match json.get("guest_port").and_then(|v| v.as_u64()) {
        Some(p) if (1..=65535).contains(&p) => Ok(p as u16),
        _ => Err(json_response(StatusCode::BAD_REQUEST, "{\"error\":\"guest_port required\"}")),
    }
}

/// Largest expose body accepted. `avoid` may name every port of the node-port
/// range (10 000 entries of up to six bytes each); this leaves room for
/// spacing around them.
const EXPOSE_BODY_LIMIT: usize = 128 * 1024;

/// Most `avoid` entries accepted: the size of the node-port range.
const MAX_AVOID: usize = 10_000;

/// A parsed expose request.
#[derive(Debug, PartialEq, Eq)]
struct ExposeBody {
    guest_port: u16,
    /// Node ports not to hand out (FLU-6 R3). Absent or null: none.
    avoid: std::collections::HashSet<u16>,
    /// The port this sandbox and guest port held last. Absent or null: none.
    prefer: Option<u16>,
}

/// Parse `{"guest_port": n, "avoid": [n, ...], "prefer": n}`. Err carries the
/// body of the 400 answer. guest_port as `parse_guest_port`. `avoid` and
/// `prefer` are optional (null counts as absent); a value that is there but
/// malformed — not an array of integers, an entry or `prefer` outside
/// 0..=65535, more than `MAX_AVOID` entries — is refused, not ignored: an
/// avoid list the agent half-read would hand out a port it was told not to.
/// Other keys are ignored.
fn parse_expose_body(body: &[u8]) -> Result<ExposeBody, &'static str> {
    let body_str = std::str::from_utf8(body).map_err(|_| "{\"error\":\"bad request\"}")?;
    let json: serde_json::Value =
        serde_json::from_str(body_str).map_err(|_| "{\"error\":\"bad json\"}")?;
    let guest_port = match json.get("guest_port").and_then(|v| v.as_u64()) {
        Some(p) if (1..=65535).contains(&p) => p as u16,
        _ => return Err("{\"error\":\"guest_port required\"}"),
    };
    let port = |v: &serde_json::Value| v.as_u64().filter(|p| *p <= 65535).map(|p| p as u16);
    let avoid = match json.get("avoid") {
        None | Some(serde_json::Value::Null) => std::collections::HashSet::new(),
        Some(serde_json::Value::Array(arr)) if arr.len() > MAX_AVOID => {
            return Err("{\"error\":\"avoid too long\"}")
        }
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .map(port)
            .collect::<Option<_>>()
            .ok_or("{\"error\":\"invalid avoid\"}")?,
        Some(_) => return Err("{\"error\":\"invalid avoid\"}"),
    };
    let prefer = match json.get("prefer") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(port(v).ok_or("{\"error\":\"invalid prefer\"}")?),
    };
    Ok(ExposeBody { guest_port, avoid, prefer })
}

async fn expose_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let body_bytes = match axum::body::to_bytes(req.into_body(), EXPOSE_BODY_LIMIT).await {
        Ok(b) => b,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let ExposeBody { guest_port, avoid, prefer } = match parse_expose_body(&body_bytes) {
        Ok(b) => b,
        Err(body) => return json_response(StatusCode::BAD_REQUEST, body),
    };
    // Detached (FLU-6 R8): between "port recorded" and "rule installed" a
    // dropped request left a mapping on the record with no rule behind it.
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    let result = detached(async move {
        Ok::<_, String>(mgr.expose(&vm, guest_port, &avoid, prefer).await)
    })
    .await;
    match result {
        // `avoid_honored` tells the control plane that this agent read
        // `avoid` and `prefer` (an older one ignores them, and its answer
        // lacks the key). Literals only, so the body is built by hand.
        Ok(Ok(node_port)) => {
            let body = format!("{{\"node_port\":{},\"avoid_honored\":true}}", node_port);
            json_response(StatusCode::OK, &body)
        }
        Ok(Err(ExposeError::NotFound)) => {
            json_response(StatusCode::NOT_FOUND, "{\"error\":\"not found\"}")
        }
        Ok(Err(ExposeError::NoIp)) => json_response(StatusCode::CONFLICT, "{\"error\":\"no ip\"}"),
        Ok(Err(ExposeError::Exhausted)) => {
            json_response(StatusCode::CONFLICT, "{\"error\":\"ports exhausted\"}")
        }
        Ok(Err(ExposeError::RuleFailed)) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "{\"error\":\"ingress rule not installed\"}",
        ),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn unexpose_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let guest_port = match parse_guest_port(req).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // Detached (FLU-6 R8), like expose: the mapping leaves the record before
    // the rules are rebuilt.
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { Ok::<_, String>(mgr.unexpose(&vm, guest_port).await) }).await {
        // Missing entry is OK (idempotent) — only an unknown VM is 404.
        Ok(Ok(())) => json_response(StatusCode::OK, "{\"ok\":true}"),
        Ok(Err(ExposeError::NotFound)) => {
            json_response(StatusCode::NOT_FOUND, "{\"error\":\"not found\"}")
        }
        Ok(Err(e)) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{:?}", e))
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn vm_pause(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { mgr.pause(&vm).await }).await {
        Ok(_) => empty_response(StatusCode::OK),
        Err(e) => op_error_response(&e),
    }
}

async fn vm_resume(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { mgr.resume(&vm).await }).await {
        Ok(_) => empty_response(StatusCode::OK),
        Err(e) => op_error_response(&e),
    }
}

async fn vm_stop(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { mgr.stop(&vm).await }).await {
        Ok(_) => empty_response(StatusCode::OK),
        Err(e) => op_error_response(&e),
    }
}

async fn vm_start(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { mgr.start(&vm).await }).await {
        Ok(_) => empty_response(StatusCode::OK),
        // Wrong lifecycle state (e.g. start on a paused VM) → 409, matching
        // the exec contract's 409 "not running" convention, with the state.
        Err(e) => op_error_response(&e),
    }
}

async fn delete_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    // Rejected rather than absorbed by the idempotent 204: delete recurses
    // over the derived path without requiring the VM to exist.
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    // delete is idempotent — unknown id also 204. What it does report is a
    // Firecracker it could not get out of the VM's directory: answering 204
    // there would make feluccad drop its record of a VM that is still running
    // on this node (feluccad keeps the record on any other status).
    let (mgr, vm) = (Arc::clone(&state.mgr), id.clone());
    match detached(async move { mgr.delete(&vm).await }).await {
        Ok(()) => empty_response(StatusCode::NO_CONTENT),
        // An operation in progress did not let go in time: retry. The VM is
        // `stopped` by then (delete stops it first), and the answer says so.
        Err(e) if e == STOP_GAVE_UP => json_response(
            StatusCode::CONFLICT,
            &serde_json::json!({ "error": e, "state": "stopped" }).to_string(),
        ),
        Err(e) if e.starts_with("InvalidState") => error_response(StatusCode::CONFLICT, &e),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// GET /v1/vms/:id/rootfs (v4 P4): stream the instance's rootfs.ext4 for
/// template capture. Only a Stopped VM may be captured — a live FC could
/// still be writing the file mid-stream.
async fn vm_rootfs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    if let Some(resp) = reject_bad_id(&id) {
        return resp;
    }
    let rid = req_id(req.headers()).unwrap_or_default();
    let path = match state.mgr.begin_capture(&id).await {
        Ok(p) => p,
        Err(RootfsError::NotFound) => {
            return json_response(StatusCode::NOT_FOUND, "{\"error\":\"not found\"}")
        }
        Err(RootfsError::NotStopped) => {
            return json_response(StatusCode::CONFLICT, "{\"error\":\"not stopped\"}")
        }
        Err(RootfsError::CaptureInProgress) => {
            return json_response(StatusCode::CONFLICT, "{\"error\":\"capture in progress\"}")
        }
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            warn!(vm = %id, path = %path, err = %e, request_id = %rid, "rootfs capture failed to open");
            state.mgr.end_capture(&id).await;
            return json_response(StatusCode::NOT_FOUND, "{\"error\":\"not found\"}");
        }
    };
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(e) => {
            warn!(vm = %id, path = %path, err = %e, request_id = %rid, "rootfs capture failed to stat");
            state.mgr.end_capture(&id).await;
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, "{\"error\":\"stat failed\"}");
        }
    };
    // The capture registration lives exactly as long as the stream: normal
    // completion and client disconnect both drop CaptureStream, which
    // releases the id so start() may run again.
    let stream = CaptureStream {
        inner: tokio_util::io::ReaderStream::new(file),
        mgr: Arc::clone(&state.mgr),
        id,
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", len.to_string())
        .body(Body::from_stream(stream))
        .unwrap()
}

/// ReaderStream wrapper whose Drop releases the VM's capture registration —
/// the only reliable hook that fires on BOTH stream completion and client
/// disconnect.
struct CaptureStream {
    inner: tokio_util::io::ReaderStream<tokio::fs::File>,
    mgr: Arc<Manager>,
    id: String,
}

impl futures_core::Stream for CaptureStream {
    type Item = std::io::Result<bytes::Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        let mgr = Arc::clone(&self.mgr);
        let id = std::mem::take(&mut self.id);
        tokio::spawn(async move { mgr.end_capture(&id).await });
    }
}

/// Total bytes the streamed-exec relay will forward from one guest.
///
/// The guest caps each stream at 16 MiB and stops; this is the host-side
/// backstop for a guest that does not, since the tenant is root inside the VM
/// and the bytes are relayed verbatim with no frame validation. Sized well
/// above two capped streams plus framing so no honest command is cut short.
const MAX_STREAM_BYTES: u64 = 64 * 1024 * 1024;

/// ReaderStream wrapper with an absolute deadline and a total-byte cap (v5
/// P5.1 streamed exec): when either is reached the stream ends, closing the
/// guest connection — the guest sees the hangup and SIGKILLs the command
/// group. Consumers detect the cut by the missing `done` frame.
///
/// It also owns the exec's guest round-trip permit, so the concurrency bound
/// covers the whole relay rather than just the handshake.
struct DeadlineStream<R> {
    inner: tokio_util::io::ReaderStream<R>,
    sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
    remaining: u64,
    _slot: Option<crate::guestclient::GuestSlot>,
}

impl<R: tokio::io::AsyncRead + Unpin> futures_core::Stream for DeadlineStream<R> {
    type Item = std::io::Result<bytes::Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::future::Future;
        if self.sleep.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(None);
        }
        if self.remaining == 0 {
            return std::task::Poll::Ready(None);
        }
        let polled = std::pin::Pin::new(&mut self.inner).poll_next(cx);
        if let std::task::Poll::Ready(Some(Ok(chunk))) = &polled {
            // A chunk that crosses the cap is forwarded whole and ends the
            // stream on the next poll: truncating mid-frame would hand the
            // consumer a half-line that parses as garbage rather than as a
            // missing done frame.
            self.remaining = self.remaining.saturating_sub(chunk.len() as u64);
        }
        polled
    }
}

/// PUT /v1/pools (v4 P4): replace the feluccad-managed warm-pool templates.
/// Body is a JSON array of PoolSpec; validation failure rejects the whole
/// set (applied atomically or not at all). The 5s refill loop converges.
async fn put_pools(State(state): State<AppState>, req: Request) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    let body_bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let specs: Vec<PoolSpec> = match serde_json::from_slice(&body_bytes) {
        Ok(s) => s,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad json\"}"),
    };
    match state.mgr.set_pools(specs).await {
        Ok(()) => json_response(StatusCode::OK, "{\"ok\":true}"),
        Err(e) => {
            // Validation messages embed user input ({:?} quotes included) —
            // build the body with the serializer, never format!.
            let msg = serde_json::json!({ "error": e }).to_string();
            json_response(StatusCode::BAD_REQUEST, &msg)
        }
    }
}

/// POST /v1/images/prefetch (v4 P4): warm the image cache in the background
/// so the first create from a fresh template doesn't pull inside a create
/// request. Validation mirrors create_vm exactly; the sha is mandatory
/// (a prefetch without one could never pull anything).
async fn prefetch_image(State(state): State<AppState>, req: Request) -> Response {
    if !check_auth(&state, req.headers()) {
        return json_response(StatusCode::UNAUTHORIZED, "{\"error\":\"unauthorized\"}");
    }
    let rid = req_id(req.headers()).unwrap_or_default();
    let body_bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad request\"}"),
    };
    let json: serde_json::Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"bad json\"}"),
    };
    let image_name = match json.get("image").and_then(|v| v.as_str()) {
        Some(s) if image::valid_image_name(s) => s.to_string(),
        _ => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"invalid image\"}"),
    };
    let sha = match json.get("image_sha256").and_then(|v| v.as_str()) {
        Some(s) if image::valid_sha256(s) => s.to_string(),
        _ => return json_response(StatusCode::BAD_REQUEST, "{\"error\":\"invalid image_sha256\"}"),
    };
    let mgr = Arc::clone(&state.mgr);
    tokio::spawn(async move {
        if let Err(e) = mgr.ensure_image(&image_name, Some(&sha)).await {
            warn!(image = %image_name, err = %e, request_id = %rid, "prefetch failed");
        }
    });
    json_response(StatusCode::ACCEPTED, "{\"ok\":true}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reject_bad_id_turns_traversal_into_400() {
        // What axum hands the handler after percent-decoding
        // DELETE /v1/vms/..%2F..%2F..%2Fetc%2Ffelucca.
        for bad in [
            "../../../etc/felucca",
            "../../../../etc/felucca",
            "..",
            ".",
            "a/b",
            "",
            "-rf",
        ] {
            let resp = reject_bad_id(bad).unwrap_or_else(|| panic!("{bad:?} must be rejected"));
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }
        let long = "a".repeat(65);
        assert!(reject_bad_id(&long).is_some());
    }

    #[test]
    fn test_reject_bad_id_passes_real_ids_through() {
        for good in ["sb-0123456789ab", "pool-18f3a2b1c9d", "vm-1"] {
            assert!(reject_bad_id(good).is_none(), "{good:?} must be accepted");
        }
    }

    async fn body_of(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        serde_json::from_slice(&bytes).expect("error body must parse as JSON")
    }

    #[tokio::test]
    async fn test_error_body_escapes_the_interpolated_message() {
        // Was: format!("{{\"error\":\"{}\"}}", e) — error strings embed ids and
        // filesystem paths, so a quote in one reshaped the document.
        let msg = "copy /srv/a\" → /srv/b: No such file\n\"forged\":true";
        let resp = error_response(StatusCode::INTERNAL_SERVER_ERROR, msg);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let parsed = body_of(resp).await;
        assert_eq!(parsed["error"], serde_json::json!(msg));
        assert_eq!(parsed.as_object().unwrap().len(), 1, "no forged keys");
    }

    // ---- /healthz isolation status ----

    #[tokio::test]
    async fn test_healthz_reports_the_isolation_status() {
        // Was: ensure_bridge_netfilter's verdict was discarded, so a worker
        // serving tenants on a flat network looked identical to a healthy one.
        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            mgr: Manager::new(
                dir.path().to_str().unwrap().to_string(),
                false,
                crate::ipalloc::Cidr { base: 0x0AE7_0000, prefix: 24 },
                0,
                "http://cp".into(),
                "tok".into(),
            ),
            token: "t".into(),
            node_token: Arc::new(std::sync::RwLock::new(String::new())),
        };
        let resp = healthz(State(state)).await;
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        // Pinned exactly: the conformance suite asserts this string, and `ok`
        // stays first so the pre-existing contract just gains a field.
        // --net off reports isolation true — nothing to isolate, nothing broken.
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            r#"{"ok":true,"isolation":true}"#
        );
    }

    #[tokio::test]
    async fn test_healthz_and_the_heartbeat_carry_the_watch_verdict() {
        // FLU-8 N9': the same value in both, in every state; the healthz
        // body byte-identical to before for true and false.
        use crate::config::IsolationWatch;
        use std::sync::atomic::Ordering;
        let w = crate::vm::watch::tests::worker().await;
        let state = AppState {
            mgr: Arc::clone(&w.mgr),
            token: "t".into(),
            node_token: Arc::new(std::sync::RwLock::new(String::new())),
        };
        let check = |want: bool| {
            let state = state.clone();
            async move {
                let resp = healthz(State(state.clone())).await;
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                assert_eq!(std::str::from_utf8(&bytes).unwrap(), format!("{{\"ok\":true,\"isolation\":{}}}", want));
                let hb = crate::registration::heartbeat_body("n1", 1, 2, 0, state.mgr.isolation_ok());
                assert!(hb.ends_with(&format!("\"isolation_ok\":{}}}", want)), "{hb}");
            }
        };
        // Before the first tick: start-up's verdict, either way.
        check(true).await;
        w.rules.fences_down.store(true, Ordering::SeqCst);
        check(false).await;
        // After a tick: the watch's.
        w.mgr.watch_tick(IsolationWatch::Enforce).await.unwrap();
        check(true).await;
        // The host fence missing.
        let fence = std::mem::take(&mut w.rules.k().chain_mut("inet", "felucca_host", "input").unwrap().rules);
        w.mgr.watch_tick(IsolationWatch::Enforce).await.unwrap();
        check(false).await;
        w.rules.k().chain_mut("inet", "felucca_host", "input").unwrap().rules = fence;
        w.mgr.watch_tick(IsolationWatch::Enforce).await.unwrap();
        check(true).await;
        // A fence that cannot be put back.
        w.rules.k().tables.get_mut(&("ip".to_string(), "felucca".to_string())).unwrap().remove("forward");
        w.rules.reject.lock().unwrap().push("ip felucca forward".into());
        w.mgr.watch_tick(IsolationWatch::Enforce).await.unwrap();
        check(false).await;
    }

    #[tokio::test]
    async fn test_every_fork_refusal_answers_its_status_and_the_parents_state() {
        // Fix list items 6 and 7: each fork refusal for the parent's state is
        // a 409 carrying `state`, like sleep, wake, stop and start; `busy` and
        // `AlreadyExists` carry none; and no answer names a path.
        use crate::vm::meta::VmState;
        use crate::vm::{FORK_REFUSED_FORKED_BEFORE, WAKE_REFUSED_FORKED_BEFORE};
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap().to_string();
        let mgr = Manager::new(data_dir.clone(), false, crate::ipalloc::Cidr { base: 0x0AE7_0000, prefix: 24 }, 0, "http://cp".into(), "tok".into());
        // A parent in a state that cannot be forked, refused by the manager.
        crate::vm::rule_fake::add_vm(&mgr, "vm-1", 0, "t1").await;
        let refused = mgr.fork_answer("vm-1", "vm-2", "c").await;
        let cases: Vec<(Result<Option<String>, OpError>, StatusCode, serde_json::Value)> = vec![
            (
                refused,
                StatusCode::CONFLICT,
                serde_json::json!({"error": "InvalidState: stopped (only a running, paused or sleeping VM can be forked)", "state": "stopped"}),
            ),
            (
                Err(OpError::InvalidState { msg: FORK_REFUSED_FORKED_BEFORE.into(), state: VmState::Sleeping }),
                StatusCode::CONFLICT,
                serde_json::json!({"error": FORK_REFUSED_FORKED_BEFORE, "state": "sleeping"}),
            ),
            (
                Err(OpError::InvalidState { msg: FORK_REFUSED_FORKED_BEFORE.into(), state: VmState::Running }),
                StatusCode::CONFLICT,
                serde_json::json!({"error": FORK_REFUSED_FORKED_BEFORE, "state": "running"}),
            ),
            (Err(OpError::Busy), StatusCode::CONFLICT, serde_json::json!({"error": "busy"})),
            (Err(OpError::Other("AlreadyExists".into())), StatusCode::CONFLICT, serde_json::json!({"error": "AlreadyExists"})),
        ];
        for (result, status, body) in cases {
            let resp = fork_response(result);
            assert_eq!(resp.status(), status, "{body}");
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            let text = std::str::from_utf8(&bytes).unwrap().to_string();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), body);
            assert!(!text.contains('/') && !text.contains(&data_dir), "a path in the answer: {text}");
        }
        // The wake refusal of the same kind names no path either.
        let resp = op_error_response(&OpError::InvalidState { msg: WAKE_REFUSED_FORKED_BEFORE.into(), state: VmState::Stopped });
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(!text.contains('/'), "{text}");
        assert!(text.contains("\"state\":\"stopped\""), "{text}");
    }

    // ---- inbound credentials ----

    fn auth_state(dir: &std::path::Path, shared: &str, node: &str) -> AppState {
        AppState {
            mgr: Manager::new(
                dir.to_str().unwrap().to_string(),
                false,
                crate::ipalloc::Cidr { base: 0x0AE7_0000, prefix: 24 },
                0,
                "http://cp".into(),
                shared.into(),
            ),
            token: shared.into(),
            node_token: Arc::new(std::sync::RwLock::new(node.into())),
        }
    }

    fn bearer(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("authorization", v.parse().unwrap());
        h
    }

    // ---- the router itself ----

    /// Builds the real router and sends requests through it. axum checks route
    /// syntax only when the router is built, at start-up: the 0.7 `/:id` form
    /// panics under axum 0.8, and before this test nothing in `cargo test`
    /// built the router (FLU-104). Every `{id}` route must match: an
    /// unauthenticated request gets 401 from the handler, never the router's 404.
    #[tokio::test]
    async fn router_builds_and_matches_every_route() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let app = build_router(auth_state(dir.path(), "shared", ""));
        let send = |method: Method, uri: &str| {
            let app = app.clone();
            let req = Request::builder().method(method).uri(uri).body(Body::empty()).unwrap();
            async move { app.oneshot(req).await.unwrap().status() }
        };

        assert_eq!(send(Method::GET, "/healthz").await, StatusCode::OK);
        for (method, uri) in [
            (Method::GET, "/v1/vms"),
            (Method::POST, "/v1/vms"),
            (Method::GET, "/v1/vms/vm-1/rootfs"),
            (Method::PUT, "/v1/pools"),
            (Method::POST, "/v1/images/prefetch"),
            (Method::POST, "/v1/vms/vm-1/sleep"),
            (Method::POST, "/v1/vms/vm-1/wake"),
            (Method::POST, "/v1/vms/vm-1/fork"),
            (Method::POST, "/v1/vms/vm-1/exec"),
            (Method::POST, "/v1/vms/vm-1/expose"),
            (Method::DELETE, "/v1/vms/vm-1/expose"),
            (Method::POST, "/v1/vms/vm-1/pause"),
            (Method::POST, "/v1/vms/vm-1/resume"),
            (Method::POST, "/v1/vms/vm-1/stop"),
            (Method::POST, "/v1/vms/vm-1/start"),
            (Method::DELETE, "/v1/vms/vm-1"),
        ] {
            assert_eq!(send(method.clone(), uri).await, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        assert_eq!(send(Method::GET, "/v1/nothing-here").await, StatusCode::NOT_FOUND);

        // Authenticated, with hostile ids: every `{id}` route must refuse them
        // with 400 before the manager sees them (reject_bad_id, or the Path
        // extractor for invalid UTF-8). `%2F` stays inside the segment and is
        // decoded into the id, so it must be refused, not routed elsewhere.
        let send_authed = |method: Method, uri: String| {
            let app = app.clone();
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", "Bearer shared")
                .body(Body::empty())
                .unwrap();
            async move { app.oneshot(req).await.unwrap().status() }
        };
        let long_id = "a".repeat(65);
        let bad_ids = ["..%2F..%2Fetc%2Ffelucca", "%2e%2e", "..", ".hidden", "-x", "a%2Fb", "a%20b", "%FF", long_id.as_str()];
        for (method, tail) in [
            (Method::GET, "/rootfs"),
            (Method::POST, "/sleep"),
            (Method::POST, "/wake"),
            (Method::POST, "/fork"),
            (Method::POST, "/exec"),
            (Method::POST, "/expose"),
            (Method::DELETE, "/expose"),
            (Method::POST, "/pause"),
            (Method::POST, "/resume"),
            (Method::POST, "/stop"),
            (Method::POST, "/start"),
            (Method::DELETE, ""),
        ] {
            for id in bad_ids {
                let uri = format!("/v1/vms/{id}{tail}");
                assert_eq!(send_authed(method.clone(), uri.clone()).await, StatusCode::BAD_REQUEST, "{method} {uri}");
            }
        }
        // An empty id segment reaches the handler as "" and is refused too;
        // a trailing slash is a different path and matches nothing.
        assert_eq!(send_authed(Method::POST, "/v1/vms//sleep".into()).await, StatusCode::BAD_REQUEST);
        assert_eq!(send_authed(Method::POST, "/v1/vms/vm-1/sleep/".into()).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_check_auth_accepts_either_of_this_nodes_credentials() {
        // Was: only the configured shared token was accepted, so once feluccad
        // started presenting the per-node token it minted at join, every call
        // to this node 401'd — exec, expose, sleep, wake, delete and the
        // lifecycle sweep against a join-enrolled worker all failed.
        let dir = tempfile::tempdir().unwrap();
        let shared = "9f2c1b8a7d4e6f0312a5b9c8d7e6f504";
        let node = "felucca_nt_9f2c1b8a7d4e6f0312a5b9c8d7e6f504";
        let state = auth_state(dir.path(), shared, node);

        assert!(check_auth(&state, &bearer(&format!("Bearer {}", node))));
        // The shared token keeps working through a mixed-version rollout.
        assert!(check_auth(&state, &bearer(&format!("Bearer {}", shared))));
        // Nothing else does.
        assert!(!check_auth(&state, &bearer("Bearer felucca_nt_someone_elses_node")));
        assert!(!check_auth(&state, &bearer("Bearer wrong")));
        assert!(!check_auth(&state, &HeaderMap::new()));
        // The exact "Bearer " prefix is still the requirement.
        assert!(!check_auth(&state, &bearer(node)));
        assert!(!check_auth(&state, &bearer(&format!("bearer {}", node))));
        assert!(!check_auth(&state, &bearer(&format!("Bearer  {}", node))));
    }

    #[tokio::test]
    async fn test_check_auth_before_enrollment_and_after_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let shared = "9f2c1b8a7d4e6f0312a5b9c8d7e6f504";
        let state = auth_state(dir.path(), shared, "");
        // No node token yet: the shared token alone, and the empty credential
        // authorizes nobody rather than everybody.
        assert!(check_auth(&state, &bearer(&format!("Bearer {}", shared))));
        assert!(!check_auth(&state, &bearer("Bearer ")));
        assert!(!check_auth(&state, &bearer("Bearer felucca_nt_anything")));

        // A rotation lands on the handle the registration loop shares with the
        // server, so it is live on the inbound gate with no restart.
        let first = "felucca_nt_1111111111111111111111";
        *state.node_token.write().unwrap() = first.into();
        assert!(check_auth(&state, &bearer(&format!("Bearer {}", first))));
        let second = "felucca_nt_2222222222222222222222";
        *state.node_token.write().unwrap() = second.into();
        assert!(check_auth(&state, &bearer(&format!("Bearer {}", second))));
        // The superseded credential stops working.
        assert!(!check_auth(&state, &bearer(&format!("Bearer {}", first))));
        assert!(check_auth(&state, &bearer(&format!("Bearer {}", shared))));
    }

    // ---- streamed-exec relay bounds ----

    fn deadline_stream<R>(inner: R, cap: u64, deadline_ms: u64) -> DeadlineStream<R>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        DeadlineStream {
            inner: tokio_util::io::ReaderStream::new(inner),
            sleep: Box::pin(tokio::time::sleep(std::time::Duration::from_millis(deadline_ms))),
            remaining: cap,
            _slot: None,
        }
    }

    #[tokio::test]
    async fn test_stream_relay_stops_at_the_total_byte_cap() {
        // Was: guest bytes were relayed verbatim with no total cap, so a guest
        // that never sends its done frame streamed for as long as the deadline.
        use futures_core::Stream;
        use tokio::io::AsyncWriteExt;

        let (client, mut server) = tokio::io::duplex(8 * 1024);
        tokio::spawn(async move {
            let chunk = vec![b'x'; 8 * 1024];
            // Far more than the cap; the write loop ends when the reader stops.
            for _ in 0..64 {
                if server.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });

        let stream = deadline_stream(client, 32 * 1024, 30_000);
        tokio::pin!(stream);
        let mut total = 0usize;
        while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            total += chunk.unwrap().len();
        }
        // Ends at the cap, plus at most the chunk that crossed it.
        assert!(total >= 32 * 1024, "cut short at {}", total);
        assert!(total < 64 * 1024, "relayed {} bytes past the cap", total);
    }

    #[tokio::test]
    async fn test_stream_relay_passes_a_short_response_through_untouched() {
        use futures_core::Stream;
        use tokio::io::AsyncWriteExt;

        let (client, mut server) = tokio::io::duplex(1024);
        let frames = b"{\"stream\":\"stdout\",\"data\":\"a\"}\n{\"done\":true}\n";
        tokio::spawn(async move {
            server.write_all(frames).await.unwrap();
            server.shutdown().await.unwrap();
        });

        let stream = deadline_stream(client, MAX_STREAM_BYTES, 30_000);
        tokio::pin!(stream);
        let mut got = Vec::new();
        while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(got, frames);
    }

    #[tokio::test]
    async fn test_error_body_content_length_matches_the_escaped_body() {
        // json_response frames on the body it is handed, so the escaped length
        // is the one that must be advertised.
        let resp = error_response(StatusCode::CONFLICT, "InvalidState: \"paused\"");
        let len: usize = resp
            .headers()
            .get("Content-Length")
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        assert_eq!(len, bytes.len());
    }

    // ---- FLU-4: lifecycle refusals carry the state ----

    #[tokio::test]
    async fn test_op_error_bodies() {
        let resp = op_error_response(&OpError::Busy);
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        // No state: nothing was decided.
        assert_eq!(body_of(resp).await, serde_json::json!({ "error": "busy" }));

        let resp = op_error_response(&OpError::InvalidState {
            msg: "InvalidState: paused (use resume)".into(),
            state: crate::vm::meta::VmState::Paused,
        });
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            body_of(resp).await,
            serde_json::json!({ "error": "InvalidState: paused (use resume)", "state": "paused" })
        );

        let resp = op_error_response(&OpError::Other("FcError: boom".into()));
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body_of(resp).await, serde_json::json!({ "error": "FcError: boom" }));
        // NotFound is 404 for sleep and wake, and stays 500 for the others.
        assert_eq!(op_error_response_404(&OpError::Other("NotFound".into())).status(), StatusCode::NOT_FOUND);
        assert_eq!(op_error_response(&OpError::Other("NotFound".into())).status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// An agent whose data dir holds the given records (`id` → state), each
    /// with a complete snapshot beside it, loaded the way start-up loads them.
    async fn state_with(records: &[(&str, &str)]) -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        for (id, st) in records {
            let d = dir.path().join("instances").join(id);
            std::fs::create_dir_all(&d).unwrap();
            let mark = if *st == "sleeping" { r#","snapshot_valid":true"# } else { "" };
            std::fs::write(
                d.join("meta.json"),
                format!(
                    r#"{{"id":"{id}","name":"{id}","dir_id":"{id}","vcpus":1,"mem_mib":256,"pid":null,"slot":null,"ip":null,"state":"{st}"{mark}}}"#
                ),
            )
            .unwrap();
            std::fs::write(d.join("vmstate.bin"), b"state").unwrap();
            std::fs::write(d.join("mem.bin"), b"mem").unwrap();
        }
        let state = auth_state(dir.path(), "t", "");
        state.mgr.reconcile().await;
        (dir, state)
    }

    fn authed() -> Request {
        Request::builder().header("authorization", "Bearer t").body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn test_lifecycle_refusals_answer_409_with_the_state() {
        let (_dir, state) = state_with(&[("vm-stopped", "stopped"), ("vm-error", "error"), ("vm-asleep", "sleeping")]).await;
        let id = |s: &str| Path(s.to_string());
        let cases: Vec<(&str, Response, &str)> = vec![
            ("sleep stopped", sleep_vm(State(state.clone()), id("vm-stopped"), authed()).await, "stopped"),
            ("sleep error", sleep_vm(State(state.clone()), id("vm-error"), authed()).await, "error"),
            ("wake stopped", wake_vm(State(state.clone()), id("vm-stopped"), authed()).await, "stopped"),
            ("wake error", wake_vm(State(state.clone()), id("vm-error"), authed()).await, "error"),
            ("start asleep", vm_start(State(state.clone()), id("vm-asleep"), authed()).await, "sleeping"),
            ("pause stopped", vm_pause(State(state.clone()), id("vm-stopped"), authed()).await, "stopped"),
            ("pause asleep", vm_pause(State(state.clone()), id("vm-asleep"), authed()).await, "sleeping"),
            ("resume stopped", vm_resume(State(state.clone()), id("vm-stopped"), authed()).await, "stopped"),
        ];
        for (what, resp, want) in cases {
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{what}");
            let body = body_of(resp).await;
            assert_eq!(body["state"], serde_json::json!(want), "{what}: {body}");
            assert!(body["error"].as_str().unwrap().starts_with("InvalidState"), "{what}: {body}");
        }
        // An unknown id: 404 from sleep and wake.
        for resp in [
            sleep_vm(State(state.clone()), id("vm-nope"), authed()).await,
            wake_vm(State(state.clone()), id("vm-nope"), authed()).await,
        ] {
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }
        // Sleeping already: still a success.
        let resp = sleep_vm(State(state.clone()), id("vm-asleep"), authed()).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // ---- FLU-70: a fork onto a taken id ----

    #[tokio::test]
    async fn test_fork_onto_a_taken_id_or_directory_answers_409() {
        let (dir, state) = state_with(&[("vm-asleep", "sleeping"), ("vm-other", "stopped")]).await;
        // A directory no record owns (its meta.json did not load).
        std::fs::create_dir_all(dir.path().join("instances").join("vm-stray")).unwrap();
        for child in ["vm-other", "vm-stray"] {
            let req = Request::builder()
                .header("authorization", "Bearer t")
                .body(Body::from(format!(r#"{{"id":"{child}"}}"#)))
                .unwrap();
            let resp = fork_vm(State(state.clone()), Path("vm-asleep".to_string()), req).await;
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{child}");
            assert_eq!(body_of(resp).await, serde_json::json!({ "error": "AlreadyExists" }), "{child}");
        }
    }

    // ---- FLU-6: the expose request and answer ----

    fn parsed(body: &str) -> ExposeBody {
        parse_expose_body(body.as_bytes()).unwrap_or_else(|_| panic!("{body} must parse"))
    }

    /// The answer the handler gives for a body the parser refuses.
    async fn refused(body: &str) -> (StatusCode, String) {
        let resp = json_response(StatusCode::BAD_REQUEST, parse_expose_body(body.as_bytes()).expect_err(body));
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn set(p: &[u16]) -> std::collections::HashSet<u16> {
        p.iter().copied().collect()
    }

    #[test]
    fn test_expose_body_avoid_and_prefer_are_optional() {
        let none = ExposeBody { guest_port: 80, avoid: set(&[]), prefer: None };
        // Absent, null (what Go sends for a nil slice or pointer) and empty.
        assert_eq!(parsed(r#"{"guest_port":80}"#), none);
        assert_eq!(parsed(r#"{"guest_port":80,"avoid":null,"prefer":null}"#), none);
        assert_eq!(parsed(r#"{"guest_port":80,"avoid":[]}"#), none);
        // Present; duplicates and ports outside the node-port range are
        // accepted (they are harmless); other keys are ignored.
        assert_eq!(
            parsed(r#"{"guest_port":80,"avoid":[20000,20001,20000,80,0,65535],"prefer":21000,"other":"x"}"#),
            ExposeBody { guest_port: 80, avoid: set(&[20000, 20001, 80, 0, 65535]), prefer: Some(21000) }
        );
        assert_eq!(parsed(r#"{"guest_port":80,"prefer":8080}"#).prefer, Some(8080));
        // Exactly the most entries allowed.
        let full: Vec<u16> = (20000..30000).collect();
        let body = serde_json::json!({ "guest_port": 80, "avoid": full }).to_string();
        assert_eq!(parsed(&body).avoid.len(), 10_000);
    }

    #[tokio::test]
    async fn test_expose_body_malformed_fields_are_refused() {
        let bad_avoid = (StatusCode::BAD_REQUEST, r#"{"error":"invalid avoid"}"#.to_string());
        for body in [
            r#"{"guest_port":80,"avoid":"20000"}"#,
            r#"{"guest_port":80,"avoid":20000}"#,
            r#"{"guest_port":80,"avoid":{}}"#,
            r#"{"guest_port":80,"avoid":[20000,"20001"]}"#,
            r#"{"guest_port":80,"avoid":[-1]}"#,
            r#"{"guest_port":80,"avoid":[65536]}"#,
            r#"{"guest_port":80,"avoid":[20000.5]}"#,
            r#"{"guest_port":80,"avoid":[null]}"#,
            r#"{"guest_port":80,"avoid":[true]}"#,
        ] {
            assert_eq!(refused(body).await, bad_avoid, "{body}");
        }
        let bad_prefer = (StatusCode::BAD_REQUEST, r#"{"error":"invalid prefer"}"#.to_string());
        for body in [
            r#"{"guest_port":80,"prefer":"21000"}"#,
            r#"{"guest_port":80,"prefer":-1}"#,
            r#"{"guest_port":80,"prefer":65536}"#,
            r#"{"guest_port":80,"prefer":21000.5}"#,
            r#"{"guest_port":80,"prefer":true}"#,
            r#"{"guest_port":80,"prefer":[21000]}"#,
        ] {
            assert_eq!(refused(body).await, bad_prefer, "{body}");
        }
        // One entry more than the range holds.
        let long: Vec<u32> = (20000..30001).collect();
        let body = serde_json::json!({ "guest_port": 80, "avoid": long }).to_string();
        assert_eq!(refused(&body).await, (StatusCode::BAD_REQUEST, r#"{"error":"avoid too long"}"#.to_string()));
        // guest_port as before.
        assert_eq!(
            refused(r#"{"avoid":[]}"#).await,
            (StatusCode::BAD_REQUEST, r#"{"error":"guest_port required"}"#.to_string())
        );
        assert_eq!(refused("not json").await, (StatusCode::BAD_REQUEST, r#"{"error":"bad json"}"#.to_string()));
    }

    /// An agent with one stopped sandbox `vm-1` that holds an address, and
    /// rules made by a stand-in.
    async fn expose_state() -> (tempfile::TempDir, AppState, Arc<crate::vm::rule_fake::FakeRules>) {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = Manager::new(
            dir.path().to_str().unwrap().to_string(),
            false,
            crate::ipalloc::Cidr { base: 0x0AE7_0000, prefix: 24 },
            0,
            "http://cp".into(),
            "t".into(),
        );
        let rules = crate::vm::rule_fake::install(&mut mgr);
        crate::vm::rule_fake::add_vm(&mgr, "vm-1", 0, "t1").await;
        let state = AppState { mgr, token: "t".into(), node_token: Arc::new(std::sync::RwLock::new(String::new())) };
        (dir, state, rules)
    }

    fn authed_with(body: impl Into<Body>) -> Request {
        Request::builder().header("authorization", "Bearer t").body(body.into()).unwrap()
    }

    async fn text_of(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn test_expose_answer_bytes_and_body_limit() {
        let (_dir, state, rules) = expose_state().await;
        let expose = |body: String| expose_vm(State(state.clone()), Path("vm-1".to_string()), authed_with(body));
        // Every port avoided but one: the answer is that one, byte for byte.
        let avoid: Vec<u16> = (20000..30000).filter(|p| *p != 25000).collect();
        let body = serde_json::json!({ "guest_port": 8080, "avoid": avoid }).to_string();
        assert_eq!(text_of(expose(body).await).await, (StatusCode::OK, r#"{"node_port":25000,"avoid_honored":true}"#.to_string()));
        // The idempotent answer, whatever avoid says.
        let body = r#"{"guest_port":8080,"avoid":[25000]}"#.to_string();
        assert_eq!(text_of(expose(body).await).await, (StatusCode::OK, r#"{"node_port":25000,"avoid_honored":true}"#.to_string()));
        // Nothing left for a new mapping.
        let all: Vec<u16> = (20000..30000).collect();
        let body = serde_json::json!({ "guest_port": 8081, "avoid": all }).to_string();
        assert_eq!(text_of(expose(body).await).await, (StatusCode::CONFLICT, r#"{"error":"ports exhausted"}"#.to_string()));
        // A rule that is not installed.
        rules.fail_ingress.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            text_of(expose(r#"{"guest_port":8082}"#.to_string()).await).await,
            (StatusCode::INTERNAL_SERVER_ERROR, r#"{"error":"ingress rule not installed"}"#.to_string())
        );
        rules.fail_ingress.store(false, std::sync::atomic::Ordering::SeqCst);
        // A full avoid list with generous spacing (about 100 KiB) is read...
        let spaced: Vec<String> = (20000..30000u16).map(|p| p.to_string()).collect();
        let body = format!(r#"{{"guest_port":8083,"prefer":21000,"avoid":[{}]}}"#, spaced.join(",     "));
        assert!(body.len() > 100 * 1024 && body.len() <= EXPOSE_BODY_LIMIT, "{}", body.len());
        assert_eq!(text_of(expose(body).await).await, (StatusCode::OK, r#"{"node_port":21000,"avoid_honored":true}"#.to_string()));
        // ...a longer body is refused.
        let body = format!(r#"{{"guest_port":8084,"avoid":[{}]}}{}"#, "20000", " ".repeat(EXPOSE_BODY_LIMIT));
        assert_eq!(text_of(expose(body).await).await, (StatusCode::BAD_REQUEST, r#"{"error":"bad request"}"#.to_string()));
        // A malformed field reaches the caller as 400 through the handler too.
        let body = r#"{"guest_port":8085,"avoid":"x"}"#.to_string();
        assert_eq!(text_of(expose(body).await).await, (StatusCode::BAD_REQUEST, r#"{"error":"invalid avoid"}"#.to_string()));
    }

    async fn ingress_rebuilt_with(rules: &crate::vm::rule_fake::FakeRules, has: impl Fn(&[(u16, String, u16)]) -> bool) -> bool {
        for _ in 0..500 {
            let found = rules.calls().iter().any(|c| {
                matches!(c, crate::vm::rule_fake::RuleCall::Ingress { members, .. } if has(members))
            });
            if found {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn test_expose_and_unexpose_run_to_their_end_when_the_caller_hangs_up() {
        // Was: the handler future did the work, so a caller that gave up
        // between "port recorded" and "rule installed" left a mapping on the
        // record with no rule (or, for unexpose, a rule with no mapping).
        let (_dir, state, rules) = expose_state().await;
        let id = || Path("vm-1".to_string());

        let held = crate::vm::rule_fake::hold_rule_lock(&state.mgr).await;
        let call = expose_vm(State(state.clone()), id(), authed_with(r#"{"guest_port":8080}"#));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), call).await.is_err(), "the rebuild was held");
        drop(held);
        assert!(
            ingress_rebuilt_with(&rules, |m| m.iter().any(|e| e.2 == 8080)).await,
            "the expose stopped when its caller hung up: {:?}",
            rules.calls()
        );
        let mapped = crate::vm::rule_fake::exposes_of(&state.mgr, "vm-1").await;
        assert_eq!(mapped.len(), 1, "{mapped:?}");

        rules.clear();
        let held = crate::vm::rule_fake::hold_rule_lock(&state.mgr).await;
        let call = unexpose_vm(State(state.clone()), id(), authed_with(r#"{"guest_port":8080}"#));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), call).await.is_err(), "the rebuild was held");
        drop(held);
        assert!(
            ingress_rebuilt_with(&rules, |m| m.is_empty()).await,
            "the unexpose stopped when its caller hung up: {:?}",
            rules.calls()
        );
        assert!(crate::vm::rule_fake::exposes_of(&state.mgr, "vm-1").await.is_empty());
    }
}
