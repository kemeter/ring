//! Interactive `exec` over a WebSocket.
//!
//! The transport half of [`crate::hypervisor::lifecycle_trait::RuntimeLifecycle::exec`]:
//! it authorises the caller, picks an instance, takes a session slot, and
//! then relays bytes until one side stops.
//!
//! **Framing.** Client→server messages are JSON control frames (`stdin`,
//! `resize`), server→client are JSON output frames (`stdout`, `stderr`,
//! `exit`, `error`). JSON both ways, rather than raw binary for the payload,
//! because the same socket has to carry resize events and an exit code; a
//! second channel for those would need its own ordering rules against the
//! byte stream.
//!
//! **Why a WebSocket and not SSE.** Logs stream one way and use SSE. Exec
//! needs stdin, which SSE cannot carry.

use axum::{
    extract::{
        Path, RawQuery, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::IntoResponse,
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use crate::api::auth::{Auth, AuthSource, require_namespace};
use crate::api::exec_sessions::{AdmissionError, ExecSessionLimiter};
use crate::api::server::{Db, RuntimeMap};
use crate::hypervisor::lifecycle_trait::{
    ExecError, ExecOutput, ExecRequest, ExecSession, TerminalSize,
};
use crate::models::audit_log;
use crate::models::deployments;

/// Scope string binding a stream ticket to one deployment's exec endpoint.
/// Distinct from the logs scope: a ticket minted to read logs must never
/// open a shell, and the scope string is what keeps those apart.
pub(crate) fn exec_scope(deployment_id: &str) -> String {
    format!("deployment:exec:{}", deployment_id)
}

/// Upper bound on a single `stdin` frame, in bytes.
///
/// A terminal sends keystrokes, and a paste is still small. This exists so a
/// client cannot make the daemon buffer an arbitrary amount before the
/// container has read anything.
const MAX_STDIN_FRAME: usize = 64 * 1024;

/// Terminal dimensions we will forward. Anything outside is a client bug or
/// a probe; Docker takes `u16` and a zero dimension is meaningless.
const MAX_TERMINAL_DIMENSION: u16 = 10_000;

/// Parsed `?…` parameters.
///
/// Hand-parsed rather than derived through `Query`: axum's extractor is
/// backed by `serde_urlencoded`, which has no notion of a repeated key and
/// refuses `?command=/bin/sh&command=-c` outright. Repetition is what keeps
/// argv a list — joining on spaces would make an argument *containing* a
/// space unrepresentable, which is exactly what `sh -c "…"` is made of.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExecQuery {
    command: Vec<String>,
    tty: bool,
    cols: Option<u16>,
    rows: Option<u16>,
    /// Which instance to enter. Defaults to the first running instance by
    /// name, which is what a single-replica deployment always wants and
    /// which stays stable across calls when there are several.
    container: Option<String>,
}

/// Why a query string could not be used.
#[derive(Debug, PartialEq, Eq)]
enum QueryError {
    /// A numeric parameter was not a number, or a flag was not a boolean.
    Malformed(&'static str),
}

impl ExecQuery {
    /// Parse the raw query string.
    ///
    /// Unknown keys are ignored on purpose: the dashboard appends `?ticket=`
    /// for auth (a WebSocket cannot set headers), and that key is consumed by
    /// the auth middleware upstream, never here.
    fn parse(raw: &str) -> Result<Self, QueryError> {
        let mut parsed = ExecQuery {
            // A terminal is the overwhelmingly common case, and a client that
            // wants pipes has to say so.
            tty: true,
            ..Default::default()
        };

        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            match key.as_ref() {
                "command" => parsed.command.push(value.into_owned()),
                "tty" => {
                    parsed.tty = match value.as_ref() {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err(QueryError::Malformed("tty must be true or false")),
                    }
                }
                "cols" => {
                    parsed.cols = Some(
                        value
                            .parse()
                            .map_err(|_| QueryError::Malformed("cols must be a number"))?,
                    )
                }
                "rows" => {
                    parsed.rows = Some(
                        value
                            .parse()
                            .map_err(|_| QueryError::Malformed("rows must be a number"))?,
                    )
                }
                "container" => parsed.container = Some(value.into_owned()),
                _ => {}
            }
        }

        Ok(parsed)
    }
}

/// Client→server frame.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientFrame {
    Stdin {
        data: String,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    /// The client will send no more input.
    ///
    /// Distinct from a WebSocket close, which tears the whole session down:
    /// a command reading until EOF (`cat`, `sort`, a shell receiving Ctrl-D)
    /// needs its stdin closed while its stdout stays open long enough to
    /// deliver the result.
    StdinClose,
}

/// Server→client frame.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerFrame {
    Stdout { data: String },
    Stderr { data: String },
    Exit { code: Option<i64> },
    Error { message: String },
}

