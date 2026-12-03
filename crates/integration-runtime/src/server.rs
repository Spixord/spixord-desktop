use crate::auth::AuthClient;
use crate::config::RuntimeConfig;
use crate::jobs::ToolRegistry;
use axum::{
    Json, Router,
    body::Body,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{
        HeaderMap, StatusCode,
        header::{HOST, ORIGIN},
    },
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use integration_protocol::{
    ClientMessage, PROTOCOL_VERSION, ProtocolError, ServerMessage, decode_frame, encode_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::{net::TcpListener, time::timeout};
use uuid::Uuid;

const MAX_WS_MESSAGE_BYTES: usize = 384 * 1024 * 1024;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

pub type ShowWindow = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct AppState {
    config: Arc<RuntimeConfig>,
    auth: Arc<AuthClient>,
    runtime_instance_id: String,
    tools: Arc<ToolRegistry>,
    capabilities: Arc<Vec<String>>,
    show_window: ShowWindow,
}

#[derive(Serialize)]
struct HealthResponse {
    ok: bool,
    protocol_version: u16,
    runtime_version: &'static str,
    runtime_instance_id: String,
}

/// Never bind to 0.0.0.0 or a LAN interface. The runtime is local-only.
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await
}

/// Asks the instance that already owns `port` to show its window.
pub async fn show_running_instance(port: u16) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    client
        .post(format!("http://127.0.0.1:{port}/v1/show"))
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
}

pub async fn run(
    listener: TcpListener,
    config: RuntimeConfig,
    auth: Arc<AuthClient>,
    tools: ToolRegistry,
    show_window: ShowWindow,
) -> anyhow::Result<()> {
    let mut capabilities: Vec<String> = ["runtime.ping", "runtime.echo", "runtime.info", "job.run"]
        .map(String::from)
        .into();
    capabilities.extend(tools.capabilities());

    let state = AppState {
        config: Arc::new(config),
        auth,
        runtime_instance_id: Uuid::new_v4().to_string(),
        tools: Arc::new(tools),
        capabilities: Arc::new(capabilities),
        show_window,
    };

    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/session", get(websocket_handler))
        .route("/v1/show", post(show))
        .with_state(state);

    axum::serve(listener, app).await?;
    Ok(())
}

// Browsers always send Origin on a POST, so this only accepts local processes.
async fn show(State(state): State<AppState>, headers: HeaderMap) -> StatusCode {
    if !host_is_local(&headers, state.config.port) || headers.contains_key(ORIGIN) {
        return StatusCode::FORBIDDEN;
    }
    (state.show_window)();
    StatusCode::NO_CONTENT
}

async fn health(State(state): State<AppState>, headers: HeaderMap) -> Response<Body> {
    if !host_is_local(&headers, state.config.port) {
        return (StatusCode::FORBIDDEN, "invalid host").into_response();
    }

    // Command-line health checks have no Origin. Browser callers must be allowlisted.
    if let Some(origin) = headers.get(ORIGIN).and_then(|value| value.to_str().ok()) {
        if !state.config.allowed_origins.contains(origin) {
            return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
        }
    }

    Json(HealthResponse {
        ok: true,
        protocol_version: PROTOCOL_VERSION,
        runtime_version: env!("CARGO_PKG_VERSION"),
        runtime_instance_id: state.runtime_instance_id.clone(),
    })
    .into_response()
}

async fn websocket_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Response {
    if !host_is_local(&headers, state.config.port) {
        return (StatusCode::FORBIDDEN, "invalid host").into_response();
    }

    let origin = headers.get(ORIGIN).and_then(|value| value.to_str().ok());

    let Some(origin) = origin else {
        return (StatusCode::FORBIDDEN, "origin header required").into_response();
    };

    if !state.config.allowed_origins.contains(origin) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }

    websocket
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

