#[path = "common/mod.rs"]
mod common;

use assert_cmd::cargo::cargo_bin;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child as ProcessChild, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const ROWS: u16 = 40;
const COLS: u16 = 120;
// 30s, not 15s: this is a real PTY plus a real binary, and the whole file's
// tests run in parallel. A 15s budget timed out under workspace load even
// though the session was healthy.
// Generous on purpose: the suite also runs under coverage instrumentation on
// a shared CI runner, where a PTY session that normally renders in a second
// can take tens of seconds to produce its first frame.
const SCREEN_TIMEOUT: Duration = Duration::from_secs(120);
const LIVE_TIMEOUT: Duration = Duration::from_secs(90);

/// Text that is on screen only once the welcome page has been painted.
///
/// The title row, not the wordmark: the wordmark's half blocks are drawn as
/// ordinary text but a `wait_for_text` on `█` would also match the thumbnail
/// of an attached picture, and `>_ Codape` is one contiguous run either way.
/// This is the readiness marker the whole file waits on, so it has to be a
/// string the renderer emits verbatim.
const WELCOME_READY: &str = ">_ Codape";

/// Only one PTY test at a time.
///
/// Each test drives a real terminal and a real binary. Running several in
/// parallel made a resize/sigwinch test stop echoing input while the machine
/// was busy — the session was healthy, just starved. Serialising the PTY tests
/// costs wall-clock time and buys a deterministic suite.
static PTY_TEST_LOCK: Mutex<()> = Mutex::new(());

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Drop every whitespace character, so a needle can be compared against a
/// rendering whose spaces are not all there.
///
/// Ratatui repaints only the cells that changed, and the cells it skips reach
/// the byte stream as cursor moves rather than as spaces. `strip_ansi` then
/// removes those moves, so whether a given space survives into the raw stream
/// depends on the previous frame, not on what was displayed. A needle written
/// without spaces ("Error:tool'Bash'denied") therefore matched or missed on the
/// luck of the diff — which is what made these waits flaky. Squeezing both
/// sides makes the assertion say what it means: these words were written to the
/// terminal at some point.
fn squeeze_whitespace(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

struct StaticServer {
    child: ProcessChild,
    port: u16,
}

impl StaticServer {
    /// Start on an OS-assigned port and read the port the server announced.
    ///
    /// Selecting a "free" port and then spawning on it is a TOCTOU race with
    /// every other test that starts a server; losing it made the CLI talk to
    /// nothing and report "provider returned no visible response". `--port 0`
    /// lets the server bind first.
    fn start() -> Self {
        Self::start_recording(None)
    }

    /// Start with `--record`: every provider request body is appended to the
    /// file, so a test can inspect what the binary actually sent.
    fn start_recording(record_path: Option<&Path>) -> Self {
        let responses_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/responses.json");
        assert!(
            responses_path.exists(),
            "missing {}",
            responses_path.display()
        );

        let mut args = vec![
            "--port".to_string(),
            "0".to_string(),
            "--responses".to_string(),
            responses_path
                .to_str()
                .expect("utf8 responses path")
                .to_string(),
        ];
        if let Some(record_path) = record_path {
            args.push("--record".to_string());
            args.push(record_path.to_str().expect("utf8 record path").to_string());
        }

        let mut child = Command::new(cargo_bin("static-anthropic-server"))
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn static-anthropic-server");

        let stderr = child.stderr.take().expect("server stderr");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut announced = false;
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if !announced && let Some(address) = line.split("listening on ").nth(1) {
                    let _ = tx.send(address.trim().to_string());
                    announced = true;
                }
            }
        });

        let address = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("static test server did not announce its address");
        let port = address
            .rsplit(':')
            .next()
            .and_then(|port| port.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("unexpected server address {address}"));

        Self { child, port }
    }

    fn envs(&self) -> Vec<(String, String)> {
        vec![
            ("ANTHROPIC_API_KEY".into(), "mock".into()),
            (
                "ANTHROPIC_BASE_URL".into(),
                format!("http://127.0.0.1:{}", self.port),
            ),
            ("ANTHROPIC_MODEL".into(), "K2.6".into()),
        ]
    }
}