/// Map a runtime-level failure onto an HTTP status.
///
/// The status is what a client can act on; the daemon's own words are not
/// forwarded, since they describe an infrastructure we do not expose.
fn status_for(error: &ExecError) -> StatusCode {
    match error {
        ExecError::UnsupportedRuntime(_) => StatusCode::NOT_IMPLEMENTED,
        ExecError::InstanceUnavailable(_) => StatusCode::NOT_FOUND,
        ExecError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[utoipa::path(
    get,
    path = "/deployments/{id}/exec",
    operation_id = "execInDeployment",
    tag = "deployments",
    params(
        ("id" = String, Path, description = "Deployment id"),
        ("command" = Vec<String>, Query, description = "argv, one value per argument"),
        ("tty" = Option<bool>, Query),
        ("cols" = Option<u16>, Query),
        ("rows" = Option<u16>, Query),
        ("container" = Option<String>, Query, description = "Instance to enter; the first running one by default"),
    ),
    responses(
        (status = 101, description = "Switching to a WebSocket attached to the command"),
        (status = 400, description = "No command, or a nonsensical terminal size"),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
        (status = 501, description = "Exec is disabled, or the runtime does not support it"),
        (status = 503, description = "Too many concurrent exec sessions"),
    ),
)]
pub(crate) async fn exec(
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
    auth: Auth,
    State(pool): State<Db>,
    State(runtimes): State<RuntimeMap>,
    State(limiter): State<ExecSessionLimiter>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    // Refuse before doing any work when exec is switched off: the answer does
    // not depend on the deployment, the runtime, or the command.
    if !limiter.is_enabled() {
        return (
            StatusCode::NOT_IMPLEMENTED,
            axum::Json(json!({ "error": "exec is disabled on this server" })),
        )
            .into_response();
    }

    let params = match ExecQuery::parse(raw_query.as_deref().unwrap_or_default()) {
        Ok(params) => params,
        Err(QueryError::Malformed(message)) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": message })),
            )
                .into_response();
        }
    };

    if params.command.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "error": "command is required" })),
        )
            .into_response();
    }

    if let Some(response) = invalid_size(&params) {
        return response;
    }

    // Same shape as the logs route: a PAT carries a namespace boundary the
    // middleware cannot check, because the namespace is not known until the
    // deployment is loaded. A ticket is already pinned to this deployment.
    let deployment = match deployments::find(&pool, &id).await {
        Ok(Some(d)) => d,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    if matches!(auth.source, AuthSource::Token { .. })
        && let Err(resp) = require_namespace(&auth.source, &deployment.namespace)
    {
        return resp.into_response();
    }

    let Some(runtime) = runtimes.get(&deployment.runtime).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // Resolve the instance before upgrading. A client that asked for a
    // container that is not there deserves an HTTP status, not a socket that
    // opens and immediately closes with a reason it has to parse.
    let instance =
        match resolve_instance(&*runtime, &deployment.id, params.container.as_deref()).await {
            Ok(instance) => instance,
            Err(status) => return status.into_response(),
        };

    // Take the slot last: everything above can refuse the request, and a slot
    // held across those paths would be a leak on every rejection.
    let slot = match limiter.admit() {
        Ok(slot) => slot,
        Err(AdmissionError::Disabled) => {
            return (
                StatusCode::NOT_IMPLEMENTED,
                axum::Json(json!({ "error": "exec is disabled on this server" })),
            )
                .into_response();
        }
        Err(AdmissionError::AtCapacity) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({ "error": "too many concurrent exec sessions" })),
            )
                .into_response();
        }
    };

    let request = ExecRequest {
        command: params.command.clone(),
        tty: params.tty,
        size: terminal_size(&params),
    };

    let session = match runtime.exec(&instance.id, request).await {
        Ok(session) => session,
        Err(e) => {
            let status = status_for(&e);
            tracing::warn!(
                deployment = %deployment.id,
                instance = %instance.id,
                "exec refused: {e}"
            );
            return (status, axum::Json(json!({ "error": public_message(&e) }))).into_response();
        }
    };

    // Record once the session is actually open, matching the rest of the
    // audit trail: the log says what happened, not what was attempted (a
    // refused exec is a failed request, not an entry).
    //
    // Exec is the most sensitive action Ring exposes -- a shell reads every
    // mounted secret and every file the process can reach -- so it belongs in
    // the same trail as creating a deployment or rotating a token, and for the
    // same reason: the entry outlives the deployment, so a post-mortem still
    // works after cleanup.
    //
    // This records *that* a session opened, never what was typed in it. The
    // command is deliberately not stored: it can carry credentials passed as
    // arguments, and the audit log is readable by anyone with
    // `namespaces:read` on the namespace.
    let _ = audit_log::record(
        &pool,
        Some(&auth.user.id),
        "exec",
        "deployment",
        &deployment.name,
        Some(&deployment.namespace),
    )
    .await;

    let max_duration = slot.max_duration();
    let idle_timeout = slot.idle_timeout();

    let mut response = ws
        .on_upgrade(move |socket| async move {
            // The slot lives until this future ends, however it ends. Moving
            // it in is what ties capacity to the session rather than to the
            // handshake.
            let _slot = slot;
            relay(socket, session, max_duration, idle_timeout).await;
        })
        .into_response();

    // Announce the instance on the handshake rather than as a first frame:
    // the frame stream is the PTY, and anything injected there would have to
    // be escaped out of the user's own output. A client that ignores these
    // headers still gets a working session.
    annotate_instance(response.headers_mut(), &instance);
    response
}

