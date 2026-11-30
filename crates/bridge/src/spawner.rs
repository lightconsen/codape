//! Bridge session spawner — worktree creation, session directory preparation, and SSH remote spawning.

use crate::poller::SpawnMode;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Spawn configuration for a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnConfig {
    /// The session ID.
    pub session_id: String,
    /// The target directory or worktree path.
    pub work_dir: PathBuf,
    /// Spawn mode.
    pub mode: SpawnMode,
    /// Git branch for worktree mode.
    pub branch: Option<String>,
}

/// Result of a spawn operation.
#[derive(Debug)]
pub struct SpawnResult {
    /// The session ID.
    pub session_id: String,
    /// The actual working directory.
    pub work_dir: PathBuf,
    /// Whether a worktree was created.
    pub worktree_created: bool,
}

/// Spawns sessions according to the configured mode.
#[derive(Debug)]
pub struct BridgeSessionSpawner {
    /// Base repository root.
    pub repo_root: PathBuf,
    /// Base directory for worktrees.
    pub worktree_base: PathBuf,
    /// Base directory for session data.
    pub session_base: PathBuf,
}

impl BridgeSessionSpawner {
    /// Create a new spawner.
    #[must_use]
    pub const fn new(repo_root: PathBuf, worktree_base: PathBuf, session_base: PathBuf) -> Self {
        Self {
            repo_root,
            worktree_base,
            session_base,
        }
    }