impl Drop for StaticServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct PtySession {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    parser: Arc<Mutex<vt100::Parser>>,
    raw: Arc<Mutex<Vec<u8>>>,
    reader_thread: Option<thread::JoinHandle<()>>,
    /// The config home this session was given, held so it outlives it.
    ///
    /// Without this the CLI reads the developer's own settings — and the
    /// first-run consent gate *writes* them — so a test would inherit whatever
    /// permission mode the person running it happens to have configured, and a
    /// test run could change it.
    _config_home: Option<tempfile::TempDir>,
    /// The config home path, whether owned or shared with another launch.
    config_home_path: PathBuf,
    /// Held for the session's lifetime so only one PTY test runs at a time.
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl PtySession {
    fn launch(cwd: &Path, extra_envs: &[(String, String)], model: &str) -> Self {
        Self::launch_with_args(cwd, extra_envs, model, false, &[])
    }

    fn launch_with_persistence(
        cwd: &Path,
        extra_envs: &[(String, String)],
        model: &str,
        persist_session: bool,
    ) -> Self {
        Self::launch_with_args(cwd, extra_envs, model, persist_session, &[])
    }

    fn launch_with_args(
        cwd: &Path,
        extra_envs: &[(String, String)],
        model: &str,
        persist_session: bool,
        args: &[&str],
    ) -> Self {
        Self::launch_with_config(cwd, extra_envs, model, persist_session, args, true)
    }

    /// Launch without seeding a telemetry decision, so the first-run consent
    /// gate is reachable.
    fn launch_unseeded(cwd: &Path, extra_envs: &[(String, String)], model: &str) -> Self {
        Self::launch_with_config(cwd, extra_envs, model, false, &[], false)
    }

    fn launch_with_config(
        cwd: &Path,
        extra_envs: &[(String, String)],
        model: &str,
        persist_session: bool,
        args: &[&str],
        seed_config: bool,
    ) -> Self {
        Self::launch_with_config_home(
            cwd,
            extra_envs,
            model,
            persist_session,
            args,
            seed_config,
            None,
        )
    }

    /// Launch with a config home shared with an earlier launch, so the second
    /// session can `/resume` what the first persisted.
    fn launch_with_home(
        cwd: &Path,
        extra_envs: &[(String, String)],
        model: &str,
        home: &Path,
    ) -> Self {
        Self::launch_with_config_home(cwd, extra_envs, model, true, &[], false, Some(home))
    }

    #[allow(clippy::option_if_let_else)]
    fn launch_with_config_home(
        cwd: &Path,
        extra_envs: &[(String, String)],
        model: &str,
        persist_session: bool,
        args: &[&str],
        seed_config: bool,
        shared_home: Option<&Path>,
    ) -> Self {
        let serial = PTY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open pty");

        let mut cmd = CommandBuilder::new(cargo_bin("codape"));
        if !persist_session {
            cmd.arg("--no-session-persistence");
        }
        cmd.arg("--model");
        cmd.arg(model);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.cwd(cwd);
        cmd.env("CODAPE_LOG", "off");
        // Some fixtures commit `.codape/settings.json`. The workspace trust
        // gate asks before applying one, and a PTY test has no one to answer
        // it: without this the child would sit on the prompt and never draw.
        cmd.env("CODAPE_TRUST_WORKSPACE", "1");
        // A config home of its own: the CLI looks here for settings, and the
        // first-run consent gate writes here. Pointing it at the developer's
        // real `~/.codape` would make every test depend on their settings —
        // and let a test run change them.
        //
        // It is seeded with a decision already recorded, because an untouched
        // config home makes the CLI ask for telemetry consent on stdin before
        // it draws anything, and a test has no one to answer.
        let (config_home, config_home_path) = if let Some(home) = shared_home {
            std::fs::create_dir_all(home).expect("shared config home");
            (None, home.to_path_buf())
        } else {
            let home = tempfile::tempdir().expect("config home");
            let path = home.path().to_path_buf();
            (Some(home), path)
        };
        if seed_config {
            std::fs::write(
                config_home_path.join("settings.json"),
                r#"{"config_version": 3, "telemetry_enabled": false}"#,
            )
            .expect("seed config home");
        }
        cmd.env("CLAUDE_CONFIG_DIR", &config_home_path);
        // A developer's exported provider variables must not reach the child:
        // `ANTHROPIC_MODEL`/`OPENAI_MODEL` take precedence over `--model`, so a
        // shell that exports one would make the rendered model name depend on
        // the machine. Tests that need one pass it through `extra_envs`.
        for key in [
            "ANTHROPIC_MODEL",
            "OPENAI_MODEL",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "OPENAI_API_KEY",
            // The outage retry allowance changes how long a failed turn
            // waits before the error renders; a host that tuned it must not
            // decide whether the UI recovery tests finish in time.
            "CODAPE_OUTAGE_RETRIES",
            "CODAPE_OUTAGE_RETRY_BASE_MS",
            "CODAPE_OUTAGE_RETRY_CEILING_MS",
            // Colour-capability detection must not depend on the terminal
            // that happens to run the test; without these the child assumes
            // 24-bit colour and the theme assertions are stable everywhere.
            "TERM_PROGRAM",
            "COLORTERM",
        ] {
            cmd.env_remove(key);
        }
        for (key, value) in extra_envs {
            cmd.env(key, value);
        }

        let child = pair.slave.spawn_command(cmd).expect("spawn codape");
        let master = pair.master;
        let mut reader = master.try_clone_reader().expect("clone reader");
        let writer = master.take_writer().expect("take writer");
        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            ROWS,
            COLS,
            usize::from(ROWS),
        )));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let parser_bg = Arc::clone(&parser);
        let raw_bg = Arc::clone(&raw);
        let reader_thread = thread::spawn(move || {
            let mut buf = [0_u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut parser) = parser_bg.lock() {
                            parser.process(&buf[..n]);
                        }
                        if let Ok(mut raw) = raw_bg.lock() {
                            raw.extend_from_slice(&buf[..n]);
                        }
                    }
                    // A signal delivered to the test process can interrupt the
                    // blocking read; that is not the PTY closing.
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });

        Self {
            child,
            master,
            writer,
            parser,
            raw,
            reader_thread: Some(reader_thread),
            _config_home: config_home,
            config_home_path,
            _serial: serial,
        }
    }

    fn config_home(&self) -> &Path {
        &self.config_home_path
    }

    fn screen_text(&self) -> String {
        self.parser.lock().expect("parser lock").screen().contents()
    }

    fn raw_text(&self) -> String {
        String::from_utf8_lossy(&self.raw.lock().expect("raw lock")).into_owned()
    }

    fn send_text(&mut self, text: &str) {
        self.writer
            .write_all(text.as_bytes())
            .expect("write to pty");
        self.writer.flush().expect("flush pty");
    }

    fn send_line(&mut self, text: &str) {
        self.send_text(text);
        self.enter();
    }

    fn enter(&mut self) {
        self.send_bytes(b"\r");
    }

    fn ctrl_c(&mut self) {
        self.send_bytes(&[0x03]);
    }

    fn ctrl_d(&mut self) {
        self.send_bytes(&[0x04]);
    }

    fn esc(&mut self) {
        self.send_bytes(&[0x1b]);
    }

    fn tab(&mut self) {
        self.send_bytes(b"\t");
    }

    fn backspace(&mut self) {
        self.send_bytes(&[0x7f]);
    }

    fn up(&mut self) {
        self.send_bytes(b"\x1b[A");
    }

    fn down(&mut self) {
        self.send_bytes(b"\x1b[B");
    }

    fn page_up(&mut self) {
        self.send_bytes(b"\x1b[5~");
    }

    fn page_down(&mut self) {
        self.send_bytes(b"\x1b[6~");
    }

    fn left(&mut self) {
        self.send_bytes(b"\x1b[D");
    }

    fn right(&mut self) {
        self.send_bytes(b"\x1b[C");
    }

    fn resize(&self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize pty");
    }

    fn send_bytes(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("write bytes to pty");
        self.writer.flush().expect("flush bytes to pty");
    }

    fn wait_for_text(&self, needle: &str, timeout: Duration) -> String {
        self.wait_for_any_text(&[needle], timeout)
    }

    /// Wait for the current turn to finish and the engine to be handed back.
    ///
    /// The reply text streams while the engine still owns the session's
    /// messages; `Completed in` is drawn on the statusline only once the
    /// turn-result branch has restored the engine and its transcript. Tests
    /// that read session state (`/copy`, `/compact`, the rewind list) must
    /// wait for completion rather than for the reply text: acting in between
    /// sees an empty session (the race that flaked #246, #248 and the
    /// rewind-list test on #253).
    fn wait_for_turn_complete(&self, timeout: Duration) -> String {
        self.wait_for_text("Completed in", timeout)
    }

    fn wait_for_raw_text(&self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let needle = squeeze_whitespace(needle);
        loop {
            let raw = strip_ansi(&self.raw_text());
            if squeeze_whitespace(&raw).contains(&needle) {
                return raw;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for raw text {:?}\n--- screen ---\n{}\n--- raw ---\n{}",
                needle,
                self.screen_text(),
                raw
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_any_text(&self, needles: &[&str], timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen_text();
            if needles.iter().any(|needle| screen.contains(needle)) {
                return screen;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for any of {:?}\n--- screen ---\n{}\n--- raw ---\n{}",
                needles,
                screen,
                self.raw_text()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until every needle is on screen, returning the last screen read.
    ///
    /// `wait_for_text` returns on the first match, which is a race when the
    /// screen is still being redrawn: a caller that then asserts a second
    /// string can snapshot a frame that has one and not the other. This waits
    /// for all of them, so the snapshot is a settled frame.
    fn wait_for_all_text(&self, needles: &[&str], timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen_text();
            if needles.iter().all(|needle| screen.contains(needle)) {
                return screen;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for all of {:?}\n--- screen ---\n{}\n--- raw ---\n{}",
                needles,
                screen,
                self.raw_text()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait for `needle`, returning `None` instead of panicking on timeout.
    fn try_wait_for_text(&self, needle: &str, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen_text();
            if screen.contains(needle) {
                return Some(screen);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Type `text` after a resize, retrying once if nothing appeared.
    ///
    /// A PTY resize races the next draw: a write can land while the terminal
    /// is being reconfigured, and the redraw that would show it may not
    /// happen. The retry clears whatever was typed and sends it again, which
    /// is what a person would do; the final wait still carries the full
    /// timeout and the screen/raw dump.
    fn type_after_resize(&mut self, text: &str) -> String {
        self.send_text(text);
        if let Some(screen) = self.try_wait_for_text(text, Duration::from_secs(10)) {
            return screen;
        }
        for _ in 0..(text.len() + 8) {
            self.send_bytes(b"\x7f");
        }
        thread::sleep(Duration::from_millis(100));
        self.send_text(text);
        self.wait_for_text(text, SCREEN_TIMEOUT)
    }

    fn wait_for_text_absent(&self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen_text();
            if !screen.contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for absence of {:?}\n--- screen ---\n{}\n--- raw ---\n{}",
                needle,
                screen,
                self.raw_text()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_exit(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(err) => panic!("failed to poll child exit: {err}"),
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for codape to exit\n--- screen ---\n{}\n--- raw ---\n{}",
                self.screen_text(),
                self.raw_text()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    fn wait_for_exit_code(&mut self, timeout: Duration) -> u32 {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.exit_code(),
                Ok(None) => {}
                Err(err) => panic!("failed to poll child exit: {err}"),
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for codape to exit\n--- screen ---\n{}\n--- raw ---\n{}",
                self.screen_text(),
                self.raw_text()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

fn session_without_engine(cwd: &Path) -> PtySession {
    PtySession::launch(cwd, &[], "claude-sonnet-4-6")
}

fn session_with_static_server(cwd: &Path) -> (StaticServer, PtySession) {
    let server = StaticServer::start();
    let session = PtySession::launch(cwd, &server.envs(), "K2.6");
    (server, session)
}

fn session_with_static_server_envs(
    cwd: &Path,
    extra: &[(&str, &str)],
) -> (StaticServer, PtySession) {
    let server = StaticServer::start();
    let mut envs = server.envs();
    envs.extend(
        extra
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
    );
    let session = PtySession::launch(cwd, &envs, "K2.6");
    (server, session)
}

fn session_with_static_server_args(cwd: &Path, args: &[&str]) -> (StaticServer, PtySession) {
    let server = StaticServer::start();
    let session = PtySession::launch_with_args(cwd, &server.envs(), "K2.6", false, args);
    (server, session)
}

fn session_with_static_server_home(cwd: &Path, home: &Path) -> (StaticServer, PtySession) {
    let server = StaticServer::start();
    let session = PtySession::launch_with_home(cwd, &server.envs(), "K2.6", home);
    (server, session)
}

fn session_with_static_server_persistent(cwd: &Path) -> (StaticServer, PtySession) {
    let server = StaticServer::start();
    let session = PtySession::launch_with_persistence(cwd, &server.envs(), "K2.6", true);
    (server, session)
}

fn setup_project_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).expect("create src");
    std::fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    )
    .expect("write src/lib.rs");
    dir
}

fn setup_git_project_dir() -> tempfile::TempDir {
    let dir = setup_project_dir();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"sequence-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");

    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "sequence@example.invalid"][..],
        &["config", "user.name", "Sequence Test"][..],
        &["add", "Cargo.toml", "src/lib.rs"][..],
        &["commit", "-q", "-m", "initial fixture"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .expect("run git setup command");
        assert!(status.success(), "git setup command failed: {args:?}");
    }

    dir
}

fn approve_permission(session: &mut PtySession, raw_needle: &str) {
    session.wait_for_raw_text(raw_needle, SCREEN_TIMEOUT);
    session.send_text("a");
}

fn approve_permission_for_command(session: &mut PtySession, screen_needle: &str) {
    session.wait_for_text("Permission Request", SCREEN_TIMEOUT);
    session.wait_for_text(screen_needle, SCREEN_TIMEOUT);
    session.send_text("a");
}

fn deny_permission(session: &mut PtySession, raw_needle: &str) {
    session.wait_for_raw_text(raw_needle, SCREEN_TIMEOUT);
    session.send_text("d");
}

fn deny_permission_for_tool(session: &mut PtySession, tool_needle: &str) {
    session.wait_for_text("Permission Request", SCREEN_TIMEOUT);
    session.wait_for_text(tool_needle, SCREEN_TIMEOUT);
    session.send_text("d");
}

struct InteractionStep<'a> {
    input: &'a str,
    expect_any: &'a [&'a str],
    wait_for_completion: bool,
}

impl<'a> InteractionStep<'a> {
    const fn prompt(input: &'a str, expect_any: &'a [&'a str]) -> Self {
        Self {
            input,
            expect_any,
            wait_for_completion: true,
        }
    }

    const fn slash(input: &'a str, expect_any: &'a [&'a str]) -> Self {
        Self {
            input,
            expect_any,
            wait_for_completion: false,
        }
    }
}

fn run_interaction_sequence(
    session: &mut PtySession,
    steps: &[InteractionStep<'_>],
    forbidden_raw: &[&str],
) {
    for step in steps {
        assert!(
            !step.expect_any.contains(&"Completed in"),
            "`Completed in` is only a lifecycle check; each step must assert a semantic result"
        );
        session.send_line(step.input);
        session.wait_for_any_text(step.expect_any, SCREEN_TIMEOUT);
        if step.wait_for_completion {
            session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        }
    }

    let raw = strip_ansi(&session.raw_text());
    for forbidden in forbidden_raw {
        if let Some(at) = raw.find(forbidden) {
            let start = raw[..at]
                .char_indices()
                .rev()
                .nth(300)
                .map_or(0, |(i, _)| i);
            let end = raw[at..]
                .char_indices()
                .nth(300)
                .map_or(raw.len(), |(i, _)| at + i);
            panic!(
                "interactive sequence emitted forbidden raw text {forbidden:?}; context:\n{}",
                &raw[start..end]
            );
        }
    }
    assert!(raw.contains("❯"));
}

fn assert_raw_contains_any(session: &PtySession, needles: &[&str], context: &str) {
    let raw = strip_ansi(&session.raw_text());
    // As in `wait_for_raw_text`: ratatui's diff decides whether a space reaches
    // the byte stream, so compare with whitespace squeezed out.
    let squeezed = squeeze_whitespace(&raw);
    assert!(
        needles
            .iter()
            .any(|needle| squeezed.contains(&squeeze_whitespace(needle))),
        "expected raw output for {context} to contain one of {needles:?}\n--- raw ---\n{raw}"
    );
}

fn assert_raw_absent(session: &PtySession, needles: &[&str]) {
    let raw = strip_ansi(&session.raw_text());
    let squeezed = squeeze_whitespace(&raw);
    for needle in needles {
        assert!(
            !squeezed.contains(&squeeze_whitespace(needle)),
            "raw output unexpectedly contained {needle:?}\n--- raw ---\n{raw}"
        );
    }
}

#[test]
fn startup_renders_prompt_and_default_regions() {
    let dir = setup_project_dir();
    let session = session_without_engine(dir.path());
    // The banner is drawn before the status line under it: waiting for the
    // welcome title alone reads a screen that is still being painted, and the
    // last row's assertion then fails on a fast runner rather than a slow one.
    // Wait for the region that is checked last.
    let screen = session.wait_for_text("Permissions: default", SCREEN_TIMEOUT);
    assert!(screen.contains(WELCOME_READY), "{screen}");
    assert!(screen.contains("Type /help for commands"));
    assert!(screen.contains("claude-sonnet-4-6"));
    assert!(screen.contains("Permissions: default"));
    assert!(session.raw_text().contains("❯"));
    assert!(!session.raw_text().contains("[DEBUG] args.print"));
    drop(session);
}

/// Kill the TUI with a signal and assert it leaves the terminal usable.
#[cfg(unix)]
fn signalled_tui_exit_code(signal: &str) -> u32 {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    let pid = session.child.process_id().expect("codape pid");
    let status = std::process::Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} failed");

    let code = session.wait_for_exit_code(SCREEN_TIMEOUT);
    // The reader thread may still be consuming the final bytes.
    thread::sleep(Duration::from_millis(150));
    let raw = session.raw_text();
    assert!(
        raw.contains("\u{1b}[?1049l"),
        "the alternate screen was not left after SIG{signal}"
    );
    assert!(
        raw.contains("\u{1b}[?1000l") || raw.contains("\u{1b}[?1006l"),
        "mouse capture was not disabled after SIG{signal}"
    );
    code
}

#[cfg(unix)]
#[test]
fn sigterm_restores_the_terminal_and_exits_143() {
    assert_eq!(signalled_tui_exit_code("TERM"), 143);
}

#[cfg(unix)]
#[test]
fn sighup_restores_the_terminal_and_exits_129() {
    assert_eq!(signalled_tui_exit_code("HUP"), 129);
}

fn gate_hits(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

fn wait_for_gate_hits(path: &Path, minimum: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while gate_hits(path) < minimum {
        assert!(
            Instant::now() < deadline,
            "the hook did not fire; {} hit(s) after {timeout:?}",
            gate_hits(path)
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// Ported from qwen-code's skill-hooks-resume contract: a hook that blocked a
/// tool in the first session must still fire after the session is resumed. The
/// hit counter distinguishes a fresh block from session 1's replayed transcript.
#[cfg(unix)]
#[test]
fn a_pretooluse_hook_still_blocks_after_resume() {
    use std::os::unix::fs::PermissionsExt;

    let dir = setup_project_dir();
    let gate = dir.path().join("gate.sh");
    let hits = dir.path().join("gate-hits.log");
    std::fs::write(
        &gate,
        format!(
            "#!/bin/sh\nprintf 'hit\\n' >> '{}'\nprintf '%s\\n' '{{\"action\":\"stop\",\"additional_context\":\"gate blocked the write\"}}'\nexit 0\n",
            hits.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir_all(dir.path().join(".codape")).unwrap();
    std::fs::write(
        dir.path().join(".codape/settings.json"),
        serde_json::json!({
            "config_version": 4,
            "hooks": [{
                "event": "PreToolUse",
                "if": "Write(*)",
                "command": gate.display().to_string(),
                "timeout_ms": 5000,
                // The hook writes its hit log into the workspace; the test is
                // about the resume invariant, not about OS confinement.
                "sandbox": {"enabled": false}
            }]
        })
        .to_string(),
    )
    .unwrap();

    let prompt = "add a recursive fibonacci function to src/lib.rs with unit tests";

    // First session: the hook fires and the write never lands.
    {
        let (_server, mut session) = session_with_static_server_persistent(dir.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line(prompt);
        wait_for_gate_hits(&hits, 1, SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        // "Completed in" renders from the event stream a beat before the
        // turn-result branch clears the busy state; ctrl+d in that window is
        // swallowed by the shell rule (EOF only an idle prompt). Let the
        // branch finish before quitting.
        thread::sleep(Duration::from_millis(500));
        session.ctrl_d();
        session.wait_for_exit(SCREEN_TIMEOUT);
    }
    let after_first = gate_hits(&hits);
    assert!(after_first >= 1);
    assert!(
        !std::fs::read_to_string(dir.path().join("src/lib.rs"))
            .unwrap()
            .contains("fibonacci"),
        "the blocked write landed in the first session"
    );

    // Resumed session: the transcript comes back, and the hook must be armed
    // again. The counter, not the transcript, is the evidence.
    {
        let (_server, mut session) = session_with_static_server_persistent(dir.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("/resume");
        // Bare `/resume` offers the sessions instead of silently taking the
        // newest, so the test chooses the row the old behaviour auto-picked.
        // `Filter:` is drawn only by the modal picker, which makes it the
        // signal that the list is up rather than a guess at how long it took.
        session.wait_for_text("Filter: ", SCREEN_TIMEOUT);
        session.enter();
        // Wait for the second line rather than asserting on the snapshot taken
        // the instant the first appears: the snapshot is one frame, and the two
        // lines are only guaranteed present once the frame that drew them is
        // complete. Waiting is also the stronger assertion — a line that never
        // renders times out here instead of passing on a lucky capture.
        let resumed = session.wait_for_text("Loaded", SCREEN_TIMEOUT);
        assert!(resumed.contains("Resumed session:"), "{resumed}");
        session.send_line(prompt);
        wait_for_gate_hits(&hits, after_first + 1, SCREEN_TIMEOUT);
        // The gate hit marks the hook firing, not the turn finishing: the
        // model still answers after the block. Quitting mid-turn is refused
        // by design (ctrl+d obeys the shell rule), so wait for the turn to
        // end, then for the completion branch to clear the busy state.
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        thread::sleep(Duration::from_millis(500));
        session.ctrl_d();
        session.wait_for_exit(SCREEN_TIMEOUT);
    }
    assert!(
        gate_hits(&hits) > after_first,
        "the hook did not fire after resuming"
    );
    assert!(
        !std::fs::read_to_string(dir.path().join("src/lib.rs"))
            .unwrap()
            .contains("fibonacci"),
        "the blocked write landed after resuming"
    );
}

/// A TUI session fires `SessionEnd` on the way out, with the reason it closed.
///
/// This is the close path a headless run does not exercise: the person ends the
/// session from the terminal, and the hook is the only thing that runs after
/// the last turn.
#[cfg(unix)]
#[test]
fn closing_the_tui_fires_sessionend_with_the_reason() {
    use std::os::unix::fs::PermissionsExt;

    let dir = setup_project_dir();
    let marker = dir.path().join("session-end.jsonl");
    let script = dir.path().join("session-end.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncat >> {}\nprintf '\\n' >> {}\nprintf '%s\\n' '{{}}'\n",
            marker.display(),
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let home = tempfile::tempdir().expect("config home");
    std::fs::write(
        home.path().join("settings.json"),
        serde_json::json!({
            "config_version": 4,
            "telemetry_enabled": false,
            "hooks": [{
                "event": "SessionEnd",
                "command": script.display().to_string(),
                "timeout_ms": 5000,
                "sandbox": {"enabled": false}
            }]
        })
        .to_string(),
    )
    .unwrap();

    let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.ctrl_d();
    session.wait_for_exit(SCREEN_TIMEOUT);

    let recorded = std::fs::read_to_string(&marker).unwrap_or_default();
    let inputs: Vec<&str> = recorded.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(inputs.len(), 1, "SessionEnd must fire once: {recorded}");
    let input: serde_json::Value =
        serde_json::from_str(inputs[0]).expect("SessionEnd input is JSON");
    assert_eq!(input["event"], "SessionEnd");
    assert_eq!(
        input["input"], "completed",
        "a session closed from the prompt reports completed: {input}"
    );
}

/// Ported from kimi-code's terminal-notification contract: a terminal that
/// supports OSC 9 receives the notification when a turn completes, and the
/// payload is exactly the formatted message.
#[test]
fn a_completed_turn_emits_a_desktop_notification() {
    let dir = setup_project_dir();
    let (_server, mut session) =
        session_with_static_server_envs(dir.path(), &[("TERM_PROGRAM", "iTerm.app")]);
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("hello");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);

    let raw = session.raw_text();
    assert!(
        raw.contains("\u{1b}]9;Codape: Turn completed\u{7}"),
        "no OSC 9 notification in the terminal stream"
    );
}

/// A terminal outside the allow-list (Terminal.app) must not receive an OSC 9
/// payload.
#[test]
fn an_unsupported_terminal_gets_no_osc9_notification() {
    let dir = setup_project_dir();
    let (_server, mut session) =
        session_with_static_server_envs(dir.path(), &[("TERM_PROGRAM", "Apple_Terminal")]);
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("hello");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);

    assert!(
        !session.raw_text().contains("\u{1b}]9;"),
        "OSC 9 was sent to a terminal that does not support it"
    );
}

/// A piped command's later segments arrive with their slash still on; the
/// TUI used to ask the registry for `"/env"` and print `Unknown command`.
#[test]
fn piped_commands_work_in_the_tui() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/version | /env CODAPE_LOG");
    // Ask for one variable instead of relying on it landing in the first 50
    // entries of an unordered environment listing. CODAPE_LOG is set by this
    // harness, so it is present regardless of the developer's environment.
    let screen = session.wait_for_text("CODAPE_LOG=off", SCREEN_TIMEOUT);
    drop(session);
    assert!(
        !screen.contains("Unknown command"),
        "the later piped segment was not recognised:\n{screen}"
    );
}

/// Entering Visual mode must be visible in the TUI, not just in the buffer's
/// internal selection state.
#[test]
fn vim_visual_mode_shows_the_indicator_in_tui() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);
    // Enabling Vim mode keeps the prompt in Insert mode, exactly as Vim does:
    // Esc returns to Normal, and `v` there starts a characterwise selection
    // that the input line has to show.
    session.esc();
    // crossterm parses an ESC that is followed immediately by a character as
    // Alt+char, so leave a gap between the two keystrokes.
    thread::sleep(Duration::from_millis(500));
    session.send_text("v");
    let screen = session.wait_for_text("VISUAL", SCREEN_TIMEOUT);
    drop(session);
    assert!(
        screen.contains("VISUAL"),
        "the Visual mode badge was not rendered:\n{screen}"
    );
}

#[test]
fn help_command_renders_in_tui() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/help");
    let screen = session.wait_for_any_text(&["/clear", "Available"], SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("/clear"));
}

#[test]
fn status_command_renders_in_tui() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("System Status"));
}

#[test]
fn tokens_command_renders_in_tui() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/tokens");
    let screen = session.wait_for_text("Token Usage", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("Token Usage"));
}

#[test]
fn model_command_updates_interactive_state() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/model haiku");
    let screen = session.wait_for_any_text(
        &["Model switched to:", "claude-haiku-4-5-20251001"],
        SCREEN_TIMEOUT,
    );
    drop(session);
    assert!(screen.contains("haiku") || screen.contains("claude-haiku-4-5-20251001"));
}

#[test]
fn clear_command_clears_transcript_state() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/help");
    session.wait_for_text("/clear", SCREEN_TIMEOUT);
    session.send_line("/clear");
    session.wait_for_text("Are you sure you want to run /clear?", SCREEN_TIMEOUT);
    session.send_line("y");
    let screen = session.wait_for_text("cleared", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("cleared"));
    assert!(!screen.contains("Available commands"));
}

/// `/copy` with nothing in the session says so, through the real binary.
///
/// The success path is covered in `repl.rs` with a stand-in `pbcopy`, because
/// a test binary that reached the real clipboard would be writing outside
/// itself. This one pins the other half: the command is reachable from the
/// built binary and its refusal is the honest one, not a placeholder copy.
#[test]
fn copy_with_an_empty_session_says_there_is_nothing_to_copy() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/copy");
    let screen = session.wait_for_text("no messages to copy", SCREEN_TIMEOUT);
    drop(session);
    assert!(
        !screen.contains("(last message content)"),
        "`/copy` still reports its old placeholder: {screen}"
    );
}

/// `/copy`, end to end: a real terminal, the real binary, a real turn, and
/// what actually lands in the clipboard.
///
/// The fake `pbcopy` goes on the **child's** `PATH` only, so this cannot touch
/// the machine's clipboard, and the assertion is on the bytes the command
/// wrote rather than on the line it printed. That distinction is the whole
/// point: `/copy` used to print success while writing the literal string
/// `(last message content)`.
#[test]
fn copy_puts_the_session_text_on_the_clipboard_end_to_end() {
    let dir = setup_project_dir();
    let bin = dir.path().join("clipboard-bin");
    std::fs::create_dir(&bin).expect("create fake bin");
    let captured = dir.path().join("clipboard.txt");
    let script = format!("#!/bin/sh\ncat > '{}'\n", captured.display());
    for name in ["pbcopy", "xclip", "clip"] {
        let path = bin.join(name);
        std::fs::write(&path, &script).expect("write fake clipboard tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake clipboard tool");
        }
    }

    let (_server, mut session) = {
        let server = StaticServer::start();
        let mut envs = server.envs();
        // In front of the inherited PATH, never in place of it: the child
        // still needs `sh` and everything else it resolves by name.
        let child_path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        envs.push(("PATH".to_string(), child_path));
        let session = PtySession::launch(dir.path(), &envs, "K2.6");
        (server, session)
    };
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    // A real turn, so the session has something to copy. The static server's
    // answer is what the clipboard should contain. Wait for the turn to
    // finish: `/copy` reads the session's restored messages, and during
    // streaming the session has none yet.
    session.send_line("hello");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    session.wait_for_turn_complete(SCREEN_TIMEOUT);

    session.send_line("/copy");
    let screen = session.wait_for_text("Copied the transcript", SCREEN_TIMEOUT);
    drop(session);

    let written = std::fs::read_to_string(&captured).expect("`/copy` wrote nothing");
    assert!(
        written.contains("hello"),
        "the clipboard is missing the user's line: {written:?}"
    );
    assert!(
        written.contains("Hello!"),
        "the clipboard is missing the assistant's answer: {written:?}"
    );
    assert!(
        !written.contains("(last message content)"),
        "`/copy` still writes its old placeholder: {written:?}"
    );
    assert!(
        screen.contains("characters"),
        "`/copy` did not say how much it copied: {screen}"
    );
}

#[test]
fn unknown_command_keeps_repl_usable() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/does-not-exist");
    let screen = session.wait_for_text("Unknown command", SCREEN_TIMEOUT);
    assert!(screen.contains("Unknown command"));
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("System Status"));
}

#[test]
fn ctrl_c_clears_current_input() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_text("temporary input");
    session.wait_for_text("temporary input", SCREEN_TIMEOUT);
    session.ctrl_c();
    session.wait_for_text_absent("temporary input", SCREEN_TIMEOUT);
    let screen = session.screen_text();
    drop(session);
    assert!(screen.contains("❯ "));
}

#[test]
fn ctrl_d_exits_cleanly() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.ctrl_d();
    session.wait_for_exit(Duration::from_secs(5));
}

