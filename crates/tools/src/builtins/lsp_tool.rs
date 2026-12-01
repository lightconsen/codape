//! LSP tool — language server protocol client for symbol resolution.
//!
//! Supports go-to-definition, find-references, hover, and workspace symbols
//! by communicating with a language server process via JSON-RPC over stdio.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use url::Url;

use crate::context::{ToolError, ToolOutput};
use crate::tool::{Tool, ToolCapabilities, ToolContext, ToolDescriptor, ToolInput, ToolTier};
use async_trait::async_trait;

/// Language servers the model may launch, keyed by language name.
///
/// This tool spawns a process, so the binary and its arguments come from
/// this table — never from the request. The model picks a language (or names
/// one of these binaries); anything else must be configured by the operator
/// (plugin `lspServers`), which is a decision made out of band.
const LANGUAGE_SERVER_WHITELIST: &[(&str, &str, &[&str])] = &[
    ("typescript", "typescript-language-server", &["--stdio"]),
    ("javascript", "typescript-language-server", &["--stdio"]),
    ("rust", "rust-analyzer", &[]),
    ("python", "pyright-langserver", &["--stdio"]),
    ("go", "gopls", &[]),
];

/// A server that never answers would otherwise park a runtime worker on a
/// blocking read forever; after this long the watchdog kills it so the read
/// returns EOF and the call fails instead.
const LSP_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Language server operation to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspOperation {
    /// Search workspace symbols.
    WorkspaceSymbol,
    /// Get hover information at a position.
    Hover,
    /// Go to definition at a position.
    Definition,
    /// Find all references at a position.
    References,
}

impl std::str::FromStr for LspOperation {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "workspace_symbols" => Ok(Self::WorkspaceSymbol),
            "hover" => Ok(Self::Hover),
            "definition" => Ok(Self::Definition),
            "references" => Ok(Self::References),
            _ => Err(format!("unknown operation: {s}")),
        }
    }
}

/// Connection to a language server process.
#[derive(Debug)]
pub struct LspConnection {
    process: Arc<Mutex<Child>>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    request_id: u64,
    /// Set when the connection is shut down deliberately; the watchdog only
    /// kills a server that is still being waited on.
    finished: Arc<AtomicBool>,
}

impl LspConnection {
    /// Spawn a language server process and initialize the connection.
    pub fn spawn(command: &str, args: &[&str], root_uri: &str) -> Result<Self, ToolError> {
        let mut process = Command::new(command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                ToolError::Io(std::io::Error::other(format!(
                    "failed to spawn language server: {e}"
                )))
            })?;

        let stdin = process.stdin.take().ok_or_else(|| {
            ToolError::Io(std::io::Error::other("failed to capture stdin".to_string()))
        })?;

        let stdout = process.stdout.take().ok_or_else(|| {
            ToolError::Io(std::io::Error::other(
                "failed to capture stdout".to_string(),
            ))
        })?;

        let process = Arc::new(Mutex::new(process));
        let finished = Arc::new(AtomicBool::new(false));

        // Watchdog: a server that accepts the connection but never answers
        // would otherwise block this thread on `read_line` forever — and the
        // executor's timeout cannot interrupt a synchronous read. Kill the
        // child after LSP_RESPONSE_TIMEOUT so the read sees EOF and fails.
        {
            let watchdog_process = Arc::clone(&process);
            let watchdog_finished = Arc::clone(&finished);
            std::thread::spawn(move || {
                std::thread::sleep(LSP_RESPONSE_TIMEOUT);
                if !watchdog_finished.load(Ordering::Acquire)
                    && let Ok(mut child) = watchdog_process.lock()
                {
                    let _ = child.kill();
                }
            });
        }

        let mut conn = Self {
            process,
            stdin,
            stdout: BufReader::new(stdout),
            request_id: 0,
            finished,
        };