    /// Spawn a session with the given config.
    ///
    /// The id becomes path fragments under [`Self::worktree_base`] and
    /// [`Self::session_base`]; an unsafe one must be refused before anything
    /// is created. The poller already filters, but the spawner is `pub` and
    /// reachable without the poller, so the gate lives here too.
    #[allow(clippy::unused_async)]
    pub async fn spawn(&self, config: SpawnConfig) -> Result<SpawnResult, String> {
        if !codape_core::session_id::is_safe_path_segment(&config.session_id) {
            return Err(format!(
                "refusing to spawn: session_id {:?} is not a safe path segment",
                config.session_id
            ));
        }
        match config.mode {
            SpawnMode::SingleSession => self.spawn_single(config).await,
            SpawnMode::SameDir => self.spawn_same_dir(config).await,
            SpawnMode::Worktree => self.spawn_worktree(config).await,
            SpawnMode::Ssh {
                ref host,
                ref remote_path,
                ref identity_file,
            } => {
                let host = host.clone();
                let remote_path = remote_path.clone();
                let identity_file = identity_file.clone();
                self.spawn_ssh(config, &host, &remote_path, identity_file.as_deref())
                    .await
            }
        }
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn spawn_single(&self, config: SpawnConfig) -> Result<SpawnResult, String> {
        let work_dir = config.work_dir;
        self.prepare_session_dir(&config.session_id)?;
        Ok(SpawnResult {
            session_id: config.session_id,
            work_dir,
            worktree_created: false,
        })
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn spawn_same_dir(&self, config: SpawnConfig) -> Result<SpawnResult, String> {
        let work_dir = config.work_dir;
        self.prepare_session_dir(&config.session_id)?;
        Ok(SpawnResult {
            session_id: config.session_id,
            work_dir,
            worktree_created: false,
        })
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn spawn_worktree(&self, config: SpawnConfig) -> Result<SpawnResult, String> {
        let branch = config.branch.as_deref().unwrap_or("main");
        let worktree_path = self.worktree_base.join(&config.session_id);

        if !worktree_path.exists() {
            let output = codape_core::git_hardening::git_command()
                .args(["worktree", "add", worktree_path.to_str().unwrap(), branch])
                .current_dir(&self.repo_root)
                .output()
                .map_err(|e| format!("git worktree add failed: {e}"))?;
            if !output.status.success() {
                return Err(format!(
                    "git worktree add failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }

        self.prepare_session_dir(&config.session_id)?;

        Ok(SpawnResult {
            session_id: config.session_id,
            work_dir: worktree_path,
            worktree_created: true,
        })
    }

    /// Prepare the session data directory.
    fn prepare_session_dir(&self, session_id: &str) -> Result<(), String> {
        if !codape_core::session_id::is_safe_path_segment(session_id) {
            return Err(format!(
                "refusing to create a session dir for unsafe session_id {session_id:?}"
            ));
        }
        let session_dir = self.session_base.join(session_id);
        std::fs::create_dir_all(&session_dir)
            .map_err(|e| format!("failed to create session dir: {e}"))?;
        Ok(())
    }

    /// Clean up a worktree for the given session.
    pub fn cleanup_worktree(&self, session_id: &str) -> Result<(), String> {
        if !codape_core::session_id::is_safe_path_segment(session_id) {
            return Err(format!(
                "refusing to clean up worktree for unsafe session_id {session_id:?}"
            ));
        }
        let worktree_path = self.worktree_base.join(session_id);
        if worktree_path.exists() {
            codape_core::git_hardening::git_command()
                .args(["worktree", "remove", worktree_path.to_str().unwrap()])
                .current_dir(&self.repo_root)
                .output()
                .map_err(|e| format!("git worktree remove failed: {e}"))?;
        }
        Ok(())
    }

    /// Spawn a session on a remote host via SSH.
    ///
    /// Connects to the remote host using OpenSSH, creates the session
    /// directory, and verifies that `codape` is available on the remote.
    ///
    /// The `openssh` crate is Unix-only, so the Windows build refuses SSH
    /// spawning explicitly instead of failing to compile or pretending the
    /// transport exists.
    #[cfg(unix)]
    async fn spawn_ssh(
        &self,
        config: SpawnConfig,
        host: &str,
        remote_path: &str,
        identity_file: Option<&str>,
    ) -> Result<SpawnResult, String> {
        let session_dir = remote_session_dir(remote_path, &config.session_id);

        // `host` may carry a port (`user@host:2222`, `[::1]:2222`), which ssh
        // otherwise only takes from a config file.
        let (target, port) = parse_ssh_host(host);

        // The identity file is resolved before connecting: naming a key that
        // is not there is an error rather than a silent fall back to the agent.
        let mut builder = ssh_builder(identity_file)?;
        if let Some(port) = port {
            builder.port(port);
        }
        let session = builder
            .connect(&target)
            .await
            .map_err(|e| format!("ssh connect failed: {e}"))?;

        // `ssh host mkdir -p <dir>` then `ssh host which codape`.
        for command in ssh_remote_commands(&session_dir) {
            let output = session
                .command(&command.program)
                .args(&command.args)
                .output()
                .await
                .map_err(|e| format!("ssh {} failed: {e}", command.program))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(match command.program.as_str() {
                    "which" => "codape not found on remote host".to_string(),
                    program => format!("remote {program} failed: {stderr}"),
                });
            }
        }

        Ok(SpawnResult {
            session_id: config.session_id,
            work_dir: PathBuf::from(&session_dir),
            worktree_created: false,
        })
    }

    /// SSH spawning is not available on this platform.
    ///
    /// `openssh` is a Unix-only dependency; refusing here keeps the rest of
    /// the bridge (and the whole workspace) compiling and buildable on
    /// Windows while making the unsupported transport explicit.
    #[cfg(not(unix))]
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // mirrors the Unix signature
    async fn spawn_ssh(
        &self,
        _config: SpawnConfig,
        _host: &str,
        _remote_path: &str,
        _identity_file: Option<&str>,
    ) -> Result<SpawnResult, String> {
        Err("SSH session spawning is not supported on this platform".to_string())
    }
}

/// Split an optional port off an SSH target.
///
/// `user@host:2222` and `[::1]:2222` name a port; a bare `host` and a bare
/// IPv6 address (several colons, no brackets) do not. The host part keeps the
/// user prefix, because that is what `ssh` itself expects.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_ssh_host(target: &str) -> (String, Option<u16>) {
    let (user, rest) = match target.rsplit_once('@') {
        Some((user, rest)) => (Some(user), rest),
        None => (None, target),
    };
    let with_user = |host: &str| match user {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    };

    if let Some(bracketed) = rest.strip_prefix('[')
        && let Some((host, tail)) = bracketed.split_once(']')
    {
        let port = tail
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok());
        return (with_user(&format!("[{host}]")), port);
    }

    if let Some((host, port)) = rest.rsplit_once(':')
        && !host.is_empty()
        && !host.contains(':')
        && let Ok(port) = port.parse::<u16>()
    {
        return (with_user(host), Some(port));
    }

    (target.to_string(), None)
}

/// The remote directory a session works in.
#[cfg_attr(not(unix), allow(dead_code))]
fn remote_session_dir(remote_path: &str, session_id: &str) -> String {
    format!("{remote_path}/{session_id}")
}

/// One command a remote session setup runs over SSH.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteCommand {
    program: String,
    args: Vec<String>,
}

/// The remote setup commands, in order.
///
/// Kept separate from the connection so what the spawner sends can be checked
/// without a live SSH server.
#[cfg_attr(not(unix), allow(dead_code))]
fn ssh_remote_commands(session_dir: &str) -> Vec<RemoteCommand> {
    vec![
        RemoteCommand {
            program: "mkdir".into(),
            args: vec!["-p".into(), session_dir.to_string()],
        },
        RemoteCommand {
            program: "which".into(),
            args: vec!["codape".into()],
        },
    ]
}

/// How a bridge SSH connection treats the host's key.
///
/// `Accept` is what this used to do, and it is not a check at all: whatever
/// key the far side presents is taken, including one that differs from what
/// the host used last time. Anything able to answer for that host — a
/// hijacked route, a poisoned DNS entry — then gets the session. `Add` is the
/// policy `ssh` itself applies: an unknown host is recorded on first contact,
/// and every connection after that has to match what was recorded.
#[cfg(unix)]
const fn host_key_policy() -> openssh::KnownHosts {
    openssh::KnownHosts::Add
}

/// Build the SSH session builder for a remote session.
#[cfg(unix)]
fn ssh_builder(identity_file: Option<&str>) -> Result<openssh::SessionBuilder, String> {
    let identity_file = resolve_identity_file(identity_file)?;

    let mut builder = openssh::SessionBuilder::default();
    builder.known_hosts_check(host_key_policy());
    if let Some(path) = identity_file {
        builder.keyfile(path);
    }

    Ok(builder)
}

/// Resolve the key a remote session connects with.
///
/// A configured identity file is the key that gets used; naming one that is
/// not there is an error rather than a silent fall back to the agent, which
/// would put the session on a key the caller did not choose.
#[cfg(unix)]
fn resolve_identity_file(identity_file: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(path) = identity_file else {
        return Ok(None);
    };

    let path = expand_tilde(path)?;
    if !path.is_file() {
        return Err(format!("ssh identity file not found: {}", path.display()));
    }
    Ok(Some(path))
}

/// Expand a leading `~` to the home directory.
#[cfg(unix)]
fn expand_tilde(path: &str) -> Result<PathBuf, String> {
    let Some(rest) = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix('~').filter(|r| r.is_empty()))
    else {
        return Ok(PathBuf::from(path));
    };

    let home = home::home_dir()
        .ok_or_else(|| format!("cannot expand '~' in '{path}': home directory is unknown"))?;
    Ok(if rest.is_empty() {
        home
    } else {
        home.join(rest)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    fn spawn_config(session_id: &str, mode: SpawnMode) -> SpawnConfig {
        SpawnConfig {
            session_id: session_id.to_string(),
            work_dir: PathBuf::from("/tmp/whatever"),
            mode,
            branch: None,
        }
    }

    #[tokio::test]
    async fn spawn_refuses_an_unsafe_session_id() {
        let tmp = tempfile::tempdir().unwrap();
        let spawner = BridgeSessionSpawner::new(
            tmp.path().to_path_buf(),
            tmp.path().join("worktrees"),
            tmp.path().join("sessions"),
        );
        // Absolute form replaces the join base outright; `..` walks out of
        // it. Either would let a control-plane client make the worker create
        // or delete directories anywhere on the machine.
        for session_id in ["/home/alice", "../../etc", "a/b", "", " "] {
            let result = spawner
                .spawn(spawn_config(session_id, SpawnMode::SingleSession))
                .await;
            assert!(result.is_err(), "session_id {session_id:?} must be refused");
            assert!(
                !tmp.path().join("sessions").exists(),
                "nothing may be created for session_id {session_id:?}"
            );
        }
    }

    #[tokio::test]
    async fn spawn_accepts_a_well_formed_session_id() {
        let tmp = tempfile::tempdir().unwrap();
        let session_base = tmp.path().join("sessions");
        let spawner = BridgeSessionSpawner::new(
            tmp.path().to_path_buf(),
            tmp.path().join("worktrees"),
            session_base.clone(),
        );
        let result = spawner
            .spawn(spawn_config("sess_ok-1", SpawnMode::SingleSession))
            .await
            .unwrap();
        assert_eq!(result.session_id, "sess_ok-1");
        assert!(session_base.join("sess_ok-1").exists());
    }

    #[cfg(unix)]
    #[test]
    fn ssh_verifies_the_host_key() {
        let policy = host_key_policy();

        assert!(
            matches!(policy, openssh::KnownHosts::Add),
            "host key policy is {policy:?}"
        );
        // `Accept` takes whatever key the far side presents, including one
        // that changed since the last connection.
        assert!(!matches!(policy, openssh::KnownHosts::Accept));
    }

    #[cfg(unix)]
    #[test]
    fn ssh_builder_uses_a_named_identity_file() {
        let key = tempfile::NamedTempFile::new().unwrap();
        let resolved = resolve_identity_file(Some(key.path().to_str().unwrap())).unwrap();
        assert_eq!(resolved.as_deref(), Some(key.path()));

        let builder = ssh_builder(Some(key.path().to_str().unwrap()));
        assert!(builder.is_ok(), "{builder:?}");
    }

    /// A port in the target is split off; everything else is passed to `ssh`
    /// unchanged.
    #[test]
    fn an_ssh_target_may_carry_a_port() {
        assert_eq!(
            parse_ssh_host("deploy@example.test:2222"),
            ("deploy@example.test".to_string(), Some(2222))
        );
        assert_eq!(
            parse_ssh_host("example.test:22"),
            ("example.test".to_string(), Some(22))
        );
        assert_eq!(
            parse_ssh_host("example.test"),
            ("example.test".to_string(), None)
        );
        assert_eq!(
            parse_ssh_host("deploy@example.test"),
            ("deploy@example.test".to_string(), None)
        );
    }

    /// Bracketed IPv6 keeps its brackets and may carry a port; a bare IPv6
    /// address has several colons and is not split.
    #[test]
    fn an_ipv6_ssh_target_is_not_mistaken_for_host_and_port() {
        assert_eq!(
            parse_ssh_host("[::1]:2222"),
            ("[::1]".to_string(), Some(2222))
        );
        assert_eq!(parse_ssh_host("[::1]"), ("[::1]".to_string(), None));
        assert_eq!(parse_ssh_host("::1"), ("::1".to_string(), None));
        assert_eq!(
            parse_ssh_host("root@[fe80::1]:2200"),
            ("root@[fe80::1]".to_string(), Some(2200))
        );
    }

    #[cfg(unix)]
    #[test]
    fn ssh_builder_refuses_an_identity_file_that_is_not_there() {
        let err = resolve_identity_file(Some("/nonexistent/id_ed25519")).unwrap_err();
        assert!(err.contains("/nonexistent/id_ed25519"), "{err}");
        assert!(err.contains("not found"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn ssh_builder_expands_a_leading_tilde() {
        let home = home::home_dir().unwrap();
        let missing = "~/codape-no-such-key";
        let err = resolve_identity_file(Some(missing)).unwrap_err();

        let expected = home.join("codape-no-such-key");
        assert!(err.contains(&expected.display().to_string()), "{err}");
        assert!(!err.contains(missing), "tilde was not expanded: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn ssh_builder_without_an_identity_file_falls_back_to_the_agent() {
        assert_eq!(resolve_identity_file(None).unwrap(), None);
        assert!(ssh_builder(None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn expand_tilde_leaves_other_paths_alone() {
        assert_eq!(expand_tilde("/tmp/key").unwrap(), PathBuf::from("/tmp/key"));
        assert_eq!(expand_tilde("key").unwrap(), PathBuf::from("key"));
        // Only a bare `~` or `~/…` is expanded; `~user` is a path of its own.
        assert_eq!(
            expand_tilde("~user/key").unwrap(),
            PathBuf::from("~user/key")
        );
        assert_eq!(expand_tilde("~").unwrap(), home::home_dir().unwrap());
    }

    fn temp_dirs() -> (PathBuf, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap().keep();
        (
            base.join("repo"),
            base.join("worktrees"),
            base.join("sessions"),
        )
    }

    fn init_git_repo(path: &Path) {
        codape_core::git_hardening::git_command()
            .args(["init", "--quiet"])
            .current_dir(path)
            .output()
            .expect("git init failed");
        std::fs::write(path.join("README"), "root").unwrap();
        codape_core::git_hardening::git_command()
            .args(["add", "README"])
            .current_dir(path)
            .output()
            .expect("git add failed");
        codape_core::git_hardening::git_command()
            .args(["commit", "--quiet", "-m", "init"])
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .current_dir(path)
            .output()
            .expect("git commit failed");
    }

    #[test]
    fn spawn_single_session() {
        let (repo, wt, sess) = temp_dirs();
        std::fs::create_dir_all(&repo).unwrap();
        let spawner = BridgeSessionSpawner::new(repo, wt, sess);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let config = SpawnConfig {
            session_id: "s1".into(),
            work_dir: PathBuf::from("/tmp/work"),
            mode: SpawnMode::SingleSession,
            branch: None,
        };
        let result = rt.block_on(spawner.spawn(config)).unwrap();
        assert!(!result.worktree_created);
        assert_eq!(result.work_dir, PathBuf::from("/tmp/work"));
    }

    #[test]
    fn spawn_worktree_creates_dir() {
        let (repo, wt, sess) = temp_dirs();
        std::fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        let spawner = BridgeSessionSpawner::new(repo, wt, sess);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let config = SpawnConfig {
            session_id: "s1".into(),
            work_dir: PathBuf::from("/tmp"),
            mode: SpawnMode::Worktree,
            branch: Some("HEAD".to_string()),
        };
        let result = rt.block_on(spawner.spawn(config)).unwrap();
        assert!(result.worktree_created);
        assert!(result.work_dir.ends_with("worktrees/s1"));
    }

    #[test]
    fn cleanup_worktree_removes_dir() {
        let (repo, wt, sess) = temp_dirs();
        std::fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        let spawner = BridgeSessionSpawner::new(repo, wt.clone(), sess);
        // Create a worktree first so cleanup has something to remove
        let rt = tokio::runtime::Runtime::new().unwrap();
        let config = SpawnConfig {
            session_id: "s1".into(),
            work_dir: PathBuf::from("/tmp"),
            mode: SpawnMode::Worktree,
            branch: Some("HEAD".to_string()),
        };
        rt.block_on(spawner.spawn(config)).unwrap();
        assert!(wt.join("s1").exists());
        spawner.cleanup_worktree("s1").unwrap();
        assert!(!wt.join("s1").exists());
    }

    #[test]
    fn cleanup_nonexistent_worktree_is_ok() {
        let (repo, wt, sess) = temp_dirs();
        let spawner = BridgeSessionSpawner::new(repo, wt, sess);
        spawner.cleanup_worktree("nonexistent").unwrap();
    }

    #[test]
    fn spawn_mode_ssh_variant() {
        let ssh_mode = SpawnMode::Ssh {
            host: "user@remote".into(),
            remote_path: "/tmp/work".into(),
            identity_file: Some("~/.ssh/id_ed25519".into()),
        };
        match &ssh_mode {
            SpawnMode::Ssh {
                host,
                remote_path,
                identity_file,
            } => {
                assert_eq!(host, "user@remote");
                assert_eq!(remote_path, "/tmp/work");
                assert_eq!(identity_file, &Some("~/.ssh/id_ed25519".into()));
            }
            _ => panic!("expected Ssh variant"),
        }
    }

    #[test]
    fn spawn_mode_ssh_no_identity() {
        let ssh_mode = SpawnMode::Ssh {
            host: "user@remote".into(),
            remote_path: "/tmp/work".into(),
            identity_file: None,
        };
        assert_eq!(ssh_mode.as_str(), "ssh");
    }

    #[test]
    fn ssh_spawn_builds_the_remote_setup_commands() {
        let session_dir = remote_session_dir("/srv/codape", "sess_7");
        assert_eq!(session_dir, "/srv/codape/sess_7");

        assert_eq!(
            ssh_remote_commands(&session_dir),
            vec![
                RemoteCommand {
                    program: "mkdir".into(),
                    args: vec!["-p".into(), "/srv/codape/sess_7".into()],
                },
                RemoteCommand {
                    program: "which".into(),
                    args: vec!["codape".into()],
                },
            ]
        );
    }

    // `resolve_identity_file` is Unix-only: `SpawnMode::Ssh` reports an error
    // on Windows instead of spawning.
    #[cfg(unix)]
    #[test]
    fn a_named_identity_file_is_part_of_the_ssh_configuration() {
        let key = tempfile::NamedTempFile::new().unwrap();
        let resolved = resolve_identity_file(Some(key.path().to_str().unwrap()))
            .unwrap()
            .expect("a named key resolves");
        assert_eq!(resolved, key.path());
    }
}