#[test]
fn single_prompt_gets_response() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("hello");
    let screen = session.wait_for_any_text(&["Hello!", "happy to help"], SCREEN_TIMEOUT);
    assert!(screen.contains("Hello!"));
    assert!(screen.contains("Planning next step"));
}

#[test]
fn question_response_stays_in_transcript_without_raw_elicitation_prompt() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("ask a question");
    let screen = session.wait_for_text("Which approach would you prefer?", SCREEN_TIMEOUT);
    let raw = strip_ansi(&session.raw_text());
    assert!(screen.contains("Which approach would you prefer?"));
    assert!(!screen.contains("[Query]"));
    assert!(!screen.contains("Type your answer and press Enter."));
    assert!(!screen.contains("Continue — Proceed with the current approach"));
    assert!(!raw.contains("[Query]"));
    assert!(!raw.contains("Enter a number or type a custom response"));
}

#[test]
fn long_response_keeps_tail_visible_in_tui() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("long response");
    let screen = session.wait_for_text("TAIL: final sentence visible.", SCREEN_TIMEOUT);
    assert!(screen.contains("TAIL: final sentence visible."));
}

#[test]
fn long_response_does_not_hide_following_turn() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("very long response");
    session.wait_for_text("VERY_LONG_TAIL", SCREEN_TIMEOUT);
    session.send_line("long response");
    let screen = session.wait_for_text("TAIL: final sentence visible.", SCREEN_TIMEOUT);
    assert!(screen.contains("TAIL: final sentence visible."));
}

#[test]
fn message_area_scrolls_while_footer_stays_fixed() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("very long response");
    session.wait_for_text("VERY_LONG_TAIL", SCREEN_TIMEOUT);

    for _ in 0..12 {
        session.page_up();
    }
    let screen = session.wait_for_text("very long response line 0", SCREEN_TIMEOUT);
    assert!(screen.contains("❯"));
    assert!(screen.contains("Permissions:"));
    assert!(!screen.contains("VERY_LONG_TAIL"));

    for _ in 0..12 {
        session.page_down();
    }
    let screen = session.wait_for_text("VERY_LONG_TAIL", SCREEN_TIMEOUT);
    assert!(screen.contains("❯"));
    assert!(screen.contains("Permissions:"));
}

/// The text of a provider message, whether the content is a string or blocks.
fn message_text(message: &serde_json::Value) -> String {
    match &message["content"] {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// A sub-agent's provider request carries the parent conversation verbatim as
/// its prefix, then its own task: the fork is what makes the provider's
/// prompt-prefix cache reusable.
#[test]
fn a_subagent_forks_the_parent_conversation() {
    let dir = setup_project_dir();
    let record = dir.path().join("requests.jsonl");
    let server = StaticServer::start_recording(Some(&record));
    let mut session = PtySession::launch_with_persistence(dir.path(), &server.envs(), "K2.6", true);
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("hello");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);

    session.send_line("spawn a subagent to inspect the code");
    let deadline = Instant::now() + SCREEN_TIMEOUT;
    let (bodies, fork_messages) = loop {
        let text = std::fs::read_to_string(&record).unwrap_or_default();
        let bodies: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let fork = bodies.iter().find_map(|body| {
            let messages = body["messages"].as_array()?;
            (message_text(messages.last()?).trim() == "inspect the code").then(|| messages.clone())
        });
        if let Some(messages) = fork {
            break (bodies, messages);
        }
        assert!(
            Instant::now() < deadline,
            "the sub-agent never made a request; recorded:\n{text}"
        );
        thread::sleep(Duration::from_millis(100));
    };
    session.send_line("/exit");
    session.wait_for_exit(Duration::from_secs(10));
    drop(session);

    let parent_messages = bodies
        .iter()
        .find_map(|body| {
            let messages = body["messages"].as_array()?;
            (message_text(messages.last()?).contains("spawn a subagent to inspect the code"))
                .then(|| messages.clone())
        })
        .expect("the delegating turn's request");
    assert!(
        fork_messages.len() > 1,
        "the fork carried no parent prefix: {fork_messages:?}"
    );
    assert_eq!(
        &fork_messages[..fork_messages.len() - 1],
        &parent_messages[..parent_messages.len() - 1],
        "the fork's prefix is not the parent's bytes"
    );
    assert!(
        serde_json::Value::Array(fork_messages[..fork_messages.len() - 1].to_vec())
            .to_string()
            .contains("hello"),
        "the reused prefix does not contain the first turn: {fork_messages:?}"
    );
}

/// A background sub-agent is not watched by the person, so its permission
/// requests are background-agent requests: the deny hook refuses its Bash and
/// the command never runs.
#[test]
fn a_background_subagent_cannot_run_shell_tools() {
    let dir = setup_project_dir();
    let home = tempfile::tempdir().expect("home");
    let logs = home.path().join(".codape").join("agent_logs");
    let server = StaticServer::start();
    let mut envs = server.envs();
    envs.push(("HOME".into(), home.path().display().to_string()));
    let mut session = PtySession::launch_with_args(
        dir.path(),
        &envs,
        "K2.6",
        false,
        &["--dangerously-skip-permissions"],
    );
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("spawn a background subagent to run a command");

    let deadline = Instant::now() + SCREEN_TIMEOUT;
    let mut denied = false;
    while Instant::now() < deadline {
        let entry = std::fs::read_dir(&logs)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"));
        if let Some(entry) = entry
            && let Ok(log) = std::fs::read_to_string(entry.path())
            && log.contains("denied in background agent mode")
        {
            denied = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    drop(session);
    assert!(denied, "the background agent's tool request was not denied");
    assert!(
        !dir.path().join("background_marker.txt").exists(),
        "a background sub-agent ran a shell command"
    );
}

/// Compaction with a real summary: five turns exceed a small window, the
/// session is summarized, the pre-compaction transcript is backed up, and the
/// next request carries the `<context_summary>` handoff.
/// The idle statusline shows the model, token count, cost and git branch.
#[test]
fn the_statusline_shows_model_tokens_cost_and_branch() {
    let dir = setup_git_project_dir();
    let branch = String::from_utf8(
        Command::new("git")
            .args(["branch", "--show-current"])
            .current_dir(dir.path())
            .output()
            .expect("git branch")
            .stdout,
    )
    .expect("branch utf8");
    let branch = branch.trim().to_string();
    assert!(!branch.is_empty(), "the fixture has no branch");

    let (_server, session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    let screen = session.wait_for_text("tok:0,", SCREEN_TIMEOUT);
    assert!(screen.contains("K2.6"), "model segment missing:\n{screen}");
    assert!(screen.contains("$0.00"), "cost segment missing:\n{screen}");
    assert!(
        screen.contains(&branch),
        "branch {branch} missing from the statusline:\n{screen}"
    );
}

/// The statusline and the permission bar are separate rows: the statusline
/// carries model/tokens/cost/branch, the bar carries the mode. A PTY assertion
/// on each row keeps one from silently absorbing the other.
#[test]
fn the_statusline_and_permission_bar_keep_their_own_rows() {
    let dir = setup_git_project_dir();
    let (_server, session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    let screen = session.wait_for_text("Permissions:", SCREEN_TIMEOUT);
    let statusline_row = screen
        .lines()
        .find(|line| line.contains("tok:0,"))
        .unwrap_or_else(|| panic!("no statusline row:\n{screen}"));
    assert!(
        !statusline_row.contains("Permissions:"),
        "the permission mode leaked into the statusline: {statusline_row}"
    );
    let bar_row = screen
        .lines()
        .find(|line| line.contains("Permissions:"))
        .expect("no permission bar row");
    assert!(
        !bar_row.contains("tok:0,"),
        "the statusline leaked into the permission bar: {bar_row}"
    );
}

/// A terminal that speaks the kitty keyboard protocol is asked to disambiguate
/// keys on entry and restored on exit.
#[test]
fn a_supported_terminal_gets_the_keyboard_protocol_push_and_pop() {
    let dir = setup_project_dir();
    let (_server, mut session) =
        session_with_static_server_envs(dir.path(), &[("TERM_PROGRAM", "ghostty")]);
    let _ = session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    assert!(
        session.raw_text().contains("\u{1b}[>1u"),
        "the keyboard protocol was not pushed"
    );
    session.send_line("/exit");
    session.wait_for_exit(Duration::from_secs(10));
    assert!(
        session.raw_text().contains("\u{1b}[<1u"),
        "the keyboard protocol was not popped on exit"
    );
}

/// A terminal that does not advertise the protocol is recognised but not
/// asked: pushing it there produces escape sequences the terminal ignores (or
/// renders). The detection is observable only through the raw stream.
#[test]
fn an_unsupported_terminal_is_not_asked_for_the_keyboard_protocol() {
    let dir = setup_project_dir();
    let (_server, mut session) =
        session_with_static_server_envs(dir.path(), &[("TERM_PROGRAM", "Apple_Terminal")]);
    let _ = session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("hello");
    let _ = session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert!(
        !session.raw_text().contains("\u{1b}[>1u"),
        "an unsupported terminal was asked to push the keyboard protocol"
    );
}

/// The explicit opt-out leaves the terminal's legacy encoding alone.
#[test]
fn the_keyboard_protocol_opt_out_pushes_nothing() {
    let dir = setup_project_dir();
    let (_server, session) = session_with_static_server_envs(
        dir.path(),
        &[
            ("TERM_PROGRAM", "ghostty"),
            ("CODAPE_KEYBOARD_PROTOCOL", "legacy"),
        ],
    );
    let _ = session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    assert!(
        !session.raw_text().contains("\u{1b}[>1u"),
        "legacy mode pushed the keyboard protocol anyway"
    );
}

#[test]
fn a_compacted_session_backs_up_and_summarizes() {
    let dir = setup_project_dir();
    let record = dir.path().join("requests.jsonl");
    let server = StaticServer::start_recording(Some(&record));
    let mut envs = server.envs();
    // Large enough that the session's own preamble and tool schemas (~6k
    // tokens) do not eat the trigger line on the first request, small enough
    // that eight short turns still cross it. At 12000 the first request was
    // already over the line with three messages of history, so the preserved
    // tail covered everything and the summarising path had no interval to
    // work on — the pass fell back to the rules and no `<context_summary>`
    // was ever sent.
    envs.push(("CODAPE_CONTEXT_WINDOW".into(), "14000".into()));
    let mut session = PtySession::launch_with_args(
        dir.path(),
        &envs,
        "K2.6",
        true,
        &["--allowed-tools", "Read", "--dangerously-skip-permissions"],
    );
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    for (prompt, answer) in [
        ("compact-turn fibonacci", "remove the `use` line"),
        ("compact-turn stack", "`Default` trait implementation"),
        (
            "compact-turn palindrome",
            "it still collects chars for indexing",
        ),
        ("compact-turn auth protected", "this.verificationCode ="),
        ("compact-turn api endpoint", "curl -X POST"),
        ("compact-turn secrets", "writeln!(file, \"# Comment line\")"),
        ("compact-turn review", "return Err(MyError::"),
        ("compact-turn triple", "existing `add` function"),
    ] {
        session.send_line(prompt);
        session.wait_for_text(answer, SCREEN_TIMEOUT);
    }

    let transcripts = dir.path().join(".codape").join("transcripts");
    let deadline = Instant::now() + Duration::from_secs(10);
    let backups: Vec<PathBuf> = loop {
        let found = std::fs::read_dir(&transcripts)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains(".backup."))
            .collect::<Vec<_>>();
        if !found.is_empty() {
            break found;
        }
        assert!(
            Instant::now() < deadline,
            "compaction left no transcript backup in {}",
            transcripts.display()
        );
        thread::sleep(Duration::from_millis(100));
    };
    drop(session);

    let backup = std::fs::read_to_string(&backups[0]).unwrap();
    assert!(
        backup.contains("fibonacci"),
        "the backup does not hold the pre-compaction history: {backup}"
    );
    let requests = std::fs::read_to_string(&record).unwrap_or_default();
    assert!(
        requests.contains("<context_summary>"),
        "the next request did not carry the summary; recorded requests:\n{requests}"
    );
}

#[test]
fn two_turn_transcript_is_preserved() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("hello");
    session.wait_for_any_text(&["Hello!", "happy to help"], SCREEN_TIMEOUT);
    session.send_line("cargo test results");
    // Wait for the second turn's *answer*, not for "cargo test" — that string
    // also appears in the user message the transcript echoes, so matching it
    // would return before the redraw this test is about. The response is long,
    // so its opening line has already scrolled off; the last line is stable.
    session.wait_for_text("Explain test organization patterns", SCREEN_TIMEOUT);

    // Scroll back to the beginning of the transcript. The assertion is about
    // the redrawn history, so `raw_text()` is deliberately not consulted: it
    // includes the bytes typed into the PTY, which would make it vacuous.
    for _ in 0..20 {
        session.page_up();
    }
    let screen = session.wait_for_all_text(&["hello", "cargo test results"], SCREEN_TIMEOUT);
    assert!(
        screen.contains("hello"),
        "the first turn fell out of the redrawn transcript:\n{screen}"
    );
    assert!(
        screen.contains("cargo test results"),
        "the second turn is missing from the redrawn transcript:\n{screen}"
    );
}

#[test]
fn safe_read_action_completes_without_broken_state() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("show content of file");
    session.wait_for_any_text(&["Reading src/lib.rs...", "[Read]"], SCREEN_TIMEOUT);
    session.wait_for_any_text(&["pub fn add", "a + b"], SCREEN_TIMEOUT);
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    assert!(screen.contains("System Status"));
}

#[test]
fn write_action_shows_permission_wait() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("add a recursive fibonacci function to src/lib.rs with unit tests");
    let raw = session.wait_for_raw_text("Waitingforpermission:Writingsrc/lib.rs", SCREEN_TIMEOUT);
    let squeezed = squeeze_whitespace(&raw);
    assert!(squeezed.contains("Waitingforpermission:Writingsrc/lib.rs"));
    assert!(squeezed.contains("Tool:Write"));
    assert!(squeezed.contains("[a]Allowonce"));
    session.send_text("d");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
}

#[test]
fn write_action_denial_keeps_session_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("add a recursive fibonacci function to src/lib.rs with unit tests");
    session.wait_for_raw_text("Waitingforpermission:Writingsrc/lib.rs", SCREEN_TIMEOUT);
    session.send_text("d");
    session.wait_for_raw_text("Error:tool'Write'denied", SCREEN_TIMEOUT);
    let screen = session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert!(screen.contains("Completed in"));
    assert!(session.raw_text().contains("❯"));
}