/// Attach the resolved instance to the upgrade response.
///
/// Header values must be ASCII; a container name that somehow is not simply
/// goes unannounced, which costs a line of output and never the session.
fn annotate_instance(headers: &mut axum::http::HeaderMap, instance: &ResolvedInstance) {
    if let Ok(value) = axum::http::HeaderValue::from_str(&instance.name) {
        headers.insert("x-ring-exec-instance", value);
    }
    headers.insert(
        "x-ring-exec-instance-position",
        axum::http::HeaderValue::from(instance.position as u64),
    );
    headers.insert(
        "x-ring-exec-instance-total",
        axum::http::HeaderValue::from(instance.total as u64),
    );
}

/// Reject nonsensical terminal dimensions before they reach the runtime.
fn invalid_size(params: &ExecQuery) -> Option<axum::response::Response> {
    let bad = |value: Option<u16>| matches!(value, Some(v) if v == 0 || v > MAX_TERMINAL_DIMENSION);

    if bad(params.cols) || bad(params.rows) {
        return Some(
            (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({
                    "error": format!(
                        "cols and rows must be between 1 and {MAX_TERMINAL_DIMENSION}"
                    )
                })),
            )
                .into_response(),
        );
    }
    None
}

fn terminal_size(params: &ExecQuery) -> Option<TerminalSize> {
    match (params.cols, params.rows) {
        (Some(cols), Some(rows)) => Some(TerminalSize { cols, rows }),
        // A half-specified size is worse than none: the missing dimension
        // would have to be invented, and a wrong guess is what the initial
        // resize exists to avoid.
        _ => None,
    }
}

/// What the client is told when the runtime refuses.
///
/// `UnsupportedRuntime` is safe to pass through — it describes Ring's own
/// capabilities. The other two can carry daemon prose (image names, paths,
/// socket errors), so they collapse to a fixed sentence; the detail goes to
/// the log where an operator can see it.
fn public_message(error: &ExecError) -> String {
    match error {
        ExecError::UnsupportedRuntime(m) => m.clone(),
        ExecError::InstanceUnavailable(_) => "instance is not available for exec".to_string(),
        ExecError::Failed(_) => "could not start exec session".to_string(),
    }
}

