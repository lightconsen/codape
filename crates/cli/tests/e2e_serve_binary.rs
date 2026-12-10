//! `codape serve` through the real binary: start the daemon subcommand, accept
//! a WebSocket client, authenticate it, and answer a query with the configured
//! provider.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/cli has a parent")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn start_static_provider() -> (Child, String) {
    let responses = workspace_root().join("tests/responses.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_static-anthropic-server"))
        .args([
            "--port",
            "0",
            "--responses",
            responses.to_str().expect("responses path"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn static provider");

    let stderr = child.stderr.take().expect("server stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut announced = false;
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !announced && let Some(address) = line.split("listening on ").nth(1) {
                let _ = tx.send(address.trim().to_string());
                announced = true;
            }
        }
    });
    let address = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("static provider did not announce its address");
    (child, format!("http://{address}"))
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
}

/// Serializes the spawned-server tests in this binary.
///
/// `free_port` releases its probe socket before the daemon binds the port, so
/// two tests running at once can be handed the same number: the second
/// client then connects to the *first* test's server and sees its session
/// already at `sess_1` — `sessions_survive_a_restart_without_reusing_an_id`
/// failed exactly that way on an instrumented CI run. Each test here is a
/// few seconds of subprocess work, so serializing costs nothing a build
/// would miss.
static SERVE_PORT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn connect(port: u16) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            let url = format!("ws://127.0.0.1:{port}");
            let (ws, _) = tokio_tungstenite::client_async(url, stream)
                .await
                .expect("websocket handshake");
            return ws;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the serve subcommand never listened on port {port}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn recv_text(ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) -> String {
    let message = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .expect("ws recv timeout")
        .expect("ws closed")
        .expect("ws error");
    match message {
        Message::Text(text) => text.to_string(),
        other => panic!("expected text, got {other:?}"),
    }
}

