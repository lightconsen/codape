//! The `codape bridge` command line.
//!
//! The worker itself lives in [`codape_bridge::launcher`] — it supervises child
//! processes and owns the session lifecycle, none of which is a CLI concern.
//! What stays here is the flag surface and the one translation between them:
//! the flags are clap's, and the worker takes a plain `BridgeLaunchArgs` so it
//! does not depend on a parser.

pub use codape_bridge::launcher::BRIDGE_ACTIVE;
pub use codape_bridge::launcher::{
    BridgeLaunchArgs, BridgeLaunchConfig, DEFAULT_MAX_CONCURRENT, DEFAULT_POLL_INTERVAL_SECS,
    DEFAULT_TRANSPORT, ENV_CONTROL_PLANE_URL, session_command,
};

use crate::cli::BridgeArgs;
use anyhow::Result;
use std::path::Path;

impl From<&BridgeArgs> for BridgeLaunchArgs {
    fn from(args: &BridgeArgs) -> Self {
        Self {
            control_plane_url: args.control_plane_url.clone(),
            env_id: args.env_id.clone(),
            repo_root: args.repo_root.clone(),
            worktree_base: args.worktree_base.clone(),
            session_base: args.session_base.clone(),
            archive_base: args.archive_base.clone(),
            max_concurrent: args.max_concurrent,
            transport: args.transport.clone(),
            transport_url: args.transport_url.clone(),
            connection_id: args.connection_id.clone(),
            auth_token: args.auth_token.clone(),
            heartbeat_interval_secs: args.heartbeat_interval_secs,
            heartbeat_timeout_secs: args.heartbeat_timeout_secs,
            heartbeat_degraded_threshold: args.heartbeat_degraded_threshold,
            heartbeat_lost_threshold: args.heartbeat_lost_threshold,
            poll_interval_secs: args.poll_interval_secs,
            claim_path: args.claim_path.clone(),
        }
    }
}

/// Run the bridge worker for `codape bridge`.
pub async fn run(args: BridgeArgs, cwd: &Path) -> Result<()> {
    codape_bridge::launcher::run((&args).into(), cwd).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;
    use codape_bridge::poller::DEFAULT_CLAIM_PATH_TEMPLATE;

    #[test]
    fn parse_defaults_apply() {
        let parsed = Cli::try_parse_from([
            "codape",
            "bridge",
            "--control-plane-url",
            "http://127.0.0.1:3000/",
            "--env-id",
            "env-local",
        ])
        .unwrap();

        let crate::cli::Command::Bridge(args) = parsed.command.unwrap() else {
            panic!("expected the bridge subcommand");
        };
        assert_eq!(args.max_concurrent, DEFAULT_MAX_CONCURRENT);
        assert_eq!(args.transport, DEFAULT_TRANSPORT);
        assert_eq!(args.heartbeat_interval_secs, 30);
        assert_eq!(args.heartbeat_timeout_secs, 10);
        assert_eq!(args.heartbeat_degraded_threshold, 2);
        assert_eq!(args.heartbeat_lost_threshold, 5);
        assert_eq!(args.poll_interval_secs, DEFAULT_POLL_INTERVAL_SECS);

        let cwd = std::env::current_dir().unwrap();
        // through the same translation `run` uses, so this covers the
        // clap struct and the worker's arguments agreeing field for field
        let launch: BridgeLaunchArgs = (&args).into();
        let config = BridgeLaunchConfig::resolve(&launch, &cwd, |_| None).unwrap();
        assert_eq!(config.repo_root, cwd);
        assert_eq!(config.worktree_base, cwd.join(".codape/worktrees"));
        assert_eq!(config.session_base, cwd.join(".codape/sessions"));
        assert_eq!(config.archive_base, cwd.join(".codape/archives"));
        // The trailing slash is trimmed and the scheme is rewritten.
        assert_eq!(config.control_plane_url, "http://127.0.0.1:3000");
        assert_eq!(config.transport_url, "ws://127.0.0.1:3000");
        assert_eq!(config.connection_id, "env-local");
        assert!(config.auth_token.is_none());
        assert_eq!(config.claim_path, DEFAULT_CLAIM_PATH_TEMPLATE);
    }

    #[test]
    fn clap_rejects_a_bridge_command_without_required_values() {
        let result = Cli::try_parse_from(["codape", "bridge"]);
        let error = result.unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        let message = error.to_string();
        assert!(message.contains("--control-plane-url"), "{message}");
        assert!(message.contains("--env-id"), "{message}");
    }

    #[test]
    fn bridge_help_is_available() {
        let error = Cli::try_parse_from(["codape", "bridge", "--help"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        let help = error.to_string();
        assert!(help.contains("--control-plane-url"), "{help}");
        assert!(help.contains("--auth-token"), "{help}");
        assert!(help.contains(ENV_CONTROL_PLANE_URL), "{help}");
    }

    #[test]
    fn process_runner_passes_the_prompt_as_one_headless_argument() {
        let prompt = "hello --not-a-flag\nsecond line";
        let command = session_command(prompt, Path::new(".")).unwrap();
        let std_command = command.as_std();

        assert_eq!(
            std_command.get_program(),
            std::env::current_exe().unwrap().as_os_str()
        );
        let args: Vec<String> = std_command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec!["--print", "--output-format", "stream-json", "--", prompt]
        );
        assert_eq!(std_command.get_current_dir(), Some(Path::new(".")));

        // The child parses the prompt as one positional argument, even when it
        // looks like a flag or spans lines, and asks for the streaming protocol.
        let parsed = Cli::try_parse_from([
            "codape",
            "--print",
            "--output-format",
            "stream-json",
            "--",
            prompt,
        ])
        .unwrap();
        assert!(parsed.print);
        assert_eq!(parsed.output_format, "stream-json");
        assert_eq!(parsed.prompt, vec![prompt.to_string()]);
    }
}