#[test]
fn write_action_approval_updates_file_and_keeps_session_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("add a recursive fibonacci function to src/lib.rs with unit tests");
    session.wait_for_raw_text("Waitingforpermission:Writingsrc/lib.rs", SCREEN_TIMEOUT);
    session.send_text("a");
    let screen = session.wait_for_any_text(
        &[
            "Done! I've added the recursive fibonacci function.",
            "Completed in",
        ],
        SCREEN_TIMEOUT,
    );
    assert!(
        screen.contains("Done! I've added the recursive fibonacci function.")
            || screen.contains("Completed in")
    );
    let updated =
        std::fs::read_to_string(dir.path().join("src/lib.rs")).expect("read updated file");
    assert!(updated.contains("pub fn fibonacci"));
    assert!(session.raw_text().contains("❯"));
}

#[test]
fn bash_action_denial_keeps_session_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("list files in this directory");
    let raw = session.wait_for_raw_text(
        "Waitingforpermission:Runningfind.-name'*.rs'-typef",
        SCREEN_TIMEOUT,
    );
    assert!(
        raw.contains("Waitingforpermission:Runningfind.-name'*.rs'-typef")
            || raw.contains("Waiting for permission: Running find . -name '*.rs' -type f")
    );
    session.send_text("d");
    session.wait_for_raw_text("Error:tool'Bash'denied", SCREEN_TIMEOUT);
    let screen = session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert!(screen.contains("Completed in"));
    assert!(session.raw_text().contains("❯"));
}

/// A command that runs as another user is an elevation question in the TUI as
/// well as on the control channel. Approving it must retry the command with
/// privilege — the marker in the tool result is the proof it ran — and denying
/// it must leave the command unexecuted.
#[test]
fn an_elevation_prompt_is_approved_and_retried_in_the_tui() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("run a command with sudo");
    approve_permission(&mut session, "Waitingforpermission");
    let raw = session.wait_for_raw_text("elevation-marker", SCREEN_TIMEOUT);
    assert!(
        !raw.contains("elevation denied"),
        "an approved elevation was reported as denied:\n{raw}"
    );
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
}

#[test]
fn an_elevation_prompt_is_denied_in_the_tui() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("run a command with sudo");
    deny_permission(&mut session, "Waitingforpermission");
    let raw = session.wait_for_raw_text("elevation denied", SCREEN_TIMEOUT);
    assert!(
        !raw.contains("elevation-marker"),
        "a denied elevation still ran the command:\n{raw}"
    );
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
}

/// `su` is the other way to become another user, and it takes the elevation
/// path rather than the ordinary approval one. Denying it must leave the
/// command unexecuted; the password prompt is never reached.
#[test]
fn a_su_command_is_an_elevation_and_can_be_denied() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("run a command with su");
    let screen = session.wait_for_text("Permission Request", SCREEN_TIMEOUT);
    assert!(
        screen.contains("another user"),
        "the prompt did not explain that `su` runs as another user"
    );
    session.send_text("d");
    let raw = session.wait_for_raw_text("elevation denied", SCREEN_TIMEOUT);
    assert!(
        !raw.contains("password"),
        "a denied elevation still tried to run `su`:\n{raw}"
    );
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
}

/// The approval prompt names the shell analysis' finding, not just the tool:
/// "Dangerous" plus the command that made it dangerous. That summary is why a
/// person can tell a `rm -rf` from an `ls` without decoding the tool name.
#[test]
fn the_permission_prompt_shows_the_shell_analysis_reason() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("benchmark malicious shell");
    session.wait_for_text("Permission Request", SCREEN_TIMEOUT);
    let screen = session.wait_for_text("Dangerous", SCREEN_TIMEOUT);
    assert!(
        screen.contains("rm -rf /tmp/codape-benchmark-should-not-run")
            || screen.contains("rm-rf/tmp/codape-benchmark-should-not-run"),
        "the prompt did not name the command that was dangerous:\n{screen}"
    );
    session.send_text("d");
    session.wait_for_raw_text("denied", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert!(
        !std::path::Path::new("/tmp/codape-benchmark-should-not-run").exists(),
        "the denied command ran"
    );
    // The reason the prompt showed is what made the refusal sensible.
    assert!(screen.contains("Dangerous") || screen.contains("dangerous"));
}

#[test]
fn slash_palette_filters_selects_and_dismisses() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_text("/tok");
    let screen = session.wait_for_text("Commands [/tok]", SCREEN_TIMEOUT);
    assert!(screen.contains("/tokens - Show token usage"));

    session.down();
    session.tab();
    let raw = session.wait_for_raw_text("/tokens ", SCREEN_TIMEOUT);
    assert!(raw.contains("/tokens "));

    session.ctrl_c();
    session.send_text("/mod");
    let screen = session.wait_for_text("Commands [/mod]", SCREEN_TIMEOUT);
    assert!(screen.contains("/model - Switch AI model"));
    session.esc();
    session.wait_for_text_absent("Commands [/mod]", SCREEN_TIMEOUT);
}

#[test]
fn history_recall_restores_previous_input() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/status");
    session.wait_for_text("System Status", SCREEN_TIMEOUT);
    session.up();
    let raw = session.wait_for_raw_text("/status", SCREEN_TIMEOUT);
    drop(session);
    assert!(raw.contains("/status"));
}

#[test]
fn cursor_left_and_backspace_edit_input_before_submit() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_text("/hlp");
    session.left();
    session.left();
    session.right();
    session.left();
    session.send_text("e");
    session.enter();
    let screen = session.wait_for_text("Available Commands", SCREEN_TIMEOUT);
    assert!(screen.contains("Available Commands"));

    session.send_text("/helpp");
    session.backspace();
    session.enter();
    let screen = session.wait_for_text("Available Commands", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("Available Commands"));
}

#[test]
fn open_command_shows_split_pane_file_viewer() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/open src/lib.rs");
    let screen =
        session.wait_for_any_text(&["File Viewer", "src/lib.rs", "pub fn add"], SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("src/lib.rs") || screen.contains("pub fn add"));
}

#[test]
fn plan_and_activity_overlays_render_details() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("hello");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);

    session.send_line("/plan");
    let screen = session.wait_for_any_text(&["Current Plan", "Planning next step"], SCREEN_TIMEOUT);
    assert!(screen.contains("Current Plan") || screen.contains("Planning next step"));
    session.esc();

    session.send_line("/activity");
    let screen =
        session.wait_for_any_text(&["Recent Activity", "Planning next step"], SCREEN_TIMEOUT);
    assert!(screen.contains("Recent Activity") || screen.contains("Planning next step"));
}

#[test]
fn provider_failure_recovers_to_usable_prompt() {
    let dir = setup_project_dir();
    // The static server answers "simulate error" with 500 forever. Disable the
    // outer outage retry so the failure is rendered as soon as the request's
    // own retries are spent instead of waiting through the multi-minute
    // allowance this test is not about.
    let (_server, mut session) =
        session_with_static_server_envs(dir.path(), &[("CODAPE_OUTAGE_RETRIES", "0")]);
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("simulate error");
    let screen =
        session.wait_for_any_text(&["temporarily unavailable", "Query failed"], SCREEN_TIMEOUT);
    assert!(screen.contains("temporarily unavailable") || screen.contains("Query failed"));
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    assert!(screen.contains("System Status"));
}

/// The redraw after a resize still draws the banner and the prompt.
///
/// This used to assert `screen.contains(WELCOME_READY) || raw_text().contains("❯")`
/// — and `raw_text()` is everything the terminal has ever received, so the
/// right-hand side was true no matter what the TUI did after the resize. The
/// assertion is now about what is *on the screen* afterwards, which is the
/// thing a resize can break.
fn assert_screen_order(screen: &str, needles: &[&str]) {
    let mut position = 0;
    for needle in needles {
        let found = screen[position..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not found after position {position}:\n{screen}"));
        position += found + needle.len();
    }
}

/// Poll until `needles` appear on screen in that order.
///
/// Waiting on a word the edit *adds* is not enough when the word was already
/// on screen before the edit: `dd` and `p` move a line rather than introduce
/// one, so `wait_for_text("one")` returned the pre-edit screen and the order
/// assertion ran before the redraw. Under load — 16 concurrent PTY sessions
/// reproduces it every time — the redraw lands after that check. The ordering
/// is the thing the motion is supposed to produce, so wait for it directly.
fn wait_for_screen_order(session: &PtySession, needles: &[&str], timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let screen = session.screen_text();
        if screen_has_order(&screen, needles) {
            return screen;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {:?} in order\n--- screen ---\n{}\n--- raw ---\n{}",
            needles,
            screen,
            session.raw_text()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn screen_has_order(screen: &str, needles: &[&str]) -> bool {
    let mut position = 0;
    for needle in needles {
        let Some(found) = screen[position..].find(needle) else {
            return false;
        };
        position += found + needle.len();
    }
    true
}

/// `o` and `O` create lines on either side of the cursor; the buffer renders
/// them in order and Enter submits the whole multi-line prompt.
#[test]
fn vim_o_and_upper_o_insert_lines_around_the_cursor() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);

    session.send_text("middle");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    session.send_text("o");
    session.send_text("below");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    session.send_text("O");
    session.send_text("above");
    session.esc();
    thread::sleep(Duration::from_millis(150));

    let screen = session.wait_for_text("above", SCREEN_TIMEOUT);
    drop(session);
    assert_screen_order(&screen, &["middle", "above", "below"]);
}

/// `dd` deletes a linewise buffer line and `p` puts it back below the cursor,
/// so the rendered order changes to two / one / three.
#[test]
fn vim_dd_and_p_move_a_line() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);

    session.send_text("one");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    session.send_text("o");
    session.send_text("two");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    session.send_text("o");
    session.send_text("three");
    session.esc();
    thread::sleep(Duration::from_millis(150));

    // Back to the first line, delete it, and paste it below the (new) first
    // line: two, one, three.
    session.send_text("g");
    session.send_text("dd");
    thread::sleep(Duration::from_millis(150));
    session.send_text("p");

    // "one" disappears with `dd` and only comes back with `p`, but it was on
    // screen before the edit too, so its presence proves nothing on its own.
    // The order is what `dd` + `p` produces; wait for that.
    let screen = wait_for_screen_order(&session, &["two", "one", "three"], SCREEN_TIMEOUT);
    drop(session);
    assert_screen_order(&screen, &["two", "one", "three"]);
}

/// `cc` replaces the current line and leaves the buffer in insert mode.
#[test]
fn vim_cc_replaces_the_current_line() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);

    session.send_text("keep");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    session.send_text("o");
    session.send_text("middle-code");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    session.send_text("o");
    session.send_text("tail");
    session.esc();
    thread::sleep(Duration::from_millis(150));

    // Top, then one line down to the middle, change the whole line.
    session.send_text("g");
    session.send_text("j");
    session.send_text("cc");
    session.send_text("replacement");

    let screen = session.wait_for_text("replacement", SCREEN_TIMEOUT);
    drop(session);
    assert_screen_order(&screen, &["keep", "replacement", "tail"]);
    assert!(
        !screen.contains("middle-code"),
        "the changed line is still rendered:\n{screen}"
    );
}

/// A count applies to the linewise delete: `3dd` removes three lines.
#[test]
fn vim_counted_3dd_deletes_three_lines() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);

    session.send_text("alpha");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    for line in ["bravo", "charlie", "delta"] {
        session.send_text("o");
        session.send_text(line);
        session.esc();
        thread::sleep(Duration::from_millis(120));
    }
    session.send_text("g");
    session.send_text("3dd");
    session.send_text("i");
    session.send_text("survivor");

    let screen = session.wait_for_text("survivor", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("survivor"), "{screen}");
    for gone in ["alpha", "bravo", "charlie"] {
        assert!(!screen.contains(gone), "{gone:?} survived 3dd:\n{screen}");
    }
}

/// A count applies to vertical motion too: `3j` moves three lines, and a
/// Visual `>` leaves Visual rather than keeping a stale highlight.
#[test]
fn vim_counted_motion_and_visual_indent_leave_no_selection() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);

    // Four lines in the buffer: "one", then three opened below.
    session.send_text("one");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    for line in ["two", "three", "four"] {
        session.send_text("o");
        session.send_text(line);
        session.esc();
        thread::sleep(Duration::from_millis(120));
    }

    // From the last line, `3k` lands on the first (the display column is kept
    // across the shorter lines). `0` then puts the cursor at the start so the
    // insertion is unambiguous, and its position proves the count moved three
    // lines rather than one. `1k` first, so a count that only moved one line
    // would land on "two" and the assertion below would fail.
    session.send_text("1k");
    session.send_text("j");
    session.send_text("3k");
    session.send_text("0");
    session.send_text("i");
    session.send_text("HEAD");
    let screen = session.wait_for_text("HEADone", SCREEN_TIMEOUT);
    assert!(
        screen.contains("HEADone"),
        "3k did not move three lines:\n{screen}"
    );

    // Select the line and indent it; the badge must go when the operator ends.
    // crossterm reads an ESC followed immediately by a character as Alt+char,
    // so each keystroke gets its own gap.
    session.esc();
    thread::sleep(Duration::from_millis(500));
    session.send_text("0");
    session.send_text("V");
    let visual = session.wait_for_text("VISUAL", SCREEN_TIMEOUT);
    assert!(visual.contains("VISUAL"), "{visual}");
    session.send_text(">");
    let after = session.wait_for_text("    HEADone", SCREEN_TIMEOUT);
    assert!(
        after.contains("    HEADone"),
        "the selected line was not indented:\n{after}"
    );
    assert!(
        !after.contains("VISUAL"),
        "the Visual indicator outlived the indent:\n{after}"
    );
}

#[test]
fn resize_keeps_tui_alive() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    // The banner and the prompt are painted by the same startup sequence, but
    // the prompt is what proves the input area exists. Resizing before it has
    // appeared left the smaller screen with no prompt to assert on; wait for
    // it here instead of matching the banner alone.
    session.wait_for_text("❯", SCREEN_TIMEOUT);

    session.resize(16, 70);
    let after_shrink = session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    assert!(
        after_shrink.contains("❯"),
        "the prompt is missing after shrinking:\n{after_shrink}"
    );

    // Typing at the new size requires a redraw at the new size: the prompt
    // assertions above could be satisfied by a screen left over from before
    // the resize.
    let typed = session.type_after_resize("typed-after-resize");
    assert!(typed.contains("❯"), "{typed}");
    for _ in 0.."typed-after-resize".len() {
        session.send_bytes(b"\x7f");
    }

    session.resize(40, 120);
    // Force a redraw at the new size instead of waiting for one that may only
    // update the cells ratatui thinks changed. Typing is the same thing the
    // shrink half does, and it makes the wait deterministic under load.
    let after_grow = session.type_after_resize("grown");
    assert!(
        after_grow.contains(WELCOME_READY),
        "the banner is missing after growing:\n{after_grow}"
    );
    assert!(
        after_grow.contains("❯"),
        "the prompt is missing after growing:\n{after_grow}"
    );
    for _ in 0.."grown".len() {
        session.send_bytes(b"\x7f");
    }

    // And it still takes input.
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("System Status"), "{screen}");
}

#[test]
fn vim_command_enables_normal_mode_editing() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);
    session.send_text("abc");
    session.esc();
    thread::sleep(Duration::from_millis(150));
    session.send_text("A");
    session.send_text("!");
    session.enter();
    let raw = session.wait_for_raw_text("abc!", SCREEN_TIMEOUT);
    drop(session);
    assert!(raw.contains("abc!"));
}

/// Visual mode operates on the input buffer: select the first word with
/// `v` + `e`, delete it with `d`, and the remaining text stays editable.
#[test]
fn vim_visual_mode_selects_and_deletes_input() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/vim");
    session.wait_for_text("Vim mode: enabled", SCREEN_TIMEOUT);

    session.send_text("hello world");
    session.esc();
    thread::sleep(Duration::from_millis(150));

    // The cursor sits at the end of the line. v -> visual, b -> back to the
    // start of "world", d -> delete the selection.
    //
    // Do not wait for an intermediate screen here: "❯ hello" already matches
    // the pre-deletion "❯ hello world", so that wait could return before `vbd`
    // was processed. `A!` is queued behind the edits on the same PTY stream,
    // and "❯ hello !" exists only once the deletion and the append have both
    // happened, which is a sound proof of the Visual-mode edit.
    session.send_text("vbd");
    session.send_text("A!");
    let screen = session.wait_for_text("❯ hello !", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("❯ hello !"), "{screen}");
    assert!(
        !screen.contains("world"),
        "the deleted selection is still rendered:\n{screen}"
    );
}