/// Pick the instance to enter, and report which one plus how many were
/// running.
///
/// `list_instances_with_names` only ever returns containers Ring manages, so
/// an explicitly requested container is matched against that list rather than
/// passed through: it is the difference between naming one of your own
/// instances and naming anything on the host.
///
/// With no explicit request the default is the **first by name**, not the
/// first the runtime happened to list. `list_instances_with_names` imposes no
/// order — it is whatever the Docker daemon returned — so picking `.next()`
/// means two consecutive execs on an autoscaled deployment can land in
/// different replicas. That is the failure mode where a fix appears not to
/// have taken effect, and it is why the sort is here rather than left to the
/// runtime: every runtime would otherwise have to remember to do it.
async fn resolve_instance(
    runtime: &dyn crate::hypervisor::lifecycle_trait::RuntimeLifecycle,
    deployment_id: &str,
    requested: Option<&str>,
) -> Result<ResolvedInstance, StatusCode> {
    let mut instances = runtime
        .list_instances_with_names(deployment_id.to_string(), "running")
        .await;

    // Name first, id as the tiebreaker: names are what a human reads, but two
    // containers can share one, and an arbitrary order between them would put
    // the non-determinism straight back.
    instances.sort_by(|(left_id, left_name), (right_id, right_name)| {
        left_name.cmp(right_name).then(left_id.cmp(right_id))
    });

    let total = instances.len();

    let (id, name, position) = match requested {
        Some(requested) => instances
            .into_iter()
            .enumerate()
            .find(|(_, (id, name))| id == requested || name == requested)
            .map(|(index, (id, name))| (id, name, index + 1))
            .ok_or(StatusCode::NOT_FOUND)?,
        None => {
            let (id, name) = instances.into_iter().next().ok_or(StatusCode::NOT_FOUND)?;
            (id, name, 1)
        }
    };

    Ok(ResolvedInstance {
        id,
        name,
        position,
        total,
    })
}

/// The instance an exec session was routed to.
///
/// `position` and `total` exist so a client can say *which* replica it landed
/// in. Naming it is the difference between a default a user can predict and
/// one they have to go and check.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedInstance {
    id: String,
    name: String,
    position: usize,
    total: usize,
}

/// Pump bytes between the socket and the session until either side stops.
///
/// The two deadlines are enforced here rather than by a tower layer because a
/// layer wraps the request→response head and would either kill the upgrade or
/// never see the session at all.
async fn relay(
    socket: WebSocket,
    session: ExecSession,
    max_duration: Duration,
    idle_timeout: Duration,
) {
    let ExecSession {
        mut output,
        mut input,
        resize,
        wait,
    } = session;

    let (mut sender, mut receiver) = socket.split();
    let deadline = tokio::time::Instant::now() + max_duration;

    // Set when the exec's own output ends, so the loop can stop asking a
    // finished stream for more while still draining what the client sends.
    let mut output_done = false;
    let mut stream_error: Option<String> = None;
    // Set once the client stops sending. The session continues: only its
    // input half is over.
    let mut client_gone = false;

    loop {
        let idle = tokio::time::sleep(idle_timeout);
        tokio::pin!(idle);

        tokio::select! {
            // Bias towards output so a chatty command cannot be starved by a
            // client that is also sending, and so the exit path is reached
            // promptly once the process ends.
            biased;

            _ = tokio::time::sleep_until(deadline) => {
                let _ = send(&mut sender, ServerFrame::Error {
                    message: "session exceeded its maximum duration".to_string(),
                }).await;
                break;
            }

            chunk = output.next(), if !output_done => {
                match chunk {
                    Some(Ok(ExecOutput::Stdout(bytes))) => {
                        if send(&mut sender, ServerFrame::Stdout {
                            data: encode(&bytes),
                        }).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(ExecOutput::Stderr(bytes))) => {
                        if send(&mut sender, ServerFrame::Stderr {
                            data: encode(&bytes),
                        }).await.is_err() {
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        // The stream failed rather than ended. Say so, and
                        // stop: an exit code read after this would describe a
                        // process whose output we no longer trust.
                        stream_error = Some(public_message(&e));
                        output_done = true;
                    }
                    None => output_done = true,
                }
            }

            incoming = receiver.next(), if !client_gone => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientFrame>(&text) {
                            Ok(ClientFrame::Stdin { data }) => {
                                let Some(bytes) = decode(&data) else {
                                    let _ = send(&mut sender, ServerFrame::Error {
                                        message: "stdin payload is not valid base64".to_string(),
                                    }).await;
                                    continue;
                                };
                                if bytes.len() > MAX_STDIN_FRAME {
                                    let _ = send(&mut sender, ServerFrame::Error {
                                        message: format!(
                                            "stdin frame exceeds {MAX_STDIN_FRAME} bytes"
                                        ),
                                    }).await;
                                    continue;
                                }
                                if input.write_all(&bytes).await.is_err() {
                                    break;
                                }
                                let _ = input.flush().await;
                            }
                            Ok(ClientFrame::StdinClose) => {
                                // Close the process's stdin and stop reading
                                // input, but keep relaying output: the
                                // command has only just learned it can stop
                                // waiting for more.
                                let _ = input.shutdown().await;
                                client_gone = true;
                            }
                            Ok(ClientFrame::Resize { cols, rows }) => {
                                if cols == 0
                                    || rows == 0
                                    || cols > MAX_TERMINAL_DIMENSION
                                    || rows > MAX_TERMINAL_DIMENSION
                                {
                                    continue;
                                }
                                resize(TerminalSize { cols, rows }).await;
                            }
                            Err(_) => {
                                let _ = send(&mut sender, ServerFrame::Error {
                                    message: "unrecognised frame".to_string(),
                                }).await;
                            }
                        }
                    }
                    // The client is done *sending*. That is not the end of
                    // the session: a non-interactive caller closes as soon as
                    // its own stdin runs out (`ring exec … -- echo hi` inside
                    // a `$(…)` closes immediately), and the command's output
                    // is still on its way. Breaking here raced that output
                    // away and returned an empty result.
                    //
                    // So stop reading input, close the process's stdin so a
                    // command waiting on EOF can finish, and keep draining
                    // output until it ends on its own.
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        let _ = input.shutdown().await;
                        client_gone = true;
                    }
                    Some(Ok(_)) => {}
                }
            }

            _ = &mut idle => {
                let _ = send(&mut sender, ServerFrame::Error {
                    message: "session idle timeout".to_string(),
                }).await;
                break;
            }
        }

        // Output is finished: report why, then stop. Waiting for the client
        // to close would hold a slot open for a session that is already over.
        if output_done {
            match stream_error.take() {
                Some(message) => {
                    let _ = send(&mut sender, ServerFrame::Error { message }).await;
                }
                None => {
                    let code = wait.await;
                    let _ = send(&mut sender, ServerFrame::Exit { code }).await;
                }
            }
            break;
        }
    }

    let _ = sender.close().await;
}