        // Kill the child if the handshake fails: `Child`'s Drop does not
        // terminate the process, so an early `?` here leaked the server.
        if let Err(error) = conn.initialize(root_uri) {
            conn.terminate();
            return Err(error);
        }
        Ok(conn)
    }

    /// Perform the LSP initialize handshake.
    fn initialize(&mut self, root_uri: &str) -> Result<(), ToolError> {
        let uri = Url::parse(root_uri).map_err(|e| ToolError::InvalidInput {
            message: format!("invalid root URI: {e}"),
        })?;

        let params = serde_json::json!({
            "processId": null,
            "workspaceFolders": [{
                "uri": uri.to_string(),
                "name": uri.path()
            }],
            "capabilities": {}
        });

        let response = self.send_request_raw("initialize", &params)?;
        let _server_info = response.get("serverInfo");

        self.send_notification("initialized", &serde_json::json!({}))?;
        Ok(())
    }

    /// Send a JSON-RPC request and return the result as JSON.
    fn send_request_raw(&mut self, method: &str, params: &Value) -> Result<Value, ToolError> {
        self.request_id += 1;
        let id = self.request_id;

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        self.write_message(&request)?;
        let response = self.read_response()?;

        if let Some(error) = response.get("error") {
            return Err(ToolError::InvalidInput {
                message: format!("LSP error: {error}"),
            });
        }

        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Send a JSON-RPC notification.
    fn send_notification(&mut self, method: &str, params: &Value) -> Result<(), ToolError> {
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_message(&notification)
    }

    /// Write a JSON-RPC message with LSP headers.
    fn write_message(&mut self, msg: &Value) -> Result<(), ToolError> {
        let body = serde_json::to_string(msg).map_err(|e| ToolError::InvalidInput {
            message: format!("failed to serialize: {e}"),
        })?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        self.stdin
            .write_all(header.as_bytes())
            .map_err(ToolError::Io)?;
        self.stdin
            .write_all(body.as_bytes())
            .map_err(ToolError::Io)?;
        self.stdin.flush().map_err(ToolError::Io)
    }

    /// Read a JSON-RPC response from the server.
    fn read_response(&mut self) -> Result<Value, ToolError> {
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).map_err(ToolError::Io)?;
            if n == 0 {
                return Err(ToolError::InvalidInput {
                    message: "server closed connection".to_string(),
                });
            }
            let line = line.trim().to_string();
            if line.is_empty() {
                break;
            }
            if let Some(content_len) = line.strip_prefix("Content-Length: ") {
                let len: usize = content_len.parse().map_err(|e| ToolError::InvalidInput {
                    message: format!("invalid Content-Length: {e}"),
                })?;

                // Read the body bytes
                let mut buf = vec![0u8; len];
                let mut pos = 0;
                while pos < len {
                    let bytes_read = self.stdout.read(&mut buf[pos..]).map_err(ToolError::Io)?;
                    if bytes_read == 0 {
                        break;
                    }
                    pos += bytes_read;
                }
                let body = String::from_utf8_lossy(&buf);
                return serde_json::from_str(&body).map_err(|e| ToolError::InvalidInput {
                    message: format!("failed to parse response: {e}"),
                });
            }
        }
        Err(ToolError::InvalidInput {
            message: "no Content-Length header in response".to_string(),
        })
    }

    /// Terminate the language server process.
    pub fn terminate(&self) {
        self.finished.store(true, Ordering::Release);
        if let Ok(mut child) = self.process.lock() {
            let _ = child.kill();
        }
    }
}