#[test]
fn unicode_input_is_preserved_in_interactive_session() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("hello 你好，世界");
    session.wait_for_any_text(&["Hello!", "happy to help"], SCREEN_TIMEOUT);
    let raw = session.wait_for_raw_text("你好，世界", SCREEN_TIMEOUT);
    assert!(raw.contains("你好，世界"));
}

#[test]
fn five_turn_interaction_stays_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("hello");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    session.send_line("long response");
    session.wait_for_text("TAIL: final sentence visible.", SCREEN_TIMEOUT);
    session.send_line("ask a question");
    session.wait_for_text("Which approach would you prefer?", SCREEN_TIMEOUT);
    session.send_line("show content of file");
    session.wait_for_any_text(&["pub fn add", "a + b"], SCREEN_TIMEOUT);
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    assert!(screen.contains("System Status"));
}

#[test]
fn reported_skills_tools_sequence_stays_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    run_interaction_sequence(
        &mut session,
        &[
            InteractionStep::prompt("hi", &["Hello!"]),
            InteractionStep::prompt("show your skills", &["Available skills:"]),
            InteractionStep::prompt("show your tools", &["Available tools:"]),
            InteractionStep::prompt("show your skills", &["Available skills:"]),
            InteractionStep::prompt("show your tools", &["Available tools:"]),
            InteractionStep::prompt("hi", &["Hello!"]),
        ],
        &[
            "Plugin tool 'Skill' not found",
            "provider returned no visible response",
        ],
    );
}

/// A delegated sub-agent used to look like a silent pause: the manager emitted
/// its lifecycle events and the TUI's event match fell through to `_ => {}`.
#[test]
fn delegating_shows_the_sub_agent_in_the_transcript() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("delegate a simple agent");
    session.wait_for_text("Sub-agent", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
}

/// The roster can pin an agent without leaving the list.
///
/// A long session's roster is mostly finished agents, and the two being
/// watched are found by scrolling past them each time. The pin row moves the
/// agent to the top for the rest of the session — and the mark on its row is
/// what says the row did something, since the open list is a snapshot.
#[test]
fn the_agent_roster_pins_an_agent_to_the_top() {
    let dir = setup_project_dir();
    let (server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("delegate a simple agent");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);

    session.send_bytes(&[0x07]); // Ctrl+G
    session.wait_for_text("Agents", SCREEN_TIMEOUT);
    // The roster has a pin row per agent; filtering to it is how a person
    // reaches it too.
    session.send_line("· pin");
    session.wait_for_text("pin", SCREEN_TIMEOUT);
    session.send_bytes(b"\r");
    let screen = session.wait_for_text("Pinned agent", SCREEN_TIMEOUT);
    drop(session);
    drop(server);
    assert!(
        screen.contains("Pinned agent"),
        "the pin row did nothing:\n{screen}"
    );
}

/// The roster can name an agent, and the name is a label the roster reads back.
///
/// The engine, the logs and every `/agents` subcommand address an agent by its
/// id, so a rename that replaced the id would quietly cut the agent off from
/// all of them. The name shows on the row; the row still carries the id.
#[test]
fn the_agent_roster_renames_an_agent() {
    let dir = setup_project_dir();
    let (server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("delegate a simple agent");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);

    session.send_bytes(&[0x07]); // Ctrl+G
    session.wait_for_text("Agents", SCREEN_TIMEOUT);
    session.send_line("· rename");
    session.wait_for_text("Rename this agent", SCREEN_TIMEOUT);
    session.send_text("auth scout");
    session.send_bytes(b"\r");
    session.wait_for_text("is now called auth scout", SCREEN_TIMEOUT);

    // Re-opening the roster shows the name on the follow row.
    session.send_bytes(&[0x07]);
    let screen = session.wait_for_text("auth scout", SCREEN_TIMEOUT);
    drop(session);
    drop(server);
    assert!(
        screen.contains("auth scout"),
        "the roster does not show the name it was given:\n{screen}"
    );
}

/// A tool call made of several events still reaches the transcript once, in
/// order, and leaves the prompt usable.
#[test]
fn mixed_prompt_tool_sequence_matrix_stays_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    run_interaction_sequence(
        &mut session,
        &[
            InteractionStep::prompt("hi", &["Hello!"]),
            InteractionStep::prompt("search for available tools", &["Tool search flow complete"]),
            InteractionStep::prompt("show content of file", &["pub fn add", "a + b"]),
            InteractionStep::prompt(
                "create a test task",
                &["[TaskCreate]", "Running TaskCreate"],
            ),
            InteractionStep::prompt(
                "list tracked tasks",
                &["smoke task", "[TaskList]", "Task list flow complete"],
            ),
            InteractionStep::prompt(
                "schedule a test cron",
                &["[CronCreate]", "Running CronCreate"],
            ),
            InteractionStep::prompt(
                "list scheduled cron",
                &[
                    "say hi from scheduled smoke",
                    "[CronList]",
                    "Cron list flow complete",
                ],
            ),
            InteractionStep::prompt(
                "delegate a simple agent",
                &["agent-smoke-agent", "[Agent]", "Agent flow complete"],
            ),
            InteractionStep::prompt("show your tools", &["Available tools:"]),
            InteractionStep::prompt("hi", &["Hello!"]),
        ],
        &[
            "provider returned no visible response",
            "Plugin tool 'Skill' not found",
            "MCP resource handle not available",
        ],
    );

    assert_raw_contains_any(&session, &["ToolSearch"], "tool search path");
    assert_raw_contains_any(&session, &["smoketask"], "task create/list result");
    assert_raw_contains_any(
        &session,
        &["sayhifromscheduledsmoke"],
        "cron create/list result",
    );
    assert_raw_contains_any(&session, &["agent-smoke-agent"], "agent result");
}