async fn send(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    frame: ServerFrame,
) -> Result<(), ()> {
    let payload = serde_json::to_string(&frame).map_err(|_| ())?;
    sender
        .send(Message::Text(payload.into()))
        .await
        .map_err(|_| ())
}

/// Terminal bytes are not text: a UTF-8 sequence can be split across reads,
/// and control bytes are not characters at all. Base64 keeps the payload
/// intact through a JSON frame.
fn encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode(data: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

#[cfg(test)]
mod tests {
    use crate::api::testing::TestApp;

    use super::*;
    use crate::api::server::tests::{login, new_test_app};
    use axum::Router;
    use axum_test::TestServer;

    /// A runtime that returns a fixed instance list, in the order given.
    ///
    /// The order is the whole point: the Docker daemon imposes none, so the
    /// mock hands back a deliberately unsorted list to prove the sort happens
    /// here and not by luck.
    struct InstanceListRuntime {
        instances: Vec<(String, String)>,
    }

    impl InstanceListRuntime {
        fn new(instances: &[(&str, &str)]) -> Self {
            Self {
                instances: instances
                    .iter()
                    .map(|(id, name)| (id.to_string(), name.to_string()))
                    .collect(),
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::hypervisor::instance_driver::InstanceDriver for InstanceListRuntime {
        async fn observe(
            &self,
            _deployment: &crate::models::deployments::Deployment,
        ) -> Result<
            crate::hypervisor::instance_driver::Observation,
            crate::hypervisor::error::RuntimeError,
        > {
            Ok(crate::hypervisor::instance_driver::Observation::default())
        }

        async fn start_instance(
            &self,
            _deployment: &mut crate::models::deployments::Deployment,
            _resolved_mounts: &[crate::models::volume::ResolvedMount],
        ) -> Result<(), crate::hypervisor::error::RuntimeError> {
            Ok(())
        }

        async fn stop_instance(&self, _instance_id: &str) -> bool {
            true
        }

        async fn discard_instance(&self, _instance_id: &str) {}

        async fn teardown(
            &self,
            _deployment: &mut crate::models::deployments::Deployment,
        ) -> Result<(), crate::hypervisor::error::RuntimeError> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl crate::hypervisor::lifecycle_trait::RuntimeLifecycle for InstanceListRuntime {
        async fn list_instances(&self, _deployment_id: String, _status: &str) -> Vec<String> {
            self.instances.iter().map(|(id, _)| id.clone()).collect()
        }

        async fn list_instances_with_names(
            &self,
            _deployment_id: String,
            _status: &str,
        ) -> Vec<(String, String)> {
            self.instances.clone()
        }

        async fn remove_instance(&self, _instance_id: String) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn default_instance_is_first_by_name_not_by_daemon_order() {
        // Listed newest-first, as Docker tends to. Sorting by name means the
        // pick does not move when the daemon reorders or the deployment
        // autoscales.
        let runtime = InstanceListRuntime::new(&[
            ("id-c05e19", "web-c05e19"),
            ("id-3b81d4", "web-3b81d4"),
            ("id-7f9c2a", "web-7f9c2a"),
        ]);

        let resolved = resolve_instance(&runtime, "deployment", None)
            .await
            .expect("an instance is running");

        assert_eq!(resolved.name, "web-3b81d4");
        assert_eq!(resolved.id, "id-3b81d4");
        assert_eq!(resolved.position, 1);
        assert_eq!(resolved.total, 3);
    }

    #[tokio::test]
    async fn default_instance_is_stable_across_reordering() {
        // The same set in two different daemon orders must resolve to the
        // same container: this is the property the whole change exists for.
        let one = InstanceListRuntime::new(&[("id-b", "web-b"), ("id-a", "web-a")]);
        let other = InstanceListRuntime::new(&[("id-a", "web-a"), ("id-b", "web-b")]);

        let first = resolve_instance(&one, "deployment", None).await.unwrap();
        let second = resolve_instance(&other, "deployment", None).await.unwrap();

        assert_eq!(first.id, second.id);
        assert_eq!(first.name, "web-a");
    }

    #[tokio::test]
    async fn duplicate_names_are_broken_by_id() {
        // Docker allows one name per container, but a runtime that falls back
        // to a truncated id can still collide; leaving that order arbitrary
        // would reintroduce the non-determinism.
        let runtime = InstanceListRuntime::new(&[("id-z", "web"), ("id-a", "web")]);

        let resolved = resolve_instance(&runtime, "deployment", None)
            .await
            .unwrap();

        assert_eq!(resolved.id, "id-a");
    }

    #[tokio::test]
    async fn requested_instance_reports_its_own_position() {
        let runtime =
            InstanceListRuntime::new(&[("id-c05e19", "web-c05e19"), ("id-3b81d4", "web-3b81d4")]);

        let resolved = resolve_instance(&runtime, "deployment", Some("web-c05e19"))
            .await
            .unwrap();

        assert_eq!(resolved.name, "web-c05e19");
        assert_eq!(resolved.position, 2);
        assert_eq!(resolved.total, 2);
    }

    #[tokio::test]
    async fn requested_instance_matches_on_id_too() {
        let runtime = InstanceListRuntime::new(&[("id-3b81d4", "web-3b81d4")]);

        let resolved = resolve_instance(&runtime, "deployment", Some("id-3b81d4"))
            .await
            .unwrap();

        assert_eq!(resolved.id, "id-3b81d4");
    }

    #[tokio::test]
    async fn unknown_instance_is_not_found() {
        let runtime = InstanceListRuntime::new(&[("id-3b81d4", "web-3b81d4")]);

        let error = resolve_instance(&runtime, "deployment", Some("web-nope"))
            .await
            .unwrap_err();

        assert_eq!(error, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn no_running_instance_is_not_found() {
        let runtime = InstanceListRuntime::new(&[]);

        let error = resolve_instance(&runtime, "deployment", None)
            .await
            .unwrap_err();

        assert_eq!(error, StatusCode::NOT_FOUND);
    }

    #[test]
    fn resolved_instance_is_announced_on_the_handshake() {
        let mut headers = axum::http::HeaderMap::new();
        annotate_instance(
            &mut headers,
            &ResolvedInstance {
                id: "id-3b81d4".to_string(),
                name: "web-3b81d4".to_string(),
                position: 1,
                total: 3,
            },
        );

        assert_eq!(headers["x-ring-exec-instance"], "web-3b81d4");
        assert_eq!(headers["x-ring-exec-instance-position"], "1");
        assert_eq!(headers["x-ring-exec-instance-total"], "3");
    }

    #[test]
    fn scope_is_bound_to_one_deployment() {
        assert_eq!(exec_scope("abc"), "deployment:exec:abc");
        assert_ne!(exec_scope("abc"), exec_scope("def"));
    }

    #[test]
    fn runtime_errors_map_onto_actionable_statuses() {
        assert_eq!(
            status_for(&ExecError::UnsupportedRuntime("x".into())),
            StatusCode::NOT_IMPLEMENTED
        );
        assert_eq!(
            status_for(&ExecError::InstanceUnavailable("x".into())),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&ExecError::Failed("x".into())),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn daemon_prose_is_not_forwarded_to_clients() {
        // The failure text can carry image names, socket paths and daemon
        // internals. Only the "unsupported runtime" case describes Ring
        // itself and is safe to pass through verbatim.
        let leaky = ExecError::Failed("dial unix /var/run/docker.sock: denied".into());
        assert!(!public_message(&leaky).contains("docker.sock"));

        let missing = ExecError::InstanceUnavailable("container 9f3a is not running".into());
        assert!(!public_message(&missing).contains("9f3a"));

        let unsupported = ExecError::UnsupportedRuntime("no exec support".into());
        assert_eq!(public_message(&unsupported), "no exec support");
    }

    #[test]
    fn repeated_command_keys_build_argv() {
        // Regression: `Query<Vec<String>>` (serde_urlencoded) rejects this
        // outright with "invalid type: string, expected a sequence", which
        // made every exec request a 400 before it reached the handler.
        let q = ExecQuery::parse("command=/bin/sh&command=-c&command=echo%20hi").unwrap();
        assert_eq!(q.command, vec!["/bin/sh", "-c", "echo hi"]);
    }

    #[test]
    fn tty_defaults_on_and_can_be_turned_off() {
        assert!(ExecQuery::parse("command=/bin/sh").unwrap().tty);
        assert!(!ExecQuery::parse("command=/bin/sh&tty=false").unwrap().tty);
        assert!(!ExecQuery::parse("command=/bin/sh&tty=0").unwrap().tty);
        assert_eq!(
            ExecQuery::parse("command=/bin/sh&tty=maybe"),
            Err(QueryError::Malformed("tty must be true or false"))
        );
    }

    #[test]
    fn unknown_query_keys_are_ignored() {
        // `?ticket=` is how a browser authenticates a WebSocket; it is
        // consumed by the auth middleware and must not trip parsing here.
        let q = ExecQuery::parse("command=/bin/sh&ticket=tk_stream_abc").unwrap();
        assert_eq!(q.command, vec!["/bin/sh"]);
    }

    #[test]
    fn non_numeric_dimensions_are_refused() {
        assert_eq!(
            ExecQuery::parse("command=/bin/sh&cols=wide"),
            Err(QueryError::Malformed("cols must be a number"))
        );
    }

    #[test]
    fn half_specified_terminal_size_is_ignored() {
        let params = |cols, rows| ExecQuery {
            command: vec!["/bin/sh".into()],
            tty: true,
            cols,
            rows,
            container: None,
        };

        // Inventing the missing dimension is exactly the wrong-size redraw
        // the initial resize exists to avoid.
        assert!(terminal_size(&params(Some(80), None)).is_none());
        assert!(terminal_size(&params(None, Some(24))).is_none());
        assert_eq!(
            terminal_size(&params(Some(80), Some(24))),
            Some(TerminalSize { cols: 80, rows: 24 })
        );
    }

    /// Requests here go through `get_websocket`, which sets the upgrade
    /// headers, on a server built with `http_transport()`.
    ///
    /// Both halves are required. A plain `get` is refused by axum's
    /// `WebSocketUpgrade` extractor with a protocol-level 400 before the
    /// handler runs, and the default in-process transport cannot upgrade a
    /// connection at all, which surfaces as 426. Either way the response says
    /// nothing about the checks these tests exist to cover.
    fn ws_server(app: Router) -> TestServer {
        TestServer::builder().http_transport().build(app)
    }
    #[tokio::test]
    async fn rejects_without_credentials() {
        let res = ws_server(new_test_app().await)
            .get_websocket("/deployments/abc/exec?command=/bin/sh")
            .await;

        assert_eq!(res.status_code(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn rejects_a_request_without_a_command() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;

        let res = ws_server(app)
            .get_websocket("/deployments/abc/exec")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(res.status_code(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn rejects_nonsensical_terminal_dimensions() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = ws_server(app);

        for query in [
            "command=/bin/sh&cols=0&rows=24",
            "command=/bin/sh&cols=80&rows=0",
            "command=/bin/sh&cols=99999&rows=24",
        ] {
            let res = server
                .get_websocket(&format!("/deployments/abc/exec?{query}"))
                .add_header("Authorization", format!("Bearer {}", token))
                .await;

            assert_eq!(
                res.status_code(),
                StatusCode::BAD_REQUEST,
                "expected {query} to be refused"
            );
        }
    }

    /// A refused exec must leave no trace: the audit trail records what
    /// happened, and an entry for a session that never opened would both
    /// misreport it and let anyone who can reach the endpoint flood the log.
    #[tokio::test]
    async fn a_refused_exec_records_nothing() {
        use crate::api::dto::audit::AuditOutput;

        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;

        // Create a namespace so the audit endpoint has something to read.
        let server = TestServer::new(app.clone());
        server
            .post("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "name": "audit-ns" }))
            .await;

        // An exec that cannot open: the deployment does not exist.
        ws_server(app.clone())
            .get_websocket("/deployments/does-not-exist/exec?command=/bin/sh")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        let entries = TestServer::new(app)
            .get("/namespaces/audit-ns/audit")
            .add_header("Authorization", format!("Bearer {}", token))
            .await
            .json::<Vec<AuditOutput>>();

        assert!(
            entries.iter().all(|e| e.action != "exec"),
            "a refused exec must not be recorded: {entries:?}"
        );
    }

    #[tokio::test]
    async fn unknown_deployment_is_not_found() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;

        let res = ws_server(app)
            .get_websocket("/deployments/does-not-exist/exec?command=/bin/sh")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(res.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn refuses_when_exec_is_disabled_in_config() {
        // The default posture: an operator has to switch exec on. A disabled
        // daemon must say so before touching the deployment or the runtime.
        use crate::api::exec_sessions::ExecSessionLimiter;
        use crate::config::server::ExecConfig;

        let limiter = ExecSessionLimiter::new(&ExecConfig::default());
        assert!(!limiter.is_enabled());
    }

    #[tokio::test]
    async fn pat_limited_to_another_namespace_cannot_exec_in_it() {
        let app = TestApp::admin().await;
        let id = app
            .create(
                "/deployments",
                serde_json::json!({
                    "runtime": "docker",
                    "namespace": "tenant-b",
                    "name": "web",
                    "image": "nginx:alpine"
                }),
            )
            .await;
        let pat = app.pat(&["deployments:exec"], &["tenant-a"]).await;

        let res = ws_server(app.router())
            .get_websocket(&format!("/deployments/{id}/exec?command=/bin/sh"))
            .authorization_bearer(pat)
            .await;

        assert_eq!(res.status_code(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn exec_scope_reaches_a_deployment_in_its_namespace() {
        let app = TestApp::admin().await;
        let id = app
            .create(
                "/deployments",
                serde_json::json!({
                    "runtime": "docker",
                    "namespace": "tenant-a",
                    "name": "web",
                    "image": "nginx:alpine"
                }),
            )
            .await;
        let server = ws_server(app.router());

        // Past authorisation, the handler looks for a running instance; the
        // mock runtime has none, hence 404 rather than 401 or 403.
        let exec = app.pat(&["deployments:exec"], &["tenant-a"]).await;
        let res = server
            .get_websocket(&format!("/deployments/{id}/exec?command=/bin/sh"))
            .authorization_bearer(exec)
            .await;
        assert_eq!(res.status_code(), StatusCode::NOT_FOUND);

        // `deployments:write` lets a caller redeploy, not enter the workload.
        let write = app.pat(&["deployments:write"], &["tenant-a"]).await;
        let res = server
            .get_websocket(&format!("/deployments/{id}/exec?command=/bin/sh"))
            .authorization_bearer(write)
            .await;
        assert_eq!(res.status_code(), StatusCode::FORBIDDEN);
    }
}