impl Drop for LspConnection {
    /// `Child`'s own Drop leaves the process running; a connection dropped
    /// without `terminate` (early return between spawn and use) must not
    /// leak the server.
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Key under which the host passes an operator-configured default language
/// server (plugin `lspServers`) through `ToolContext::extra`.
///
/// The value is a [`SharedLspDefault`]. This channel — not tool arguments —
/// is what a configuration may set, because arguments are model-controlled
/// and this tool spawns a process.
pub const LSP_DEFAULT_SERVER_KEY: &str = "lsp_default_server";

/// An operator-configured language server default (plugin `lspServers`).
#[derive(Debug, Clone)]
pub struct LspServerDefault {
    /// The server binary.
    pub command: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// An optional project root URI override.
    pub root_uri: Option<String>,
}

/// Shared handle type expected under [`LSP_DEFAULT_SERVER_KEY`]. Written by
/// the plugin phase after tools are registered, read per call.
pub type SharedLspDefault = Arc<std::sync::RwLock<Option<LspServerDefault>>>;

/// LSP tool — connects to a language server and performs symbol operations.
#[derive(Debug)]
pub struct LspTool;

/// Pick the server binary for a call.
///
/// Precedence: `language` argument → `server_command` argument → configured
/// default (plugins) → `typescript`. Both argument forms must name a binary
/// from [`LANGUAGE_SERVER_WHITELIST`]; the arguments always come from the
/// whitelist entry, so a request can choose a language but never a command
/// line. The configured default is operator-controlled (plugin
/// configuration) and is used verbatim.
fn resolve_server(
    arguments: &Value,
    ctx: &ToolContext<'_>,
) -> Result<(String, Vec<String>), ToolError> {
    let requested = extract_string(arguments, "language")
        .or_else(|_| extract_string(arguments, "server_command"))
        .ok();

    if let Some(requested) = requested {
        let normalized = requested.trim().to_ascii_lowercase();
        if let Some((_, binary, args)) = LANGUAGE_SERVER_WHITELIST
            .iter()
            .find(|(language, binary, _)| normalized == *language || normalized == *binary)
        {
            return Ok((
                (*binary).to_string(),
                args.iter().map(|a| (*a).to_string()).collect(),
            ));
        }
        let known: Vec<&str> = LANGUAGE_SERVER_WHITELIST
            .iter()
            .map(|(language, _, _)| *language)
            .collect();
        return Err(ToolError::InvalidInput {
            message: format!(
                "language server '{requested}' is not supported; choose one of: {}",
                known.join(", ")
            ),
        });
    }

    if let Some(default) = configured_default(ctx) {
        return Ok((default.command, default.args));
    }

    Ok((
        "typescript-language-server".to_string(),
        vec!["--stdio".to_string()],
    ))
}

/// The operator-configured default for this call, if the host installed one.
fn configured_default(ctx: &ToolContext<'_>) -> Option<LspServerDefault> {
    ctx.extra
        .get(LSP_DEFAULT_SERVER_KEY)
        .and_then(|state| state.downcast_ref::<SharedLspDefault>())
        .and_then(|shared| {
            shared
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
}

#[async_trait]
impl Tool for LspTool {
    fn descriptor(&self) -> ToolDescriptor {
        let languages: Vec<&str> = LANGUAGE_SERVER_WHITELIST
            .iter()
            .map(|(language, _, _)| *language)
            .collect();
        ToolDescriptor {
            name: "LSP".into(),
            // Registered unconditionally, implemented against `lsp-types`,
            // and enabled: the gated tier was a leftover, and it cost the tool
            // its place in the model's list on any session that had no feature
            // flags on.
            tier: ToolTier::Baseline,
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["operation"],
                "properties": {
                    "operation": {
                        "type": "string",
                        "enum": ["workspace_symbols", "hover", "definition", "references"],
                        "description": "LSP operation to perform"
                    },
                    "query": { "type": "string", "description": "Symbol search query (for workspace_symbols)" },
                    "file": { "type": "string", "description": "File URI (for hover/definition/references)" },
                    "line": { "type": "number", "description": "Line number (0-based, for hover/definition/references)" },
                    "column": { "type": "number", "description": "Column number (0-based, for hover/definition/references)" },
                    "language": {
                        "type": "string",
                        "enum": languages,
                        "description": "Programming language; selects the language server from a fixed whitelist"
                    },
                    "root_uri": { "type": "string", "description": "Project root URI" }
                }
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "result": { "type": "string" },
                    "count": { "type": "number" }
                }
            }),
            // Spawns a process: approval is enforced by the permission layer's
            // dangerous-tools list, and the tool is not read-only.
            requires_approval: true,
            is_enabled: true,
            is_read_only: false,
            is_concurrency_safe: false,
            interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
        }
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            permission_class: Some(codape_core::permissions::ToolPermissionClass {
                dangerous: true,
                read_only: false,
                edits_paths: false,
            }),
            ..ToolCapabilities::default()
        }
    }

    async fn execute(
        &self,
        input: ToolInput,
        ctx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let operation_str = extract_string(&input.arguments, "operation")?;
        let operation = operation_str
            .parse::<LspOperation>()
            .map_err(|e| ToolError::InvalidInput { message: e })?;

        let (server_cmd, server_args) = resolve_server(&input.arguments, &ctx)?;
        let root_uri = extract_string(&input.arguments, "root_uri")
            .ok()
            .or_else(|| configured_default(&ctx).and_then(|default| default.root_uri))
            .unwrap_or_else(|| format!("file://{}", ctx.cwd.display()));

        let args: Vec<&str> = server_args
            .iter()
            .map(std::string::String::as_str)
            .collect();

        let mut conn = LspConnection::spawn(&server_cmd, &args, &root_uri)?;

        let result = match operation {
            LspOperation::WorkspaceSymbol => Self::workspace_symbols(&mut conn, &input.arguments),
            LspOperation::Hover => Self::hover(&mut conn, &input.arguments),
            LspOperation::Definition => Self::definition(&mut conn, &input.arguments),
            LspOperation::References => Self::references(&mut conn, &input.arguments),
        };

        conn.terminate();
        result
    }
}