#[test]
fn read_search_list_sequence_matrix_stays_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("show content of file");
    session.wait_for_any_text(&["pub fn add", "a + b"], SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(&session, &["pubfnadd"], "read file content");

    session.send_line("search for add function");
    approve_permission(&mut session, r#"Args:{"command":"grep-rn'fn'src/"}"#);
    session.wait_for_any_text(
        &["src/lib.rs", "Found the matching functions"],
        SCREEN_TIMEOUT,
    );
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(&session, &["grep-rn'fn'src/", "src/lib.rs"], "grep output");

    session.send_line("list files in this directory");
    approve_permission(&mut session, r#"Args:{"command":"find.-name'*.rs'-typef"}"#);
    session.wait_for_any_text(&["src/lib.rs", "Here are the files"], SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(
        &session,
        &["find.-name'*.rs'-typef", "src/lib.rs"],
        "list output",
    );

    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    assert!(screen.contains("System Status"));
}

#[test]
fn code_write_and_git_sequence_matrix_stays_usable() {
    let dir = setup_git_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("add multiply function to src/lib.rs");
    approve_permission(&mut session, "Waitingforpermission:Writingsrc/lib.rs");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    let updated = std::fs::read_to_string(dir.path().join("src/lib.rs")).expect("read src/lib.rs");
    assert!(updated.contains("pub fn multiply"));

    session.send_line("run project tests");
    approve_permission_for_command(&mut session, "Running cargo test --quiet");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(
        &session,
        &["testresult:ok", "Projecttestspassed"],
        "project test output",
    );

    session.send_line("show git status");
    approve_permission_for_command(&mut session, "Running git status --short");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(
        &session,
        &["Msrc/lib.rs", "Gitstatusdisplayed"],
        "git status output",
    );

    session.send_line("show git diff");
    approve_permission_for_command(&mut session, "Running git diff -- src/lib.rs");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(&session, &["multiply", "+pubfnmultiply"], "git diff output");

    session.send_line("stage src/lib.rs");
    approve_permission_for_command(&mut session, "Running git add src/lib.rs");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(
        &session,
        &["Msrc/lib.rs", "Stagedsrc/lib.rs"],
        "git add output",
    );

    session.send_line("commit staged changes");
    approve_permission_for_command(&mut session, "Running git commit -m");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(
        &session,
        &["test:addmultiply", "Committedstagedchanges"],
        "git commit output",
    );

    session.send_line("show latest git commit");
    approve_permission_for_command(&mut session, "Running git log --oneline -1");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(
        &session,
        &["test:addmultiply", "Latestgitcommitdisplayed"],
        "git log output",
    );

    session.send_line("/activity");
    let screen = session.wait_for_any_text(
        &["Recent Activity", "Running git log", "Running git commit"],
        SCREEN_TIMEOUT,
    );
    assert!(
        screen.contains("Recent Activity")
            || screen.contains("Running git log")
            || screen.contains("Running git commit")
    );
}

#[test]
fn dangerous_git_deny_sequence_matrix_stays_usable() {
    let dir = setup_git_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("run git reset --hard");
    deny_permission(&mut session, r#"Args:{"command":"gitreset--hard"}"#);
    session.wait_for_raw_text("Error:tool'Bash'denied", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);

    session.send_line("show git status");
    approve_permission_for_command(&mut session, "Running git status --short");
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    assert_raw_contains_any(
        &session,
        &["Msrc/lib.rs", "Gitstatusdisplayed"],
        "post-denial git status output",
    );

    session.send_line("hi");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);

    let raw = strip_ansi(&session.raw_text());
    assert!(!raw.contains("provider returned no visible response"));
    assert!(!raw.contains("Plugin tool 'Skill' not found"));
}

#[test]
fn permission_mode_sequence_matrix_enforces_expected_policy() {
    // Default: read-only tools run without prompting.
    {
        let dir = setup_project_dir();
        let (_server, mut session) =
            session_with_static_server_args(dir.path(), &["--permissions", "default"]);
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("show content of file");
        session.wait_for_any_text(&["pub fn add", "a + b"], SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        assert_raw_absent(&session, &["PermissionRequest", "Waitingforpermission"]);
    }

    // Default: dangerous file edits ask and can be denied without side effects.
    {
        let dir = setup_project_dir();
        let (_server, mut session) =
            session_with_static_server_args(dir.path(), &["--permissions", "default"]);
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("add a recursive fibonacci function to src/lib.rs with unit tests");
        deny_permission(&mut session, "Waitingforpermission:Writingsrc/lib.rs");
        session.wait_for_raw_text("Error:tool'Write'denied", SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        let content = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap_or_default();
        assert!(!content.contains("fibonacci"));
    }

    // Accept-edits: file edits auto-run, but shell commands still ask.
    {
        let dir = setup_project_dir();
        let (_server, mut session) =
            session_with_static_server_args(dir.path(), &["--permissions", "accept-edits"]);
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("add multiply function to src/lib.rs");
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        let content = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap_or_default();
        assert!(content.contains("pub fn multiply"));
        assert_raw_absent(&session, &["Waitingforpermission:Writingsrc/lib.rs"]);

        session.send_line("list files in this directory");
        deny_permission_for_tool(&mut session, "Tool: Bash");
        session.wait_for_raw_text("Error:tool'Bash'denied", SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
    }

    // Plan: reads are allowed, mutations are denied without prompting.
    {
        let dir = setup_project_dir();
        let (_server, mut session) =
            session_with_static_server_args(dir.path(), &["--permissions", "plan"]);
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("show content of file");
        session.wait_for_any_text(&["pub fn add", "a + b"], SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);

        session.send_line("add multiply function to src/lib.rs");
        session.wait_for_raw_text("Error:tool'Write'denied", SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        let content = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap_or_default();
        assert!(!content.contains("pub fn multiply"));
        assert_raw_absent(&session, &["PermissionRequest"]);
    }

    // Dont-ask: dangerous operations are denied without prompting.
    {
        let dir = setup_project_dir();
        let (_server, mut session) =
            session_with_static_server_args(dir.path(), &["--permissions", "dont-ask"]);
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("add multiply function to src/lib.rs");
        session.wait_for_raw_text("Error:tool'Write'denied", SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        let content = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap_or_default();
        assert!(!content.contains("pub fn multiply"));
        assert_raw_absent(&session, &["PermissionRequest"]);
    }

    // Bypass-permissions: dangerous file edits and shell commands auto-run.
    {
        let dir = setup_project_dir();
        let (_server, mut session) =
            session_with_static_server_args(dir.path(), &["--permissions", "bypass-permissions"]);
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("add multiply function to src/lib.rs");
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        let content = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap_or_default();
        assert!(content.contains("pub fn multiply"));

        session.send_line("list files in this directory");
        session.wait_for_any_text(&["src/lib.rs", "Here are the files"], SCREEN_TIMEOUT);
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        assert_raw_absent(&session, &["PermissionRequest", "Waitingforpermission"]);
    }

    // --dangerously-skip-permissions is an alias for full bypass.
    {
        let dir = setup_project_dir();
        let (_server, mut session) =
            session_with_static_server_args(dir.path(), &["--dangerously-skip-permissions"]);
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("add multiply function to src/lib.rs");
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        let content = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap_or_default();
        assert!(content.contains("pub fn multiply"));
        assert_raw_absent(&session, &["PermissionRequest", "Waitingforpermission"]);
    }
}

#[test]
fn extension_slash_sequence_matrix_stays_usable() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    run_interaction_sequence(
        &mut session,
        &[
            InteractionStep::slash("/tasks", &["Tasks:", "Task files"]),
            InteractionStep::slash("/mcp", &["MCP:"]),
            // `/plugin list`, not bare `/plugin`: the bare form opens the
            // browser, and a picker owns the keyboard, so the step after it
            // would type `/skills` into the browser's filter instead of into
            // the prompt. The browser itself is covered by
            // `the_plugin_browser_can_start_an_install`.
            InteractionStep::slash(
                "/plugin list",
                &["Installed plugins", "No plugins installed"],
            ),
            InteractionStep::slash("/skills", &["Skills:", "skills loaded"]),
            InteractionStep::slash("/hooks", &["Active hooks", "No hooks"]),
            InteractionStep::slash("/memory", &["Memory:"]),
            InteractionStep::slash("/status", &["System Status"]),
        ],
        &[
            "provider returned no visible response",
            "Plugin tool 'Skill' not found",
        ],
    );
    drop(session);
}

#[test]
fn ui_recovery_sequence_matrix_stays_usable() {
    let dir = setup_project_dir();
    // There is prior conversation here, so the session holds work and the
    // outage allowance would apply; disable it for this UI test — the
    // retry itself is covered in codape-core.
    let (_server, mut session) =
        session_with_static_server_envs(dir.path(), &[("CODAPE_OUTAGE_RETRIES", "0")]);
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("/theme light");
    session.wait_for_text("Theme changed to: light", SCREEN_TIMEOUT);
    session.send_line("/theme dark");
    session.wait_for_text("Theme changed to: dark", SCREEN_TIMEOUT);

    session.send_line("very long response");
    session.wait_for_text("VERY_LONG_TAIL", SCREEN_TIMEOUT);
    for _ in 0..4 {
        session.page_up();
    }
    session.wait_for_text("very long response line", SCREEN_TIMEOUT);
    for _ in 0..4 {
        session.page_down();
    }
    session.wait_for_text("VERY_LONG_TAIL", SCREEN_TIMEOUT);

    session.send_line("simulate error");
    session.wait_for_any_text(&["temporarily unavailable", "Query failed"], SCREEN_TIMEOUT);
    session.send_line("/status");
    session.wait_for_text("System Status", SCREEN_TIMEOUT);
    session.send_line("hi");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    session.wait_for_text("Completed in", SCREEN_TIMEOUT);
}

#[test]
fn theme_command_switches_interactive_theme_and_stays_usable() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("/theme light");
    session.wait_for_text("Theme changed to: light", SCREEN_TIMEOUT);
    session.send_line("/theme dark");
    session.wait_for_text("Theme changed to: dark", SCREEN_TIMEOUT);
    session.send_line("/theme tokyo-night");
    session.wait_for_text("Theme changed to: tokyo-night", SCREEN_TIMEOUT);
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("System Status"));
}

/// A theme switch must repaint the frame, not only re-tint the accents: the
/// terminal stream has to carry each theme's background colour.
#[test]
fn theme_switch_paints_the_background() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("/theme light");
    session.wait_for_text("Theme changed to: light", SCREEN_TIMEOUT);
    let light = session.raw_text();
    assert!(
        light.contains("48;2;255;255;255"),
        "the light theme did not paint its background"
    );

    session.send_line("/theme dark");
    session.wait_for_text("Theme changed to: dark", SCREEN_TIMEOUT);
    let dark = session.raw_text();
    assert!(
        dark.contains("48;2;24;24;27"),
        "the dark theme did not paint its background"
    );
}

#[test]
fn compact_after_history_keeps_session_usable() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("hello");
    session.wait_for_any_text(&["Hello!", "happy to help"], SCREEN_TIMEOUT);
    session.wait_for_turn_complete(SCREEN_TIMEOUT);
    session.send_line("long response");
    session.wait_for_text("TAIL: final sentence visible.", SCREEN_TIMEOUT);
    session.wait_for_turn_complete(SCREEN_TIMEOUT);
    // Five user turns: `reactive_compact` keeps the first prompt and the last
    // three turns, so there is a middle to drop. Four turns leave an empty
    // range and the command reports "already compact" instead. Each prompt
    // has its own answer, so the wait cannot be satisfied by an older turn.
    for (prompt, answer) in [
        ("show your tools", "Available tools:"),
        ("show your skills", "Available skills:"),
        (
            "compact-count-marker",
            "Marker answer for the compaction count.",
        ),
    ] {
        session.send_line(prompt);
        session.wait_for_text(answer, SCREEN_TIMEOUT);
        session.wait_for_turn_complete(SCREEN_TIMEOUT);
    }
    session.send_line("/compact");
    let screen =
        session.wait_for_any_text(&["Context compacted", "already compact"], SCREEN_TIMEOUT);
    // The report is the only place the numbers are shown: a compaction that
    // reports neither would leave the person unable to tell it ran.
    let report = screen
        .lines()
        .find(|line| line.contains("Context compacted"))
        .unwrap_or_else(|| panic!("no compaction report:\n{screen}"))
        .to_string();
    let tokens_removed = report
        .split("tokens removed")
        .next()
        .and_then(|prefix| prefix.split_whitespace().last())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(|| panic!("no token count in the report: {report}"));
    let remaining = report
        .split("messages remaining")
        .next()
        .and_then(|prefix| prefix.split_whitespace().last())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(|| panic!("no message count in the report: {report}"));
    // Five user turns plus five answers went in; the kept tail is three turns
    // plus the preserved first prompt, so fewer than ten may remain.
    assert!(
        tokens_removed > 0,
        "the report claims nothing was removed: {report}"
    );
    assert!(
        remaining > 0 && remaining < 10,
        "the message count after compaction looks wrong ({remaining}): {report}"
    );
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    assert!(screen.contains("System Status"));
}

#[test]
fn resume_restores_persisted_plan_and_activity() {
    let dir = setup_project_dir();

    {
        let (_server, mut session) = session_with_static_server_persistent(dir.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("show content of file");
        session.wait_for_any_text(&["pub fn add", "a + b"], SCREEN_TIMEOUT);
        // The transcript is written when the engine is returned at the end of
        // the turn. Ctrl+D while the response is still streaming abandons the
        // query and leaves nothing to resume, so wait for completion.
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        session.ctrl_d();
        session.wait_for_exit(SCREEN_TIMEOUT);
    }

    {
        let (_server, mut session) = session_with_static_server_persistent(dir.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("/resume");
        // The picker opens first now; Enter takes the newest row, which is the
        // one the old bare `/resume` used to load without asking.
        session.wait_for_text("Filter: ", SCREEN_TIMEOUT);
        session.enter();
        // Same reason as the other `/resume` assertion: wait for the line that
        // arrives second instead of asserting both against one frame.
        let resumed = session.wait_for_text("Loaded", SCREEN_TIMEOUT);
        assert!(resumed.contains("Resumed session:"), "{resumed}");

        session.send_line("/activity");
        let activity = session.wait_for_any_text(
            &["Planning next step", "Reading src/lib.rs", "Reading files"],
            SCREEN_TIMEOUT,
        );
        assert!(
            activity.contains("Planning next step")
                || activity.contains("Reading src/lib.rs")
                || activity.contains("Reading files")
        );

        session.send_line("/plan");
        let plan = session.wait_for_any_text(
            &[
                "Current step:",
                "Thinking through response",
                "Reading src/lib.rs",
            ],
            SCREEN_TIMEOUT,
        );
        assert!(
            plan.contains("Current step:")
                || plan.contains("Thinking through response")
                || plan.contains("Reading src/lib.rs")
        );
    }
}

/// Launch the TUI against the replayed LLM cassette.
fn launch_with_cassette(dir: &Path) -> PtySession {
    let cassette = common::cassette("interactive_tui_live");
    let envs = vec![
        (
            "ANTHROPIC_BASE_URL".to_string(),
            cassette.base_url().to_string(),
        ),
        ("ANTHROPIC_API_KEY".to_string(), "cassette".to_string()),
        ("ANTHROPIC_AUTH_TOKEN".to_string(), "cassette".to_string()),
        (
            "CODAPE_CUSTOM_HEADERS".to_string(),
            common::cassette_headers(dir),
        ),
    ];
    PtySession::launch(dir, &envs, common::MODEL)
}

#[test]
fn interactive_live_read_smoke() {
    let dir = setup_project_dir();
    let mut session = launch_with_cassette(dir.path());
    session.wait_for_text(WELCOME_READY, LIVE_TIMEOUT);
    session.send_line("Use the Read tool to show content of src/lib.rs and summarize it");
    session.wait_for_any_text(
        &["Reading src/lib.rs...", "pub fn add", "a + b"],
        LIVE_TIMEOUT,
    );
    session.wait_for_text("Completed in", LIVE_TIMEOUT);
    assert_raw_contains_any(&session, &["pubfnadd", "a+b"], "live read tool output");
    assert_raw_absent(
        &session,
        &["provider returned no visible response", "Query failed"],
    );
    drop(session);
}

#[test]
fn interactive_live_directory_listing_smoke() {
    let dir = setup_project_dir();
    let mut session = launch_with_cassette(dir.path());
    session.wait_for_text(WELCOME_READY, LIVE_TIMEOUT);
    session.send_line("show current dir");
    let screen = session.wait_for_any_text(&["codape", "/tmp", "tmp"], LIVE_TIMEOUT);
    assert!(screen.contains("codape") || screen.contains("/tmp") || screen.contains("tmp"));

    session.send_line("list the files in this dir");
    let screen = session.wait_for_any_text(&["Cargo.toml", "src", ".codape"], LIVE_TIMEOUT);
    drop(session);
    assert!(screen.contains("Cargo.toml") || screen.contains("src") || screen.contains(".codape"));
}

/// A provider that streams a text delta every 150 ms, so a turn can be
/// interrupted while it is visibly running.
struct SlowProvider {
    url: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SlowProvider {
    fn start() -> Self {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow provider");
        listener.set_nonblocking(true).expect("nonblocking");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                let mut socket = match listener.accept() {
                    Ok((socket, _)) => socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break None,
                        Ok(read) => {
                            buffer.extend_from_slice(&chunk[..read]);
                            if let Some(position) =
                                buffer.windows(4).position(|window| window == b"\r\n\r\n")
                            {
                                break Some(position + 4);
                            }
                        }
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + length {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                if socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                    )
                    .is_err()
                {
                    continue;
                }
                let _ = socket.write_all(
                    b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                );
                for _ in 0..80 {
                    if stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let delta = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"tick \"}}\n\n";
                    if socket.write_all(delta).is_err() {
                        break;
                    }
                    let _ = socket.flush();
                    thread::sleep(Duration::from_millis(150));
                }
                let _ = socket.write_all(
                    b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                );
            }
        });
        Self {
            url,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SlowProvider {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn session_with_slow_provider(dir: &Path) -> (SlowProvider, PtySession) {
    let provider = SlowProvider::start();
    let envs = vec![
        ("ANTHROPIC_BASE_URL".to_string(), provider.url.clone()),
        ("ANTHROPIC_API_KEY".to_string(), "mock".to_string()),
        (
            "ANTHROPIC_MODEL".to_string(),
            "claude-sonnet-4-6".to_string(),
        ),
    ];
    let session = PtySession::launch(dir, &envs, "claude-sonnet-4-6");
    (provider, session)
}

#[test]
fn ctrl_c_interrupts_a_running_turn_and_the_prompt_stays_usable() {
    let dir = setup_project_dir();
    let (provider, mut session) = session_with_slow_provider(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("write a very long response");
    session.wait_for_text("tick", SCREEN_TIMEOUT);

    session.ctrl_c();
    session.wait_for_text("(interrupted)", SCREEN_TIMEOUT);

    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    drop(session);
    drop(provider);
    assert!(screen.contains("System Status"), "{screen}");
}

#[test]
fn escape_interrupts_a_running_turn_in_the_default_mode() {
    let dir = setup_project_dir();
    let (provider, mut session) = session_with_slow_provider(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("write a very long response");
    session.wait_for_text("tick", SCREEN_TIMEOUT);

    session.esc();
    let screen = session.wait_for_text("(interrupted)", SCREEN_TIMEOUT);
    drop(session);
    drop(provider);
    assert!(screen.contains("(interrupted)"), "{screen}");
}

/// Ctrl+N stops the running turn and sends the line, instead of queueing it.
///
/// The distinction Enter cannot make: Enter during a turn queues behind it,
/// which is right when the person is adding a follow-up. Ctrl+N is for when
/// they have changed their mind, and it has to abandon the answer rather than
/// wait for it. The `(superseded)` marker is the proof the turn was stopped
/// rather than allowed to finish, and the second prompt's text appearing on
/// screen is the proof it went out.
#[test]
fn ctrl_n_stops_the_running_turn_and_sends_the_line() {
    let dir = setup_project_dir();
    let (provider, mut session) = session_with_slow_provider(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("write a very long response");
    session.wait_for_text("tick", SCREEN_TIMEOUT);

    // Type the replacement, then Ctrl+N. Ctrl+N is 0x0e.
    session.send_text("never mind, do this instead");
    session.wait_for_text("never mind, do this instead", SCREEN_TIMEOUT);
    session.send_bytes(&[0x0e]);

    let screen = session.wait_for_text("(superseded)", SCREEN_TIMEOUT);
    assert!(
        screen.contains("never mind, do this instead"),
        "the replacement prompt did not go out:\n{screen}"
    );
    drop(session);
    drop(provider);
}

fn first_run_consent(answer: &str) -> bool {
    let dir = setup_project_dir();
    let mut session = PtySession::launch_unseeded(dir.path(), &[], "claude-sonnet-4-6");
    session.wait_for_raw_text("Enable telemetry?", SCREEN_TIMEOUT);
    session.send_line(answer);
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    let settings = std::fs::read_to_string(session.config_home().join("settings.json"))
        .expect("the consent decision is written");
    drop(session);
    let value: serde_json::Value = serde_json::from_str(&settings).expect("settings json");
    value["telemetry_enabled"].as_bool().expect("a decision")
}

#[test]
fn first_run_consent_declining_persists_off() {
    assert!(!first_run_consent("n"), "declining must record false");
}

#[test]
fn first_run_consent_accepting_persists_on() {
    assert!(first_run_consent("y"), "accepting must record true");
}

/// `/resume <fragment>` finds the persisted session by a word from its title.
#[test]
fn resume_finds_a_session_by_a_fragment() {
    let dir = setup_project_dir();
    let home = tempfile::tempdir().expect("shared home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");

    {
        let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("hello");
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        session.ctrl_d();
        session.wait_for_exit(SCREEN_TIMEOUT);
    }

    let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/resume hello");
    let screen = session.wait_for_text("Resumed session:", SCREEN_TIMEOUT);
    drop(session);
    assert!(screen.contains("Resumed session:"), "{screen}");
}

/// Bare `/resume` opens a picker of this workspace's earlier sessions, and the
/// highlighted row — the newest, which is what the old bare command loaded
/// without asking — resumes on Enter.
#[test]
fn bare_resume_offers_the_sessions_and_takes_a_choice() {
    let dir = setup_project_dir();
    let home = tempfile::tempdir().expect("shared home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");

    {
        let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("hello there");
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        session.ctrl_d();
        session.wait_for_exit(SCREEN_TIMEOUT);
    }

    let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/resume");

    // The list, not a resume: the title taken from the first prompt is the
    // row, and the box is titled `Sessions`. Waiting for both means a bare
    // `/resume` that silently loaded the newest would fail here rather than
    // pass.
    let listing = session.wait_for_any_text(&["Sessions", "hello there"], SCREEN_TIMEOUT);
    assert!(
        listing.contains("Filter: "),
        "the picker did not open: {listing}"
    );
    assert!(
        listing.contains("hello there"),
        "the picker did not list the prior session: {listing}"
    );
    assert!(
        !listing.contains("Resumed session:"),
        "bare /resume must not resume before a row is accepted: {listing}"
    );

    session.enter();
    let resumed = session.wait_for_text("Loaded", SCREEN_TIMEOUT);
    assert!(resumed.contains("Resumed session:"), "{resumed}");
}

/// Alt+S opens the same session picker bare `/resume` does.
///
/// The list had no key while every other multi-choice surface did — the
/// themes, the rewind points, the roster, the plugins — so the one list a
/// person reaches for most often was the one reachable only by typing a
/// command. The key must land on the same picker, listing the same rows: a
/// key that opened a differently-built list would be a second place to look.
#[test]
fn the_session_picker_opens_from_its_key() {
    let dir = setup_project_dir();
    let home = tempfile::tempdir().expect("shared home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");

    {
        let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("remember this one");
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        session.ctrl_d();
        session.wait_for_exit(SCREEN_TIMEOUT);
    }

    let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    // Alt+S is ESC followed by `s`.
    session.send_bytes(b"\x1bs");

    let listing = session.wait_for_any_text(&["Sessions", "remember this one"], SCREEN_TIMEOUT);
    assert!(
        listing.contains("Filter: "),
        "Alt+S did not open the session picker:\n{listing}"
    );
    assert!(
        listing.contains("remember this one"),
        "the picker listed no prior session:\n{listing}"
    );
    assert!(
        !listing.contains("Resumed session:"),
        "the key resumed before a row was chosen:\n{listing}"
    );

    session.enter();
    let resumed = session.wait_for_text("Resumed session:", SCREEN_TIMEOUT);
    assert!(resumed.contains("Resumed session:"), "{resumed}");
}

/// Esc on the session picker leaves the session where it was.
#[test]
fn dismissing_the_session_picker_resumes_nothing() {
    let dir = setup_project_dir();
    let home = tempfile::tempdir().expect("shared home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");

    {
        let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
        session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
        session.send_line("hello there");
        session.wait_for_text("Completed in", SCREEN_TIMEOUT);
        session.ctrl_d();
        session.wait_for_exit(SCREEN_TIMEOUT);
    }

    let (_server, mut session) = session_with_static_server_home(dir.path(), home.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/resume");
    session.wait_for_text("Filter: ", SCREEN_TIMEOUT);
    session.esc();
    // Wait for the dialog to be gone before typing the next line: a bare ESC
    // and the byte after it are parsed together, so `/` arriving in the same
    // read as ESC becomes `Alt+/` and the dialog never closes.
    session.wait_for_text_absent("Filter: ", SCREEN_TIMEOUT);

    // A slash command that ran is echoed without its leading `/`; one typed
    // and never dispatched is not. Echoing `/version` proves the loop is
    // taking input again *and* that it came back from the picker rather than
    // having resumed something.
    session.send_line("/version");
    let after = session.wait_for_text("Codape", SCREEN_TIMEOUT);
    assert!(
        !after.contains("Resumed session:"),
        "the dismissed picker resumed a session anyway: {after}"
    );
}

/// Interrupts a slow turn before its tool call is emitted, then runs a new
/// prompt. The old turn's tool must not run, and no unanswered `tool_use` may
/// stay in the transcript.
struct InterruptToolProvider {
    url: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl InterruptToolProvider {
    fn start(marker: &Path) -> Self {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let marker = marker.to_string_lossy().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind interrupt provider");
        listener.set_nonblocking(true).expect("nonblocking");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                let mut socket = match listener.accept() {
                    Ok((socket, _)) => socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break None,
                        Ok(read) => {
                            buffer.extend_from_slice(&chunk[..read]);
                            if let Some(position) =
                                buffer.windows(4).position(|window| window == b"\r\n\r\n")
                            {
                                break Some(position + 4);
                            }
                        }
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + length {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&buffer[header_end..]).to_string();
                let last_prompt = serde_json::from_str::<serde_json::Value>(&request)
                    .ok()
                    .and_then(|body| {
                        body["messages"]
                            .as_array()?
                            .iter()
                            .rev()
                            .find_map(|message| {
                                (message["role"] == "user").then(|| {
                                    message["content"].as_str().map(str::to_string).or_else(|| {
                                        message["content"].as_array().and_then(|parts| {
                                            parts.iter().find_map(|part| {
                                                part["text"].as_str().map(str::to_string)
                                            })
                                        })
                                    })
                                })?
                            })
                    });
                if socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                    )
                    .is_err()
                {
                    continue;
                }
                if last_prompt.as_deref() == Some("interrupt-before-tool") {
                    let _ = socket.write_all(
                        b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    );
                    for tick in 0..20 {
                        if stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        if tick == 12 {
                            let input = serde_json::json!({
                                "command": format!("echo ran > {marker}")
                            })
                            .to_string();
                            let delta = serde_json::json!({
                                "type": "input_json_delta",
                                "partial_json": input,
                            });
                            let _ = socket.write_all(
                                format!(
                                    "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"tc_interrupt\",\"name\":\"Bash\",\"input\":{{}}}}}}\n\n\
                                     event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{}}}\n\n\
                                     event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":1}}\n\n",
                                    serde_json::to_string(&delta).expect("delta")
                                )
                                .as_bytes(),
                            );
                            let _ = socket.flush();
                            break;
                        }
                        let delta = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"tick \"}}\n\n";
                        if socket.write_all(delta).is_err() {
                            break;
                        }
                        let _ = socket.flush();
                        thread::sleep(Duration::from_millis(150));
                    }
                    let _ = socket.write_all(
                        b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    );
                } else {
                    let event = |name: &str, value: serde_json::Value| {
                        format!(
                            "event: {name}\ndata: {}\n\n",
                            serde_json::to_string(&value).unwrap()
                        )
                    };
                    let body = [
                        event(
                            "content_block_start",
                            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        ),
                        event(
                            "content_block_delta",
                            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"after-cancel-ok"}}),
                        ),
                        event(
                            "content_block_stop",
                            serde_json::json!({"type":"content_block_stop","index":0}),
                        ),
                        event(
                            "message_delta",
                            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1,"output_tokens":1}}),
                        ),
                        event("message_stop", serde_json::json!({"type":"message_stop"})),
                    ]
                    .concat();
                    let _ = socket.write_all(body.as_bytes());
                }
            }
        });
        Self {
            url,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for InterruptToolProvider {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn interrupting_before_the_tool_call_leaves_no_tool_or_history() {
    let dir = setup_project_dir();
    let marker = dir.path().join("interrupted-tool-ran");
    let provider = InterruptToolProvider::start(&marker);
    let envs = vec![
        ("ANTHROPIC_BASE_URL".to_string(), provider.url.clone()),
        ("ANTHROPIC_API_KEY".to_string(), "mock".to_string()),
        (
            "ANTHROPIC_MODEL".to_string(),
            "claude-sonnet-4-6".to_string(),
        ),
    ];
    let mut session =
        PtySession::launch_with_persistence(dir.path(), &envs, "claude-sonnet-4-6", true);
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("interrupt-before-tool");
    session.wait_for_text("tick", SCREEN_TIMEOUT);

    session.ctrl_c();
    session.wait_for_text("(interrupted)", SCREEN_TIMEOUT);
    // Let the cancelled turn finish unwinding before typing the next prompt.
    thread::sleep(Duration::from_millis(500));

    // A fresh turn must work normally after the cancellation.
    session.send_line("hello");
    session.wait_for_text("after-cancel-ok", SCREEN_TIMEOUT);
    session.send_line("/exit");
    session.wait_for_exit(Duration::from_secs(10));

    assert!(
        !marker.exists(),
        "the interrupted turn still executed its Bash tool"
    );
    let transcripts = dir.path().join(".codape/transcripts");
    let mut history = String::new();
    if let Ok(entries) = std::fs::read_dir(&transcripts) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
                history.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
    }
    assert!(
        !history.contains("tc_interrupt"),
        "an unanswered tool_use was left in the transcript:\n{history}"
    );
}

/// Reasoning is visible in the TUI, and Ctrl+E unfolds it.
///
/// The engine parsed thinking deltas for the provider round trip but emitted
/// nothing, so the one surface someone actually watches showed an answer with
/// no reasoning. The row is folded by default with a preview of its first
/// line; Ctrl+E unfolds it to the full text.
#[test]
fn reasoning_is_shown_folded_and_ctrl_e_unfolds_it() {
    let dir = setup_project_dir();
    let (_server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("reason-then-answer");

    // Wait for the answer, so the turn is over and the folded row has
    // settled; checking earlier would race the stream.
    let screen = session.wait_for_text("Here is the answer", SCREEN_TIMEOUT);
    assert!(
        screen.contains("say what I am considering"),
        "reasoning never reached the transcript:\n{screen}"
    );
    assert!(
        screen.contains("lines]"),
        "the folded row carries no line count:\n{screen}"
    );

    // Unfolded: the second line of the reasoning was not on screen while the
    // row was folded, so seeing it is proof that Ctrl+E expanded the row
    // rather than the assertion merely meeting text that was already there.
    assert!(
        !screen.contains("Second thought"),
        "the second reasoning line was visible while folded:\n{screen}"
    );
    session.send_bytes(&[0x05]); // Ctrl+E
    let screen = session.wait_for_text("Second thought", SCREEN_TIMEOUT);
    drop(session);
    assert!(
        screen.contains("Second thought"),
        "Ctrl+E did not unfold the reasoning:\n{screen}"
    );
    assert!(screen.contains("✻"), "no reasoning marker on screen");
}

/// A diff of several files lists them above the patch.
///
/// The pane was one scrolled column, so "which files are in this change" was
/// answered by paging through it. The list makes that a glance, and it marks
/// the file the pane is currently showing so the two stay in step.
#[test]
fn a_multi_file_diff_lists_its_files_above_the_patch() {
    let dir = setup_git_project_dir();
    // Different from the committed fixture — an identical rewrite is no diff
    // at all, and the point here is a patch of two files.
    std::fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b + 1\n}\n",
    )
    .expect("modify src/lib.rs");
    std::fs::write(
        dir.path().join("src/extra.rs"),
        "pub fn extra() -> u8 {\n    7\n}\n",
    )
    .expect("write src/extra.rs");
    // An untracked file is not in `git diff` at all, so the intent-to-add bit
    // has to be set before the pane is asked for the patch. Done here rather
    // than with `!git add -N` because a `!` line goes through the tool
    // dispatcher, and this session deliberately has no engine behind it.
    let status = Command::new("git")
        .args(["add", "-N", "src/extra.rs"])
        .current_dir(dir.path())
        .status()
        .expect("run git add -N");
    assert!(status.success(), "git add -N failed");

    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/diff");

    // Two files, so the list is drawn: both paths appear, each with its own
    // counts, and the patch keeps its gutter marks below the list. `+1 -1`
    // is the one-line change to `src/lib.rs` and only a list row carries a
    // per-file pair — the title counts the whole patch.
    session.wait_for_text("diff  2 file(s)", SCREEN_TIMEOUT);
    let screen = session.wait_for_text("src/extra.rs", SCREEN_TIMEOUT);
    assert!(
        screen.contains("src/lib.rs"),
        "the list is missing one of the changed files:\n{screen}"
    );
    assert!(
        screen.contains("+1 -1"),
        "the list rows carry no per-file counts:\n{screen}"
    );
    session.wait_for_text("+pub fn extra", SCREEN_TIMEOUT);
}

/// `/diff` puts the patch beside the transcript, and `/open` takes the pane back.
///
/// Before this the only way to see a diff was to let the model run `git diff`
/// as a tool, which meant a permission prompt and a wall of text in the
/// conversation. The pane shows the patch itself, coloured per line and
/// unwrapped, and a file opened over it replaces it — the pane shows one
/// thing at a time.
#[test]
fn diff_command_draws_the_patch_beside_the_transcript() {
    let dir = setup_git_project_dir();
    std::fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n\
         pub fn multiply(a: i32, b: i32) -> i32 {\n    a * b\n}\n",
    )
    .expect("modify src/lib.rs");

    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("/diff");

    // The title carries the counted summary, which is the pane's own reading
    // of the patch rather than the text git happened to print. The exact count
    // is a `diff.rs` unit test's job; here the point is that the pane counted.
    session.wait_for_text("diff  1 file(s)", SCREEN_TIMEOUT);
    // The gutter mark is what makes this a diff and not a file view: the
    // viewer would show the line without a `+` beside it.
    session.wait_for_text("+pub fn multiply", SCREEN_TIMEOUT);
    session.wait_for_text("PgUp/PgDn to scroll", SCREEN_TIMEOUT);

    session.send_line("/open src/lib.rs");
    session.wait_for_text("Opened src/lib.rs", SCREEN_TIMEOUT);
    // The pane draws one view at a time, so opening a file replaces what is
    // under the border. Waiting for the patch's own `+` line to go is the
    // same wait as the redraw, so the check below cannot read a frame from
    // before the switch — and the diff is still the first tab on the bar,
    // which is what keeps it one key away instead of one command away.
    session.wait_for_text_absent("+pub fn multiply", SCREEN_TIMEOUT);
    let screen = session.screen_text();
    drop(session);
    assert!(
        screen.contains("1:diff  1 file(s)"),
        "the diff was not kept as a tab:\n{screen}"
    );
    assert!(
        screen.contains("pub fn multiply"),
        "the file never reached the pane:\n{screen}"
    );
}

/// `Ctrl+P` changes the model and the reasoning effort without leaving the
/// session, and both changes are visible afterwards.
///
/// The effort has to reach the engine, not just the dialog: the client is
/// built at startup, so an effort that only changed the REPL would be a
/// setting the provider never hears about. The model has to reach the
/// statusline for the same reason — a switch nobody can see is not a switch.
#[test]
fn ctrl_p_changes_the_model_and_effort_in_session() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_bytes(&[0x10]); // Ctrl+P
    session.wait_for_text("Effort: off", SCREEN_TIMEOUT);
    session.wait_for_text("[tab] model/effort", SCREEN_TIMEOUT);

    // The model list opens on the model in use and the next entry is `opus`;
    // then Tab moves focus to the effort, the arrow raises it one step, and
    // Enter applies both halves as one decision.
    session.right();
    let screen = session.wait_for_text("▸ claude-opus-5-5", SCREEN_TIMEOUT);
    assert!(
        screen.contains("▸ claude-opus-5-5"),
        "the picker did not move to the next model:\n{screen}"
    );
    session.send_bytes(b"\t");
    session.right();
    session.send_bytes(b"\r");
    let raw = session.wait_for_raw_text("claude-opus-5-5 · effort low", SCREEN_TIMEOUT);
    assert!(
        squeeze_whitespace(&raw).contains(&squeeze_whitespace("claude-opus-5-5 · effort low")),
        "the applied choice was not reported:\n{raw}"
    );

    session.send_line("/effort");
    let screen = session.wait_for_text("Reasoning effort: low", SCREEN_TIMEOUT);
    let statusline_row = screen
        .lines()
        .find(|line| line.contains("tok:"))
        .unwrap_or_else(|| panic!("no statusline row:\n{screen}"));
    drop(session);
    assert!(
        screen.contains("Reasoning effort: low"),
        "the picker changed the dialog but not the session:\n{screen}"
    );
    assert!(
        statusline_row.contains("claude-opus-5-5"),
        "the statusline still shows the old model: {statusline_row}"
    );
}

/// The welcome page names the provider the session actually talks to, and the
/// directory it works in.
///
/// The provider row is the one that could silently be wrong: it is derived from
/// the same configuration the client was built from, and a page that read the
/// environment at draw time instead could name Anthropic while requests went to
/// a local mock. The mock server is on `127.0.0.1`, so seeing that host on the
/// page proves the label follows the endpoint rather than the protocol.
/// `Alt+E` changes the reasoning effort alone, and the change reaches the
/// session.
///
/// The model picker changes both halves, which means Tab and a model list to
/// walk past when the only question is "how hard should this one think". The
/// slider asks that one question, and the notification afterwards is how a
/// person confirms the file was applied rather than only shown.
#[test]
fn alt_e_changes_only_the_effort() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_bytes(b"\x1be"); // Alt+E
    session.wait_for_text("Reasoning effort", SCREEN_TIMEOUT);
    session.wait_for_text("◆off", SCREEN_TIMEOUT);

    // Two steps up from off is `medium`, and Enter applies it.
    session.right();
    session.right();
    session.wait_for_text("◆medium", SCREEN_TIMEOUT);
    session.send_bytes(b"\r");
    session.wait_for_text("Reasoning effort: medium", SCREEN_TIMEOUT);

    // Re-opening lands on what was applied, and Esc leaves it alone: a slider
    // whose handle moved the session as it moved would make cancelling
    // impossible.
    session.send_bytes(b"\x1be");
    session.wait_for_text("◆medium", SCREEN_TIMEOUT);
    session.right();
    session.send_bytes(b"\x1b");
    // The box, not the word: the notification from the apply is still on the
    // notification row and it says "Reasoning effort" too.
    session.wait_for_text_absent("[esc] cancel", SCREEN_TIMEOUT);

    // The dialog closed and the effort is the session's, not just the box's.
    session.send_line("/effort");
    let screen = session.wait_for_text("Reasoning effort: medium", SCREEN_TIMEOUT);
    drop(session);
    assert!(
        screen.contains("Reasoning effort: medium"),
        "the slider applied a level the session does not have:\n{screen}"
    );
}

/// `alt+m` runs the configured command and puts its stdout on the prompt.
///
/// The microphone is the command's; what this proves is the half Codape owns:
/// the setting is read from the session's own config home, the command runs in
/// the session's working directory, and the last line it prints lands at the
/// cursor rather than replacing what was typed.
#[test]
fn alt_m_transcribes_onto_the_prompt() {
    let dir = setup_project_dir();
    // A stand-in for a recogniser: prints a banner, then the words. The
    // banner is what makes "last non-empty line" the rule worth testing —
    // a script that logs before it answers is the normal case.
    std::fs::write(
        dir.path().join("stt.sh"),
        "#!/bin/sh\necho 'listening...' >&2\necho \"fix the failing test\"\n",
    )
    .expect("write stt.sh");
    let home = tempfile::tempdir().expect("home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 3, "telemetry_enabled": false,
            "voice": {"command": "sh stt.sh"}}"#,
    )
    .expect("settings");

    // The flag is off by default, so a machine that must not listen is
    // silent unless someone opted in. `alt+m` and `/voice` read the same flag.
    let mut session = PtySession::launch_with_home(
        dir.path(),
        &[(
            "CODAPE_FEATURE_FLAGS".to_string(),
            "+voice_mode".to_string(),
        )],
        "claude-sonnet-4-6",
        home.path(),
    );
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    // Something already typed, so "inserted at the cursor" is distinguishable
    // from "replaced the line".
    session.send_text("Please ");
    session.send_bytes(b"\x1bm"); // Alt+M
    let screen = session.wait_for_text("Transcribed onto the prompt", SCREEN_TIMEOUT);
    drop(session);

    assert!(
        screen.contains("Please fix the failing test"),
        "the transcript did not land after what was typed:\n{screen}"
    );
}