#[tokio::test]
async fn serve_authenticates_and_answers_a_query() {
    // See `SERVE_PORT_LOCK`: the port-probe race this guards against.
    let _port_guard = SERVE_PORT_LOCK.lock().await;
    let (mut provider, base_url) = start_static_provider();
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");
    let port = free_port();

    let mut server = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args(["serve", "--port", &port.to_string()])
        .current_dir(workspace.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", config_home.path())
        .env("CODAPE_API_KEYS", "test-key")
        .env("CODAPE_SERVER_NO_PERSIST", "1")
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codape serve");

    let mut ws = connect(port).await;

    // Authenticate.
    ws.send(Message::Text(
        serde_json::json!({"token": "test-key"}).to_string().into(),
    ))
    .await
    .expect("auth send");
    let auth: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("auth json");
    let session_id = auth["session_id"].as_str().expect("session id").to_string();
    assert_ne!(session_id, "", "the server returned an empty session id");
    let ready: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("ready json");
    assert_eq!(ready["event"], "session_ready");

    // Ask a question and collect the streamed answer.
    ws.send(Message::Text(
        serde_json::json!({"id": "req_1", "type": "query", "content": "hello"})
            .to_string()
            .into(),
    ))
    .await
    .expect("query send");

    let mut answer = String::new();
    loop {
        let text = recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).expect("frame");
        assert_eq!(frame["id"], "req_1");
        match frame["type"].as_str().expect("type") {
            "stream_chunk" => answer.push_str(frame["chunk"].as_str().unwrap_or_default()),
            "query_done" => {
                assert_eq!(frame["reason"], "completed");
                break;
            }
            other => panic!("unexpected frame {other}: {frame}"),
        }
    }

    assert!(
        answer.starts_with("Hello!"),
        "the served query did not answer: {answer}"
    );

    // A second client gets its own session; reusing the id would let one
    // connection read or continue another person's conversation.
    drop(ws);
    let mut second = connect(port).await;
    second
        .send(Message::Text(
            serde_json::json!({"token": "test-key"}).to_string().into(),
        ))
        .await
        .expect("second auth send");
    let second_auth: serde_json::Value =
        serde_json::from_str(&recv_text(&mut second).await).expect("second auth json");
    let second_session = second_auth["session_id"]
        .as_str()
        .expect("second session id");
    assert_ne!(
        second_session, session_id,
        "two connections shared one session id"
    );
    let second_ready: serde_json::Value =
        serde_json::from_str(&recv_text(&mut second).await).expect("second ready json");
    assert_eq!(second_ready["event"], "session_ready");
    drop(second);
    let _ = server.kill();
    let _ = server.wait();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// Start a daemon with a session store and return the child plus its port.
fn spawn_serve(
    workspace: &std::path::Path,
    home: &std::path::Path,
    base_url: &str,
    port: u16,
    persist_path: &std::path::Path,
) -> Child {
    serve_command(workspace, home, base_url, port, persist_path)
        .spawn()
        .expect("spawn codape serve")
}

/// A daemon that also loads JavaScript mods, on the same opt-in the CLI uses.
fn spawn_serve_with_mods(
    workspace: &std::path::Path,
    home: &std::path::Path,
    base_url: &str,
    port: u16,
    persist_path: &std::path::Path,
    mods: &std::path::Path,
) -> Child {
    let mut command = serve_command(workspace, home, base_url, port, persist_path);
    command.env("CODAPE_MODS", "1").env("CODAPE_MODS_DIR", mods);
    command.spawn().expect("spawn codape serve with mods")
}

fn serve_command(
    workspace: &std::path::Path,
    home: &std::path::Path,
    base_url: &str,
    port: u16,
    persist_path: &std::path::Path,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codape"));
    command
        .args(["serve", "--port", &port.to_string()])
        .current_dir(workspace)
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", home)
        .env("CODAPE_API_KEYS", "test-key")
        .env("CODAPE_SERVER_PERSIST_PATH", persist_path)
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

async fn authenticate(
    port: u16,
) -> (
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    String,
) {
    let mut ws = connect(port).await;
    ws.send(Message::Text(
        serde_json::json!({"token": "test-key"}).to_string().into(),
    ))
    .await
    .expect("auth send");
    let auth: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("auth json");
    let session_id = auth["session_id"].as_str().expect("session id").to_string();
    let ready: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("ready json");
    assert_eq!(ready["event"], "session_ready");
    (ws, session_id)
}

/// Sessions survive a restart, and the restarted server does not reuse a
/// restored session id.
///
/// The daemon persists each session when it is created. On the next start it
/// restores them and resumes its id counter past the highest restored id —
/// without that, the first client of the new process would be handed
/// `sess_1` and silently take over the earlier session.
#[tokio::test]
async fn sessions_survive_a_restart_without_reusing_an_id() {
    // See `SERVE_PORT_LOCK`: the port-probe race this guards against.
    let _port_guard = SERVE_PORT_LOCK.lock().await;
    let (mut provider, base_url) = start_static_provider();
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");
    let store = config_home.path().join("server-sessions.db");

    let first_port = free_port();
    let mut first = spawn_serve(
        workspace.path(),
        config_home.path(),
        &base_url,
        first_port,
        &store,
    );
    let (ws, first_session) = authenticate(first_port).await;
    assert_eq!(first_session, "sess_1", "the first session id changed");
    drop(ws);
    let _ = first.kill();
    let _ = first.wait();
    assert!(store.exists(), "the daemon wrote no session store");

    let second_port = free_port();
    let mut second = spawn_serve(
        workspace.path(),
        config_home.path(),
        &base_url,
        second_port,
        &store,
    );
    let (_ws, second_session) = authenticate(second_port).await;
    assert_ne!(
        second_session, first_session,
        "the restarted server reused a restored session id"
    );
    assert_eq!(
        second_session, "sess_2",
        "the id counter did not resume past the restored session"
    );

    let _ = second.kill();
    let _ = second.wait();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// Authenticate with a full auth frame, returning the socket and the ack.
async fn authenticate_with(
    port: u16,
    frame: &serde_json::Value,
) -> (
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    serde_json::Value,
) {
    let mut ws = connect(port).await;
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .expect("auth send");
    let ack: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("auth json");
    let ready: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("ready json");
    assert_eq!(ready["event"], "session_ready");
    (ws, ack)
}

/// Read frames until one has the given `type`.
async fn read_until(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    kind: &str,
) -> serde_json::Value {
    loop {
        let frame: serde_json::Value = serde_json::from_str(&recv_text(ws).await).expect("frame");
        if frame["type"].as_str() == Some(kind) {
            return frame;
        }
    }
}

/// The auth ack names the protocol in force, so a surface can branch before it
/// sends anything it would otherwise have to guess at.
#[tokio::test]
async fn serve_negotiates_the_protocol_version() {
    // See `SERVE_PORT_LOCK`: the port-probe race this guards against.
    let _port_guard = SERVE_PORT_LOCK.lock().await;
    let (mut provider, base_url) = start_static_provider();
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");
    let port = free_port();
    let mut server = spawn_serve(
        workspace.path(),
        config_home.path(),
        &base_url,
        port,
        &config_home.path().join("server-sessions.db"),
    );

    let (ws, ack) = authenticate_with(
        port,
        &serde_json::json!({"token": "test-key", "version": codape_server::DAEMON_PROTOCOL_VERSION}),
    )
    .await;
    assert_eq!(
        ack["protocol_version"],
        codape_server::DAEMON_PROTOCOL_VERSION,
        "the server answers with the version in force"
    );

    // A client newer than the server is served, not refused: it is told what it
    // actually got, and decides for itself.
    drop(ws);
    let (older, ack) = authenticate_with(
        port,
        &serde_json::json!({"token": "test-key", "version": 99}),
    )
    .await;
    assert_eq!(
        ack["protocol_version"],
        codape_server::DAEMON_PROTOCOL_VERSION
    );

    // A client written before the field existed gets the same ack shape.
    drop(older);
    let (_plain, ack) = authenticate_with(port, &serde_json::json!({"token": "test-key"})).await;
    assert_eq!(
        ack["protocol_version"],
        codape_server::DAEMON_PROTOCOL_VERSION
    );

    let _ = server.kill();
    let _ = server.wait();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// A dropped connection costs the client its socket, not its session: the same
/// id is taken up again, and `list_sessions` shows who holds what.
#[tokio::test]
async fn serve_reattaches_to_a_session_after_a_drop() {
    // See `SERVE_PORT_LOCK`: the port-probe race this guards against.
    let _port_guard = SERVE_PORT_LOCK.lock().await;
    let (mut provider, base_url) = start_static_provider();
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");
    let port = free_port();
    let mut server = spawn_serve(
        workspace.path(),
        config_home.path(),
        &base_url,
        port,
        &config_home.path().join("server-sessions.db"),
    );

    let (ws, session_id) = authenticate(port).await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (mut ws, ack) = authenticate_with(
        port,
        &serde_json::json!({"token": "test-key", "session_id": session_id}),
    )
    .await;
    assert_eq!(
        ack["session_id"], session_id,
        "the reconnect returned to the same session"
    );

    ws.send(Message::Text(
        serde_json::json!({"id": "l1", "type": "list_sessions"})
            .to_string()
            .into(),
    ))
    .await
    .expect("list send");
    let list = read_until(&mut ws, "session_list").await;
    let live = list["sessions"].as_array().expect("a session list");
    let mine = live
        .iter()
        .find(|entry| entry["id"] == session_id)
        .unwrap_or_else(|| panic!("the reattached session is listed: {list}"));
    assert_eq!(mine["attached"], true, "this connection holds it");

    let _ = server.kill();
    let _ = server.wait();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// `resume_session` over the real daemon: a transcript in the workspace the
/// daemon was started in becomes a session that answers queries.
#[tokio::test]
async fn serve_resumes_a_transcript_from_its_workspace() {
    // See `SERVE_PORT_LOCK`: the port-probe race this guards against.
    let _port_guard = SERVE_PORT_LOCK.lock().await;
    let (mut provider, base_url) = start_static_provider();
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");

    let store = codape_memory::transcript::TranscriptStore::new(
        codape_session::session_resume::transcript_dir(&workspace.path().to_string_lossy()),
    );
    store
        .append(
            "transcript_1",
            &codape_core::types::Message::user("earlier question"),
        )
        .expect("write the transcript");
    store
        .append(
            "transcript_1",
            &codape_core::types::Message::assistant("earlier answer"),
        )
        .expect("write the transcript");

    let port = free_port();
    let mut server = spawn_serve(
        workspace.path(),
        config_home.path(),
        &base_url,
        port,
        &config_home.path().join("server-sessions.db"),
    );

    let (mut ws, _sid) = authenticate(port).await;
    ws.send(Message::Text(
        serde_json::json!({"id": "r1", "type": "resume_session", "transcript_id": "transcript_1"})
            .to_string()
            .into(),
    ))
    .await
    .expect("resume send");
    let resumed = read_until(&mut ws, "session_resumed").await;
    let resumed_id = resumed["session_id"].as_str().expect("a new session id");
    assert_eq!(resumed["transcript_id"], "transcript_1");

    // The resumed session is detached until a client attaches to it, which is
    // what a surface does after showing the list.
    drop(ws);
    let (mut client, ack) = authenticate_with(
        port,
        &serde_json::json!({"token": "test-key", "session_id": resumed_id}),
    )
    .await;
    assert_eq!(ack["session_id"], resumed_id);

    client
        .send(Message::Text(
            serde_json::json!({"id": "q1", "type": "query", "content": "hello"})
                .to_string()
                .into(),
        ))
        .await
        .expect("query send");
    let answer = loop {
        let frame: serde_json::Value =
            serde_json::from_str(&recv_text(&mut client).await).expect("frame");
        match frame["type"].as_str().expect("type") {
            "query_done" => break frame,
            "error" => panic!("the resumed session refused its query: {frame}"),
            // Chunks and tool frames stream past: this assertion is only
            // that the resumed session reached the end of its turn.
            _ => {}
        }
    };
    assert_eq!(answer["reason"], "completed");

    let _ = server.kill();
    let _ = server.wait();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// A mod's button through the real daemon: the tree arrives during the served
/// query, and the client's press comes back as the handler's own tree.
#[tokio::test]
async fn serve_carries_mod_ui_and_answers_a_press() {
    // See `SERVE_PORT_LOCK`: the port-probe race this guards against.
    let _port_guard = SERVE_PORT_LOCK.lock().await;
    let (mut provider, base_url) = start_static_provider();
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");
    let mods = tempfile::tempdir().expect("mods");
    std::fs::write(
        mods.path().join("buttons.js"),
        "function register(on) { \
             $.ui.onActivate('show-details', function ($) { \
               return [$.ui.text('activated-by-press', 'notice')]; }); \
             on('UserPromptSubmit', '*', function ($) { \
               $.ui.render($.ui.box({ title: 'Report' }, \
                 $.ui.text('before the press', 'dim'), \
                 $.ui.button('Show details', 'show-details'))); }); }",
    )
    .expect("mod");

    let port = free_port();
    let mut server = spawn_serve_with_mods(
        workspace.path(),
        config_home.path(),
        &base_url,
        port,
        &config_home.path().join("server-sessions.db"),
        mods.path(),
    );

    let (mut ws, _sid) = authenticate(port).await;
    ws.send(Message::Text(
        serde_json::json!({"id": "q1", "type": "query", "content": "hello"})
            .to_string()
            .into(),
    ))
    .await
    .expect("query send");

    let drawn = read_until(&mut ws, "mod_ui").await;
    assert!(
        drawn.to_string().contains("show-details"),
        "the button id travels in the tree: {drawn}"
    );
    let _done = read_until(&mut ws, "query_done").await;

    ws.send(Message::Text(
        serde_json::json!({"id": "p1", "type": "mod_activate", "pressed": "show-details"})
            .to_string()
            .into(),
    ))
    .await
    .expect("press send");

    let recorded = read_until(&mut ws, "mod_recorded").await;
    assert_eq!(recorded["id"], "p1");
    assert_eq!(recorded["pressed"], "show-details");
    let answered = read_until(&mut ws, "mod_ui").await;
    assert_eq!(answered["id"], "p1", "the repaint answers the press");
    assert!(
        answered.to_string().contains("activated-by-press"),
        "the handler's tree reached the client: {answered}"
    );

    let _ = server.kill();
    let _ = server.wait();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// A daemon started for these tests, with the client already authenticated.
struct Served {
    server: Child,
    _home: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ready: serde_json::Value,
}

/// Start `codape serve` with `args`, against a config home whose settings declare
/// `ambient` as the permission mode.
async fn serve_pinned(provider_url: &str, args: &[&str], ambient: Option<&str>) -> Served {
    let home = tempfile::tempdir().expect("config home");
    let settings = match ambient {
        Some(mode) => format!(
            r#"{{"config_version": 4, "telemetry_enabled": false, "permission_mode": "{mode}"}}"#
        ),
        None => r#"{"config_version": 4, "telemetry_enabled": false}"#.to_string(),
    };
    std::fs::write(home.path().join("settings.json"), settings).expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");
    let port = free_port();
    let port_arg = port.to_string();

    let server = Command::new(env!("CARGO_BIN_EXE_codape"))
        .arg("serve")
        .args(["--port", &port_arg])
        .args(args)
        .current_dir(workspace.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", provider_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", home.path())
        .env("CODAPE_API_KEYS", "test-key")
        .env("CODAPE_SERVER_NO_PERSIST", "1")
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codape serve");

    let mut ws = connect(port).await;
    ws.send(Message::Text(
        serde_json::json!({"token": "test-key"}).to_string().into(),
    ))
    .await
    .expect("auth send");
    let _ack: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("auth json");
    let ready: serde_json::Value =
        serde_json::from_str(&recv_text(&mut ws).await).expect("ready json");
    assert_eq!(ready["event"], "session_ready", "{ready}");

    Served {
        server,
        _home: home,
        _workspace: workspace,
        ws,
        ready,
    }
}

/// Ask for a tool that needs approval, answering any prompt that arrives, and report
/// which frame kinds came back.
async fn ask_for_sudo(served: &mut Served) -> Vec<String> {
    served
        .ws
        .send(Message::Text(
            serde_json::json!({
                "id": "q1",
                "type": "query",
                "content": "run a command with sudo",
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("query send");

    let mut kinds = Vec::new();
    loop {
        let frame: serde_json::Value =
            serde_json::from_str(&recv_text(&mut served.ws).await).expect("frame");
        let kind = frame["type"].as_str().unwrap_or_default().to_string();
        if kind == "permission_request" {
            served
                .ws
                .send(Message::Text(
                    serde_json::json!({
                        "id": frame["request_id"],
                        "type": "permission_response",
                        "decision": "denied",
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("permission answer");
        }
        let done = kind == "query_done";
        kinds.push(kind);
        if done {
            return kinds;
        }
    }
}

/// A served session's permission mode decides whether a prompt can arrive, and a host
/// cannot infer it from `can_use_tool` — the channel is wired either way. Same machine,
/// same ambient `plan`, one flag apart: that is the whole difference between a surface
/// that renders approvals and one that waits for a frame that will never come.
#[tokio::test]
async fn a_pinned_mode_prompts_where_an_ambient_plan_cannot() {
    let _port_guard = SERVE_PORT_LOCK.lock().await;
    let (mut provider, base_url) = start_static_provider();

    let mut ambient = serve_pinned(&base_url, &[], Some("plan")).await;
    assert_eq!(
        ambient.ready["permission_mode"], "plan",
        "the daemon names the mode it resolved from settings: {}",
        ambient.ready
    );
    let kinds = ask_for_sudo(&mut ambient).await;
    assert!(
        !kinds.iter().any(|kind| kind == "permission_request"),
        "plan asked, which it must not: {kinds:?}"
    );
    assert!(
        kinds.iter().any(|kind| kind == "tool_call_end"),
        "the tool still ran far enough to be refused on the record: {kinds:?}"
    );

    let mut pinned = serve_pinned(&base_url, &["--permissions", "default"], Some("plan")).await;
    assert_eq!(
        pinned.ready["permission_mode"], "default",
        "the flag beats the settings, and says so: {}",
        pinned.ready
    );
    let kinds = ask_for_sudo(&mut pinned).await;
    let asked = kinds
        .iter()
        .filter(|kind| **kind == "permission_request")
        .count();
    assert_eq!(asked, 1, "a pinned default must ask, got {kinds:?}");

    let _ = ambient.server.kill();
    let _ = ambient.server.wait();
    let _ = pinned.server.kill();
    let _ = pinned.server.wait();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// A mode nobody can parse used to become `default` silently, which is the difference
/// between a daemon that refuses to start and one that runs a remote surface with more
/// rights than the operator typed.
#[test]
fn an_unparseable_permission_mode_stops_the_daemon() {
    let home = tempfile::tempdir().expect("config home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");
    let workspace = tempfile::tempdir().expect("workspace");

    let output = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args(["serve", "--port", "0", "--permissions", "defualt"])
        .current_dir(workspace.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("CLAUDE_CONFIG_DIR", home.path())
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::null())
        .output()
        .expect("run codape serve");

    assert!(
        !output.status.success(),
        "a mistyped mode must not start a daemon"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown permission mode") && stderr.contains("defualt"),
        "the failure names the value and the vocabulary: {stderr}"
    );
}