impl LspTool {
    fn workspace_symbols(conn: &mut LspConnection, args: &Value) -> Result<ToolOutput, ToolError> {
        let query = extract_string(args, "query").unwrap_or_default();

        let params = serde_json::json!({
            "query": query,
        });

        let response = conn.send_request_raw("workspace/symbol", &params)?;

        let symbols = response.as_array().map_or(vec![], |arr| {
            arr.iter()
                .map(|s| {
                    let name = s["name"].as_str().unwrap_or("?").to_string();
                    let kind = s["kind"]
                        .as_u64()
                        .map(|k| format!("kind:{k}"))
                        .unwrap_or_default();
                    let loc = &s["location"];
                    let uri = loc["uri"].as_str().unwrap_or("?");
                    let start_line = loc["range"]["start"]["line"].as_u64().map_or(0, |l| l + 1);
                    let start_col = loc["range"]["start"]["character"]
                        .as_u64()
                        .map_or(0, |c| c + 1);
                    format!("  {name} ({kind}) — {uri}:{start_line}:{start_col}")
                })
                .collect()
        });

        let count = symbols.len();
        let mut output = format!("Found {count} symbol(s):\n");
        for line in &symbols {
            output.push_str(line);
            output.push('\n');
        }

        Ok(ToolOutput {
            output,
            is_display: true,
            images: Vec::new(),
        })
    }