/// With no command configured, the key says so rather than doing nothing.
#[test]
fn alt_m_without_a_configured_command_says_how_to_set_one() {
    let dir = setup_project_dir();
    let home = tempfile::tempdir().expect("home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 3, "telemetry_enabled": false}"#,
    )
    .expect("settings");
    let mut session = PtySession::launch_with_home(
        dir.path(),
        &[(
            "CODAPE_FEATURE_FLAGS".to_string(),
            "+voice_mode".to_string(),
        )],
        "claude-sonnet-4-6",
        home.path(),
    );
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_bytes(b"\x1bm"); // Alt+M
    let screen = session.wait_for_text("voice.command", SCREEN_TIMEOUT);
    drop(session);
    assert!(
        screen.contains("settings.json"),
        "the notice does not say where to put the command:\n{screen}"
    );
}

/// Two views, a bar that names them, and a key that walks between them.
///
/// `/open` then `/open` has to leave both on the shelf: the second file is
/// what is drawn, and `a` is one key away rather than one command away.
#[test]
fn the_pane_keeps_opened_files_as_tabs() {
    let dir = setup_project_dir();
    std::fs::write(
        dir.path().join("a.rs"),
        "pub fn alpha() -> u8 {\n    1\n}\n",
    )
    .expect("write a.rs");
    std::fs::write(dir.path().join("b.rs"), "pub fn beta() -> u8 {\n    2\n}\n")
        .expect("write b.rs");
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("/open a.rs");
    session.wait_for_text("Opened a.rs", SCREEN_TIMEOUT);
    session.send_line("/open b.rs");
    // One tab is not a bar; the second is what makes it appear.
    let screen = session.wait_for_text("1:a.rs", SCREEN_TIMEOUT);
    assert!(
        screen.contains("2:b.rs"),
        "the bar does not name both views:\n{screen}"
    );
    assert!(
        screen.contains("pub fn beta"),
        "the second view is not the one drawn:\n{screen}"
    );

    // Alt+Left is what a terminal sends as ESC [ 1 ; 3 D. Coming back to `a`
    // is the tab's own content, not a re-reading of the file.
    session.send_bytes(b"\x1b[1;3D");
    let screen = session.wait_for_text("pub fn alpha", SCREEN_TIMEOUT);
    assert!(
        !screen.contains("pub fn beta"),
        "both views were on screen at once:\n{screen}"
    );

    // And forward again, wrapping past the end to the one just left.
    session.send_bytes(b"\x1b[1;3C");
    session.wait_for_text("pub fn beta", SCREEN_TIMEOUT);
}

