//! Trust-on-first-use pins for installed plugins, the SHA-256 that
//!
//! Split out of the plugins monolith.

use super::{Deserialize, HashMap, Serialize};

/// A recorded pin for an installed plugin.
///
/// Trust-on-first-use: the first install records what it got, and later
/// installs of the same plugin have to match it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPin {
    /// SHA-256 of the installed archive, when the plugin came from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Commit the plugin was cloned at, when it came from git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
}

impl PluginPin {
    /// Whether this pin records anything.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.sha256.is_none() && self.git_commit.is_none()
    }

    /// Compare a candidate pin against this one.
    ///
    /// Only the fields recorded here are checked, so a plugin pinned by commit
    /// is not silently re-checked against a hash it never had.
    pub fn check(&self, candidate: &Self) -> Result<(), String> {
        if let Some(expected) = &self.sha256 {
            match &candidate.sha256 {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    return Err(format!(
                        "plugin archive does not match its pinned SHA-256 (pinned {expected}, \
                         got {actual})"
                    ));
                }
                None => return Err("plugin no longer comes from an archive to hash".into()),
            }
        }
        if let Some(expected) = &self.git_commit {
            match &candidate.git_commit {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    return Err(format!(
                        "plugin does not match its pinned commit (pinned {expected}, got {actual})"
                    ));
                }
                None => return Err("plugin no longer comes from a git checkout".into()),
            }
        }
        Ok(())
    }
}

/// The on-disk record of pinned plugin contents.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginPinStore {
    /// Plugin name to pin.
    #[serde(default)]
    pub plugins: HashMap<String, PluginPin>,
}

impl PluginPinStore {
    /// Read the pin file, if it exists.
    ///
    /// A pin file that cannot be parsed is an error rather than an empty store:
    /// silently forgetting the pins would turn the next install into a fresh
    /// first use.
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read pin file {}: {e}", path.display()))?;
        serde_json::from_str(&content)
            .map_err(|e| format!("failed to parse pin file {}: {e}", path.display()))
    }

    /// Write the pin file.
    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize pin file: {e}"))?;
        std::fs::write(path, json)
            .map_err(|e| format!("failed to write pin file {}: {e}", path.display()))
    }

    /// The pin recorded for a plugin, if any.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&PluginPin> {
        self.plugins.get(name)
    }
}

/// The pin file name inside an install directory.
pub const PIN_FILE_NAME: &str = ".codape-pins.json";

/// SHA-256, hex-encoded.
///
/// The workspace has `sha2`, but this crate cannot take a dependency on it
/// without touching `Cargo.toml` and `Cargo.lock`, which are shared. The
/// function is the published algorithm verbatim and is checked against the
/// NIST vectors in the tests; it is used for integrity pinning only, never as a
/// signature. Swap it for `sha2` the moment this crate may add dependencies.
#[must_use]
// The working variables carry the names the specification gives them.
#[allow(clippy::many_single_char_names)]
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut bytes = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    hex::encode(bytes)
}

/// Whether a revision is a full commit SHA rather than a branch or tag name.
pub(super) fn is_full_commit_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.chars().all(|c| c.is_ascii_hexdigit())
}

/// Run a git command and return its standard output.
///
/// Credential prompts are turned off: a plugin install that cannot authenticate
/// fails with a message instead of hanging on a prompt nobody sees.
pub(super) async fn run_git(args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::from(codape_core::git_hardening::git_command())
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Never inherit a repository selection from the caller: an install must
        // operate on the URL it was given, not on whatever repo the process
        // happens to be pointed at.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .await
        .map_err(|e| format!("failed to run git: {e} (is git installed?)"))?;

    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Copy a directory tree, skipping anything that is not a regular file or
/// directory.
pub(super) fn copy_dir_recursive(
    from: &std::path::Path,
    to: &std::path::Path,
) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("failed to create {}: {e}", to.display()))?;
    let entries =
        std::fs::read_dir(from).map_err(|e| format!("failed to read {}: {e}", from.display()))?;
    for entry in entries.flatten() {
        let source = entry.path();
        let target = to.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|e| format!("failed to stat {}: {e}", source.display()))?;
        if file_type.is_dir() {
            copy_dir_recursive(&source, &target)?;
        } else if file_type.is_file() {
            std::fs::copy(&source, &target)
                .map_err(|e| format!("failed to copy {}: {e}", source.display()))?;
        }
    }
    Ok(())
}

/// Largest plugin component file the manager will read from disk (1 MiB).
///
/// Component paths in `plugin.json` are relative to the plugin directory. A
/// declaration is data from the plugin, so reading it is bounded: an enormous
/// (or endless) file must not be pulled into memory just because a manifest
/// named it.
pub const MAX_PLUGIN_COMPONENT_BYTES: u64 = 1024 * 1024;