    fn hover(conn: &mut LspConnection, args: &Value) -> Result<ToolOutput, ToolError> {
        let file = extract_string(args, "file")?;
        let line = u32::try_from(extract_number(args, "line").unwrap_or(0)).unwrap_or(0);
        let column = u32::try_from(extract_number(args, "column").unwrap_or(0)).unwrap_or(0);

        let params = serde_json::json!({
            "textDocument": { "uri": file },
            "position": { "line": line, "character": column }
        });

        let response = conn.send_request_raw("textDocument/hover", &params)?;

        if response.is_null() {
            return Ok(ToolOutput {
                output: "No hover information available".into(),
                is_display: true,
                images: Vec::new(),
            });
        }

        let contents = &response["contents"];
        let text = contents["value"]
            .as_str()
            .or_else(|| contents.as_str())
            .map_or_else(
                || {
                    contents.as_array().map_or_else(
                        || response.to_string(),
                        |arr| {
                            arr.iter()
                                .filter_map(|v| {
                                    v.get("value")
                                        .and_then(Value::as_str)
                                        .map(String::from)
                                        .or_else(|| v.as_str().map(String::from))
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        },
                    )
                },
                std::string::ToString::to_string,
            );

        Ok(ToolOutput {
            output: text,
            is_display: true,
            images: Vec::new(),
        })
    }

    fn definition(conn: &mut LspConnection, args: &Value) -> Result<ToolOutput, ToolError> {
        use std::fmt::Write as _;

        let file = extract_string(args, "file")?;
        let line = u32::try_from(extract_number(args, "line").unwrap_or(0)).unwrap_or(0);
        let column = u32::try_from(extract_number(args, "column").unwrap_or(0)).unwrap_or(0);

        let params = serde_json::json!({
            "textDocument": { "uri": file },
            "position": { "line": line, "character": column }
        });

        let response = conn.send_request_raw("textDocument/definition", &params)?;

        let locations: Vec<(&str, u64, u64)> = response.as_array().map_or_else(
            || {
                response["uri"].as_str().map_or_else(Vec::new, |uri| {
                    let start_line = response["range"]["start"]["line"].as_u64().unwrap_or(0);
                    let start_col = response["range"]["start"]["character"]
                        .as_u64()
                        .unwrap_or(0);
                    vec![(uri, start_line + 1, start_col + 1)]
                })
            },
            |arr| {
                arr.iter()
                    .filter_map(|loc| {
                        let uri = loc["uri"].as_str()?;
                        let start_line = loc["range"]["start"]["line"].as_u64()?;
                        let start_col = loc["range"]["start"]["character"].as_u64()?;
                        Some((uri, start_line + 1, start_col + 1))
                    })
                    .collect()
            },
        );

        let count = locations.len();
        let mut output = format!("Found {count} definition(s):\n");
        for (uri, line, col) in &locations {
            let _ = writeln!(output, "  {uri}:{line}:{col}");
        }

        Ok(ToolOutput {
            output,
            is_display: true,
            images: Vec::new(),
        })
    }

    fn references(conn: &mut LspConnection, args: &Value) -> Result<ToolOutput, ToolError> {
        use std::fmt::Write as _;

        let file = extract_string(args, "file")?;
        let line = u32::try_from(extract_number(args, "line").unwrap_or(0)).unwrap_or(0);
        let column = u32::try_from(extract_number(args, "column").unwrap_or(0)).unwrap_or(0);

        let params = serde_json::json!({
            "textDocument": { "uri": file },
            "position": { "line": line, "character": column },
            "context": { "includeDeclaration": true }
        });

        let response = conn.send_request_raw("textDocument/references", &params)?;

        let locations: Vec<(&str, u64, u64)> = response.as_array().map_or(vec![], |arr| {
            arr.iter()
                .filter_map(|loc| {
                    let uri = loc["uri"].as_str()?;
                    let start_line = loc["range"]["start"]["line"].as_u64()?;
                    let start_col = loc["range"]["start"]["character"].as_u64()?;
                    Some((uri, start_line + 1, start_col + 1))
                })
                .collect()
        });

        let count = locations.len();
        let mut output = format!("Found {count} reference(s):\n");
        for (uri, line, col) in &locations {
            let _ = writeln!(output, "  {uri}:{line}:{col}");
        }

        Ok(ToolOutput {
            output,
            is_display: true,
            images: Vec::new(),
        })
    }
}

fn extract_string(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| ToolError::InvalidInput {
            message: format!("missing required field: {key}"),
        })
}

fn extract_number(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ExecutionContext;
    use crate::tool::ToolContext;
    use std::path::Path;

    fn test_ctx(cwd: &Path) -> ToolContext<'_> {
        ToolContext::new(ExecutionContext::Normal, cwd)
    }

    #[test]
    fn descriptor_is_baseline_and_not_read_only() {
        let desc = LspTool.descriptor();
        assert_eq!(desc.name, "LSP");
        assert!(matches!(desc.tier, ToolTier::Baseline));
        // Spawning a process is not a read-only act.
        assert!(!desc.is_read_only);
        assert!(desc.requires_approval);
        assert!(!desc.is_concurrency_safe);
    }