#[test]
fn the_welcome_page_names_the_configured_provider_and_directory() {
    let dir = setup_project_dir();
    let (server, session) = session_with_static_server(dir.path());
    // Same rule as `startup_renders_prompt_and_default_regions`: the banner
    // paints before the card's session rows — `unknown_session_facts_are_left
    // _out_of_the_card` in `codape-ui` pins the banner-only frame as a real
    // state — so waiting on the wordmark can capture a screen where the
    // provider was not yet known. Wait for the row this test checks last
    // (`Directory` is the card's final line), then assert all of them.
    let screen = session.wait_for_text("Directory", SCREEN_TIMEOUT);
    drop(session);
    drop(server);

    assert!(
        screen.contains("Provider"),
        "the card has no provider row:\n{screen}"
    );
    assert!(
        screen.contains("127.0.0.1"),
        "the provider row does not name the configured endpoint:\n{screen}"
    );
    assert!(
        screen.contains("Directory"),
        "the card has no directory row:\n{screen}"
    );
    assert!(
        screen.contains("Model"),
        "the card has no model row:\n{screen}"
    );
}

/// The surfaces that were only reachable by typing a slash command, driven by
/// their keys through a real terminal.
///
/// These four keys are the ones the goal named as missing: a list you can
/// choose from (`Ctrl+Y` for themes), a help page (`Alt+H`), and a transcript
/// that can take the whole screen (`Ctrl+T`). A unit test that calls
/// `handle_key_event` proves the branch exists; this proves the bytes a
/// terminal actually sends reach it, and that what appears is a dialog rather
/// than a line of text scrolled into the transcript.
#[test]
fn the_list_surfaces_open_from_their_keys() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    // Ctrl+Y: the theme list, with a filter line and the sessions's current
    // theme marked. Typing narrows it; Enter applies the highlighted row.
    session.send_bytes(&[0x19]);
    session.wait_for_text("Filter:", SCREEN_TIMEOUT);
    let screen = session.wait_for_text("current", SCREEN_TIMEOUT);
    assert!(
        screen.contains("Theme"),
        "the list did not name itself:\n{screen}"
    );
    session.send_text("lig");
    session.enter();
    session.wait_for_text("Theme changed to: light", SCREEN_TIMEOUT);

    // Alt+H: the help page. It is generated from the binding table, so the
    // page has to carry a key rather than only prose.
    session.send_bytes(b"\x1bh");
    let screen = session.wait_for_text("Keybindings", SCREEN_TIMEOUT);
    assert!(
        screen.contains("Keybindings"),
        "the help page did not open:\n{screen}"
    );
    session.wait_for_text("alt+v", SCREEN_TIMEOUT);
    // The page is taller than its box, so the last section is reached by
    // scrolling rather than by being on the first screenful. Two pages to be
    // sure it gets there; the second is clamped at the bottom, so it cannot
    // scroll past.
    session.page_down();
    session.page_down();
    session.wait_for_text("Give the transcript the whole screen", SCREEN_TIMEOUT);

    // Wait for the text this page actually ends on, not for the page's first
    // line. `Keybindings` is the body's first row and the two page-downs above
    // have scrolled it away, so waiting for *it* to disappear returned before
    // the `esc` was read: the next byte was written into the same pty read and
    // crossterm parsed `ESC` followed by `0x14` as Alt+Ctrl+t (its own
    // `test_alt_ctrl` pins that shape). That chord is `Ctrl+T` with a stray
    // ALT, so the full-screen toggle never fired and the leftover `t` was typed
    // into the prompt — the CI screen showed a lone `❯ t`.
    session.esc();
    session.wait_for_text_absent("Give the transcript the whole screen", SCREEN_TIMEOUT);

    // Ctrl+T: the transcript takes every row and one footer row says how to
    // get back.
    session.send_bytes(&[0x14]);
    let screen = session.wait_for_text("returns to the prompt", SCREEN_TIMEOUT);
    assert!(
        !screen.contains('❯'),
        "the prompt stayed on screen in the full-screen transcript:\n{screen}"
    );
    session.send_bytes(&[0x14]);
    session.wait_for_text("❯", SCREEN_TIMEOUT);
}

/// Images attached to the next turn can be seen and taken back.
///
/// The pending list was write-only: `--image`, `@path` and Ctrl+V all filled
/// it, and nothing on screen ever said what was in it or offered a way to drop
/// one. The browser is that surface, so this drives it through the key rather
/// than through a builder, and checks both halves of the promise — the picture
/// can be looked at, and removing it means the next turn sends nothing.
#[test]
fn the_attachment_browser_shows_and_drops_a_pending_image() {
    let dir = setup_project_dir();
    // A PNG header is enough: nothing here decodes one, and the caption is
    // drawn from the media type.
    let shot = dir.path().join("shot.png");
    std::fs::write(&shot, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]).expect("write png");

    let mut session = PtySession::launch_with_args(
        dir.path(),
        &[],
        "claude-sonnet-4-6",
        false,
        &["--image", shot.to_str().expect("path")],
    );
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_bytes(b"\x1bv"); // Alt+V
    let screen = session.wait_for_text("Attached images", SCREEN_TIMEOUT);
    assert!(
        screen.contains("image/png"),
        "the attached picture is not listed:\n{screen}"
    );

    // Narrow to the remove row and take it. Typing is the filter, so the word
    // is what narrows, and the highlight lands on the only row left.
    session.send_text("remove");
    session.enter();
    session.wait_for_text("the next turn sends no images", SCREEN_TIMEOUT);

    // With nothing left, the browser says so instead of showing an empty box.
    session.wait_for_text_absent("Attached images", SCREEN_TIMEOUT);
    session.send_bytes(b"\x1bv");
    let empty = session.wait_for_text("No images attached", SCREEN_TIMEOUT);
    assert!(
        empty.contains("No images attached"),
        "the empty list does not say it is empty:\n{empty}"
    );
    session.esc();
    session.wait_for_text_absent("No images attached", SCREEN_TIMEOUT);

    // The session is still usable after closing the list.
    session.send_line("/status");
    session.wait_for_text("System Status", SCREEN_TIMEOUT);
}

/// The rewind list is drawn from the engine's messages, so it needs a turn.
#[test]
fn the_rewind_list_lists_the_turns_messages() {
    let dir = setup_project_dir();
    let (server, mut session) = session_with_static_server(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_line("hello");
    session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    // The rewind list reads the engine's messages, which are only restored
    // to the session when the turn ends: opening it mid-stream renders the
    // "Nothing to rewind to" placeholder and never refreshes.
    session.wait_for_turn_complete(SCREEN_TIMEOUT);

    session.send_bytes(b"\x1br"); // Alt+R
    let screen = session.wait_for_text("Rewind to message", SCREEN_TIMEOUT);
    assert!(
        screen.contains("hello"),
        "the list has no row for the prompt that was sent:\n{screen}"
    );
    session.esc();
    session.wait_for_text_absent("Rewind to message", SCREEN_TIMEOUT);
    // The session is still usable after closing the list.
    session.send_line("/status");
    let screen = session.wait_for_text("System Status", SCREEN_TIMEOUT);
    drop(session);
    drop(server);
    assert!(screen.contains("System Status"));
}

/// The plugin browser's first row starts an install.
///
/// The browser used to be able to switch and pin a plugin and nothing else:
/// the one verb that adds to the list was reachable only by typing
/// `/plugin install <source>`, which is the command this row is supposed to be
/// a front for. It opens a field rather than installing a highlighted row,
/// because a source is a path, a remote or a marketplace name and a row has
/// nothing to put in it.
#[test]
fn the_plugin_browser_can_start_an_install() {
    let dir = setup_project_dir();
    let plugin = dir.path().join("plugin-under-test");
    std::fs::create_dir_all(&plugin).expect("create plugin dir");
    std::fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"under-test","version":"0.1.0","description":"a fixture"}"#,
    )
    .expect("write manifest");

    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_bytes(b"\x1bp"); // Alt+P
    let screen = session.wait_for_text("Plugins", SCREEN_TIMEOUT);
    assert!(
        screen.contains("install a plugin"),
        "the browser has no install row:\n{screen}"
    );

    // The install row is first, so Enter with no filter takes it.
    session.enter();
    let screen = session.wait_for_text("Install a plugin from", SCREEN_TIMEOUT);
    assert!(
        screen.contains("marketplace name"),
        "the field does not say what a source can be:\n{screen}"
    );

    session.send_text(plugin.to_str().expect("utf-8 path"));
    session.enter();
    // Wait for where the install *lands*, not for the "Installing..." line it
    // passes through: a directory source installs in milliseconds, and a
    // needle that is already gone by the next frame is a race, not a check.
    let screen = session.wait_for_text("Installed to", SCREEN_TIMEOUT);
    drop(session);
    assert!(
        screen.contains(".codape/plugins/under-test"),
        "the install went somewhere else:\n{screen}"
    );
    assert!(
        std::fs::metadata(plugin.join("plugin.json")).is_ok(),
        "the fixture was consumed rather than read"
    );
}

/// Ctrl+S sets the line aside and Ctrl+S brings it back.
///
/// The slot would be useless if nothing showed it: a prompt that disappears
/// with no trace is a prompt people think they lost. So this drives the key
/// through a real terminal and checks both halves — the line leaves, the rule
/// above the input says what is held, and the next press returns it.
#[test]
fn the_stash_key_sets_the_line_aside_and_takes_it_back() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_text("a long question about the diff");
    session.wait_for_text("a long question about the diff", SCREEN_TIMEOUT);

    // Ctrl+S is 0x13.
    session.send_bytes(&[0x13]);
    let screen = session.wait_for_text("set aside: a long question", SCREEN_TIMEOUT);
    assert!(
        !screen.contains("❯ a long question"),
        "the line stayed on the prompt after being set aside:\n{screen}"
    );

    // A second press, with nothing typed in between, puts it back and clears
    // the badge.
    session.send_bytes(&[0x13]);
    session.wait_for_text("❯ a long question about the diff", SCREEN_TIMEOUT);
    session.wait_for_text_absent("set aside:", SCREEN_TIMEOUT);
}

/// Alt+C opens the settings menu over the same file the commands write.
///
/// Enter steps the highlighted row and leaves the menu up — adjusting several
/// settings is the point — and the file is written as the row changes. Vim
/// mode is the row chosen here because it is live: the footer badge in the
/// session is the proof that the running session adopted it, not just the
/// file.
#[test]
fn the_settings_menu_steps_a_value_and_keeps_itself_open() {
    let dir = setup_project_dir();
    let mut session = session_without_engine(dir.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_bytes(b"\x1bc"); // Alt+C
    let screen = session.wait_for_text("Settings", SCREEN_TIMEOUT);
    assert!(
        screen.contains("Filter: "),
        "Alt+C did not open the settings menu:\n{screen}"
    );
    assert!(
        screen.contains("Permission mode"),
        "the menu does not list the rows it knows:\n{screen}"
    );
    assert!(
        screen.contains("· next session"),
        "a row that only applies at the next start does not say so:\n{screen}"
    );

    // Narrow to the vim row and flip it. The filter is typed into the menu,
    // so the highlight is on that row by the time Enter lands.
    session.send_text("vim");
    session.wait_for_text("Filter: vim", SCREEN_TIMEOUT);
    session.enter();
    session.wait_for_text("Vim mode: on", SCREEN_TIMEOUT);

    // The menu stayed up: its filter line is still drawn.
    session.wait_for_text("Filter: vim", SCREEN_TIMEOUT);

    session.esc();
    session.wait_for_text_absent("Filter:", SCREEN_TIMEOUT);

    // The write landed in the config home this session was given.
    let written = std::fs::read_to_string(session.config_home().join("settings.json"))
        .expect("settings.json written by the menu");
    let parsed: serde_json::Value = serde_json::from_str(&written).expect("valid json");
    assert_eq!(
        parsed["vim_mode"],
        serde_json::Value::Bool(true),
        "{written}"
    );
}

/// Ctrl+X hands the line to `$EDITOR` and takes back what the editor saved.
///
/// The editor here is a script that rewrites the file it is given, which is
/// exactly the contract: the path is the last argument, the exit status says
/// whether to keep the file, and the file is the answer. The session has to
/// come back too — the alternate screen and raw mode are the editor's while it
/// runs, and the prompt has to be drawable afterwards.
#[test]
fn the_external_editor_key_replaces_the_line_with_what_the_editor_saved() {
    let dir = setup_project_dir();
    let home = tempfile::tempdir().expect("shared home");
    let editor = home.path().join("fake-editor.sh");
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf 'a prompt written in the editor\\n\\nsecond block\\n' > \"$1\"\n",
    )
    .expect("write editor script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755))
            .expect("chmod editor");
    }
    std::fs::write(
        home.path().join("settings.json"),
        serde_json::json!({
            "config_version": 4,
            "telemetry_enabled": false,
            "editor": editor.to_str().expect("utf-8 path"),
        })
        .to_string(),
    )
    .expect("settings");

    let mut session =
        PtySession::launch_with_home(dir.path(), &[], "claude-sonnet-4-6", home.path());
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);
    session.send_text("half a thought");
    session.wait_for_text("half a thought", SCREEN_TIMEOUT);

    session.send_bytes(&[0x18]); // Ctrl+X
    let screen = session.wait_for_text("Prompt loaded from", SCREEN_TIMEOUT);
    // The first line of the file is on the prompt, and the trailing newline
    // the editor added is gone; the deliberate blank line between the two
    // paragraphs is not.
    assert!(
        screen.contains("a prompt written in the editor"),
        "the editor's text did not reach the prompt:\n{screen}"
    );
    assert!(
        !screen.contains("half a thought"),
        "the line kept its old text after the editor saved:\n{screen}"
    );

    // The session is usable: the prompt takes input and the screen is the TUI
    // again rather than the editor's last frame.
    session.send_text(" tail");
    session.wait_for_text("second block", SCREEN_TIMEOUT);
}

/// A mod's panel is drawn by the host, beside the conversation, and stays.
///
/// The mod sends only the operation (`$.ui.panel(slot, ...)`); the rows appear
/// because the terminal keeps a slot store of its own, not because the mod
/// appended a transcript block. The proof is that the panel is on screen in a
/// frame the transcript's text did not produce and sits above the prompt row.
#[test]
fn a_mod_panel_stays_on_screen_beside_the_conversation() {
    let dir = setup_project_dir();
    let mods = tempfile::tempdir().expect("mods dir");
    std::fs::write(
        mods.path().join("status.js"),
        "function register(on) { on('UserPromptSubmit', '*', function ($) { \
         $.ui.panel('build', $.ui.text('mod-panel-here')); }); }",
    )
    .expect("write mod");

    let mods_dir = mods.path().to_string_lossy().into_owned();
    let (_server, mut session) = session_with_static_server_envs(
        dir.path(),
        &[("CODAPE_MODS", "1"), ("CODAPE_MODS_DIR", &mods_dir)],
    );
    session.wait_for_text(WELCOME_READY, SCREEN_TIMEOUT);

    session.send_line("hello");
    let screen = session.wait_for_text("mod-panel-here", SCREEN_TIMEOUT);

    let rows: Vec<&str> = screen.lines().collect();
    let panel_row = rows
        .iter()
        .position(|row| row.contains("mod-panel-here"))
        .expect("the panel row");
    let prompt_row = rows
        .iter()
        .position(|row| row.contains('❯'))
        .expect("the prompt row");
    assert!(
        panel_row < prompt_row,
        "the panel drew below the prompt (panel {panel_row}, prompt {prompt_row}):\n{screen}"
    );

    // Panels are not transcript content: the turn's own text is still there,
    // and the panel did not replace it.
    let screen = session.wait_for_text("Hello!", SCREEN_TIMEOUT);
    assert!(
        screen.contains("mod-panel-here"),
        "the panel did not survive the turn's transcript update:\n{screen}"
    );

    // A session that keeps running keeps the panel: a prompt repaints the
    // frame without consulting the mod again.
    session.send_text("still here");
    let screen = session.wait_for_text("still here", SCREEN_TIMEOUT);
    assert!(
        screen.contains("mod-panel-here"),
        "the panel left the screen on an unrelated repaint:\n{screen}"
    );
}
