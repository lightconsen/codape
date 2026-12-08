//! Codape CLI — startup orchestrator and entry point.

#![warn(missing_docs)]

use anyhow::Result;
use codape_cli::{orchestrator, parse_args};

#[tokio::main]
async fn main() -> Result<()> {
    // The host injects itself as the WASM compiler. Handle the hidden
    // subcommand before tracing setup and clap parsing so it can never be
    // mistaken for a user-facing flag.
    if let Some(code) = codape_cli::cli::maybe_run_internal_wasm_compile() {
        std::process::exit(code);
    }

    // The host starts itself as the monitor guardian and holds the other end
    // of its stdin. EOF means the host is gone (including SIGKILL), and the
    // guardian kills what the host recorded. Hidden like the compiler above.
    if let Some(code) = codape_session::plugin_monitors::maybe_run_guardian() {
        std::process::exit(code);
    }

    // An editor launches `codape ide bridge` as a stdio MCP server. Like the
    // two above it runs before startup: everything the orchestrator prints
    // would otherwise land in the middle of a JSON-RPC stream.
    if codape_cli::ide_bridge::is_ide_bridge() {
        std::process::exit(codape_cli::ide_bridge::run_ide_bridge().await);
    }

    // Another agent launches `codape mcp serve` for the same reason: stdout is
    // the protocol, and a startup phase that printed a sentence would break
    // the client's parser.
    if codape_cli::mcp_serve::is_mcp_serve() {
        std::process::exit(codape_cli::mcp_serve::run_mcp_serve().await);
    }

    codape_cli::tracing_setup::init_tracing();
    codape_cli::tracing_setup::install_panic_hook();

    // From here on, WASM plugins compile out-of-process by re-executing this
    // binary with `--internal-wasm-compile`. No sibling helper is required.
    codape_cli::cli::install_wasm_compiler()?;

    // A Windows update leaves the previous binary behind as `codape.exe.old`;
    // it is removed on the next launch, when nothing has it mapped any more.
    if let Ok(exe) = std::env::current_exe() {
        codape_cli::self_update::cleanup_after_update(&exe);
    }

    let args = parse_args();
    let mut orchestrator = orchestrator::StartupOrchestrator::new();

    orchestrator.run(args).await
}