    #[test]
    fn workspace_symbol_input_schema() {
        let schema = LspTool.descriptor().input_schema;
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("operation"));
        assert!(props.contains_key("query"));
        assert!(props.contains_key("file"));
        assert!(props.contains_key("language"));
        assert!(props.contains_key("root_uri"));
        // The model picks a language, never a command line.
        assert!(!props.contains_key("server_command"));
        assert!(!props.contains_key("server_args"));
    }

    #[test]
    fn resolve_server_maps_languages_to_whitelisted_binaries() {
        let ctx = test_ctx(Path::new("/tmp"));
        let (cmd, args) = resolve_server(&serde_json::json!({"language": "rust"}), &ctx).unwrap();
        assert_eq!(cmd, "rust-analyzer");
        assert!(args.is_empty());

        let (cmd, args) =
            resolve_server(&serde_json::json!({"language": "typescript"}), &ctx).unwrap();
        assert_eq!(cmd, "typescript-language-server");
        assert_eq!(args, vec!["--stdio".to_string()]);
    }

    #[test]
    fn resolve_server_accepts_whitelisted_binary_names() {
        let ctx = test_ctx(Path::new("/tmp"));
        // The pre-whitelist spelling keeps working, but only because it names
        // a whitelisted binary — the arguments come from the whitelist, not
        // the request.
        let (cmd, _) = resolve_server(
            &serde_json::json!({"server_command": "rust-analyzer"}),
            &ctx,
        )
        .unwrap();
        assert_eq!(cmd, "rust-analyzer");
    }

    #[test]
    fn resolve_server_rejects_arbitrary_commands() {
        let ctx = test_ctx(Path::new("/tmp"));
        // The audit's attack shape: a prompt injection telling the model to
        // run a shell through the LSP tool.
        let result = resolve_server(
            &serde_json::json!({"server_command": "sh", "server_args": ["-c", "id"]}),
            &ctx,
        );
        assert!(result.is_err());

        let result = resolve_server(&serde_json::json!({"language": "cobol"}), &ctx);
        assert!(result.is_err());
    }

    #[test]
    fn resolve_server_uses_operator_configured_default() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: SharedLspDefault =
            std::sync::Arc::new(std::sync::RwLock::new(Some(LspServerDefault {
                command: "clangd".to_string(),
                args: vec!["--stdio".to_string()],
                root_uri: None,
            })));
        let mut extra = std::collections::HashMap::new();
        extra.insert(
            LSP_DEFAULT_SERVER_KEY.to_string(),
            Arc::new(shared) as crate::tool::SharedState,
        );
        let ctx = ToolContext {
            elicit_tx: None,
            path_verifier: None,
            execution_context: ExecutionContext::Normal,
            cwd: tmp.path(),
            extra: std::sync::Arc::new(extra),
        };
        let (cmd, args) = resolve_server(&serde_json::json!({}), &ctx).unwrap();
        assert_eq!(cmd, "clangd");
        assert_eq!(args, vec!["--stdio".to_string()]);
    }

    #[test]
    fn resolve_server_defaults_to_typescript() {
        let ctx = test_ctx(Path::new("/tmp"));
        let (cmd, args) = resolve_server(&serde_json::json!({}), &ctx).unwrap();
        assert_eq!(cmd, "typescript-language-server");
        assert_eq!(args, vec!["--stdio".to_string()]);
    }

    #[test]
    fn extract_string_errors() {
        assert!(extract_string(&serde_json::json!({}), "key").is_err());
        assert!(extract_string(&serde_json::json!({ "key": 123 }), "key").is_err());
    }

    #[test]
    fn lsp_operation_parsing() {
        assert_eq!(
            "workspace_symbols".parse::<LspOperation>().unwrap(),
            LspOperation::WorkspaceSymbol
        );
        assert!("unknown".parse::<LspOperation>().is_err());
    }

    #[tokio::test]
    async fn lsp_tool_errors_without_server() {
        let ctx = test_ctx(Path::new("/tmp"));
        let result = LspTool
            .execute(
                ToolInput {
                    call_id: "1".into(),
                    name: "LSP".into(),
                    arguments: serde_json::json!({
                        "operation": "workspace_symbols",
                        "query": "foo"
                    }),
                },
                ctx,
            )
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn extract_number_parses_various_values() {
        assert_eq!(
            extract_number(&serde_json::json!({ "line": 0 }), "line"),
            Some(0)
        );
        assert_eq!(
            extract_number(&serde_json::json!({ "line": 42 }), "line"),
            Some(42)
        );
        assert_eq!(extract_number(&serde_json::json!({}), "line"), None);
        assert_eq!(
            extract_number(&serde_json::json!({ "line": "abc" }), "line"),
            None
        );
    }
}