fn host_is_local(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers.get(HOST).and_then(|value| value.to_str().ok()) else {
        return false;
    };

    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let first_message = match timeout(HELLO_TIMEOUT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => text,
        _ => {
            close_socket(&mut socket).await;
            return;
        }
    };

    let hello = match serde_json::from_str::<ClientMessage>(first_message.as_str()) {
        Ok(ClientMessage::Hello {
            protocol_version,
            pairing_token,
            client_instance_id: _,
        }) => {
            if protocol_version != PROTOCOL_VERSION {
                close_socket(&mut socket).await;
                return;
            }
            if !state.auth.redeem_link(&pairing_token).await {
                close_socket(&mut socket).await;
                return;
            }
            true
        }
        _ => false,
    };

    if !hello {
        close_socket(&mut socket).await;
        return;
    }

    let session_id = Uuid::new_v4().to_string();
    let hello_ack = ServerMessage::HelloAck {
        protocol_version: PROTOCOL_VERSION,
        runtime_version: env!("CARGO_PKG_VERSION").to_owned(),
        runtime_instance_id: state.runtime_instance_id.clone(),
        session_id,
        capabilities: state.capabilities.to_vec(),
    };

    if send_message(&mut socket, &hello_ack).await.is_err() {
        return;
    }

    let connected_event = ServerMessage::Event {
        name: "runtime.connected".to_owned(),
        payload: json!({
            "message": "Artemis is connected to the Spixord Integration Runtime",
            "runtime_instance_id": state.runtime_instance_id,
        }),
    };

    if send_message(&mut socket, &connected_event).await.is_err() {
        return;
    }

    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Message>(16);

    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });

    // Dropping the set on disconnect aborts running requests; jobs' child processes are killed.
    let mut tasks = JoinSet::new();

    let mut account = state.auth.account();

    loop {
        let message = tokio::select! {
            // Signing out in the desktop app ends every open session.
            _ = account.wait_for(Option::is_none) => break,
            message = stream.next() => match message {
                Some(Ok(message)) => message,
                _ => break,
            },
        };

        let request =
            match message {
                Message::Text(text) => match serde_json::from_str::<ClientMessage>(text.as_str()) {
                    Ok(ClientMessage::Request {
                        request_id,
                        command,
                        payload,
                    }) => Some((request_id, command, payload, Vec::new())),
                    Ok(ClientMessage::Hello { .. }) => {
                        let _ = tx
                            .send(protocol_error(
                                "hello_already_completed",
                                "hello may only be sent once",
                            ))
                            .await;
                        None
                    }
                    Err(error) => {
                        let _ = tx
                            .send(protocol_error("invalid_json_message", &error.to_string()))
                            .await;
                        None
                    }
                },
                Message::Binary(bytes) => {
                    let parsed = decode_frame(&bytes).and_then(|(header, body)| {
                        match serde_json::from_slice::<ClientMessage>(header).ok()? {
                            ClientMessage::Request {
                                request_id,
                                command,
                                payload,
                            } => Some((request_id, command, payload, body.to_vec())),
                            ClientMessage::Hello { .. } => None,
                        }
                    });
                    if parsed.is_none() {
                        let _ = tx
                            .send(protocol_error(
                                "invalid_binary_frame",
                                "malformed binary frame",
                            ))
                            .await;
                    }
                    parsed
                }
                Message::Close(_) => break,
                // Pings are answered by the WebSocket layer.
                Message::Ping(_) | Message::Pong(_) => None,
            };

        if let Some((request_id, command, payload, body)) = request {
            tasks.spawn(run_request(
                state.clone(),
                tx.clone(),
                request_id,
                command,
                payload,
                body,
            ));
        }
    }

    writer.abort();
}

fn protocol_error(code: &str, message: &str) -> Message {
    let event = ServerMessage::Event {
        name: "protocol.error".to_owned(),
        payload: json!({ "code": code, "message": message }),
    };
    Message::Text(serde_json::to_string(&event).unwrap_or_default().into())
}

async fn run_request(
    state: AppState,
    tx: mpsc::Sender<Message>,
    request_id: String,
    command: String,
    payload: Value,
    body: Vec<u8>,
) {
    let (response, out_body) = dispatch_request(request_id, &command, payload, body, &state).await;

    let message = match out_body {
        Some(bytes) => encode_frame(&response, &bytes).map(|frame| Message::Binary(frame.into())),
        None => serde_json::to_string(&response).map(|text| Message::Text(text.into())),
    };

    if let Ok(message) = message {
        let _ = tx.send(message).await;
    }
}
#[derive(Deserialize)]
struct JobRequest {
    tool: String,
}

type RequestResult = Result<(Value, Option<Vec<u8>>), ProtocolError>;

async fn dispatch_request(
    request_id: String,
    command: &str,
    payload: Value,
    body: Vec<u8>,
    state: &AppState,
) -> (ServerMessage, Option<Vec<u8>>) {
    let result: RequestResult = match command {
        "runtime.ping" => Ok((
            json!({
                "pong": true,
                "timestamp_ms": now_unix_ms(),
                "runtime_instance_id": state.runtime_instance_id,
            }),
            None,
        )),
        "runtime.echo" => Ok((payload, None)),
        "runtime.info" => Ok((
            json!({
                "runtime_version": env!("CARGO_PKG_VERSION"),
                "protocol_version": PROTOCOL_VERSION,
                "runtime_instance_id": state.runtime_instance_id,
                "capabilities": state.capabilities.as_slice(),
            }),
            None,
        )),
        "job.run" => run_job(state, payload, body).await,
        _ => Err(ProtocolError {
            code: "unknown_command".to_owned(),
            message: format!("Unsupported runtime command: {command}"),
        }),
    };

    match result {
        Ok((payload, body)) => (
            ServerMessage::Response {
                request_id,
                ok: true,
                payload: Some(payload),
                error: None,
            },
            body,
        ),
        Err(error) => (
            ServerMessage::Response {
                request_id,
                ok: false,
                payload: None,
                error: Some(error),
            },
            None,
        ),
    }
}

async fn run_job(state: &AppState, payload: Value, body: Vec<u8>) -> RequestResult {
    let request: JobRequest = serde_json::from_value(payload).map_err(|e| ProtocolError {
        code: "invalid_payload".to_owned(),
        message: e.to_string(),
    })?;

    let output = state.tools.run(&request.tool, &body).await?;
    Ok((output.info, Some(output.body)))
}

async fn send_message(socket: &mut WebSocket, message: &ServerMessage) -> Result<(), ()> {
    let text = serde_json::to_string(message).map_err(|_| ())?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

async fn close_socket(socket: &mut WebSocket) {
    let _ = socket.send(Message::Close(None)).await;
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
