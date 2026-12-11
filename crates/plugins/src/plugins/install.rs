//! Getting a plugin onto disk: registering and fetching marketplaces, the
//! install pipeline for archives, local directories and git, and the pin
//! check and signature verification that gate it.
//!
//! Split out of the plugins monolith.

use super::*;

impl PluginManager {
    /// Register a marketplace connection.
    ///
    /// Validates that the URL is HTTPS and, if an allowlist is configured,
    /// that the domain is trusted.
    pub fn register_marketplace(
        &self,
        name: String,
        base_url: String,
    ) -> Result<(), MarketplaceError> {
        // Parse and validate URL structure
        let parsed =
            url::Url::parse(&base_url).map_err(|e| MarketplaceError::InvalidUrl(format!("{e}")))?;

        // Enforce HTTPS
        if parsed.scheme() != "https" {
            return Err(MarketplaceError::InsecureUrl(base_url));
        }

        // Check allowlist if configured
        if !self.marketplace_allowlist.is_empty() {
            let host = parsed.host_str().unwrap_or("");
            let allowed = self
                .marketplace_allowlist
                .iter()
                .any(|d| host == d.as_str() || host.ends_with(&format!(".{d}")));
            if !allowed {
                return Err(MarketplaceError::NotAllowed(base_url));
            }
        }

        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        // The `{name}` placeholder is substituted when the endpoint is used,
        // not formatted here.
        #[allow(clippy::literal_string_with_formatting_args)]
        self.marketplaces.insert(
            name.clone(),
            MarketplaceConnection {
                name,
                base_url,
                client,
                list_endpoint: "/api/plugins".into(),
                download_endpoint: "/api/plugins/{name}/download".into(),
            },
        );
        Ok(())
    }

    /// Register a marketplace with custom endpoint paths.
    pub fn register_marketplace_with_endpoints(
        &self,
        name: &str,
        base_url: String,
        list_endpoint: String,
        download_endpoint: String,
    ) -> Result<(), MarketplaceError> {
        self.register_marketplace(name.to_string(), base_url)?;
        if let Some(mut entry) = self.marketplaces.get_mut(name) {
            entry.list_endpoint = list_endpoint;
            entry.download_endpoint = download_endpoint;
        }
        Ok(())
    }

    /// Fetch available plugins from the marketplace.
    pub async fn fetch_marketplace_plugins(&self) -> Result<Vec<MarketplacePlugin>, String> {
        // Try each registered marketplace
        for entry in &self.marketplaces {
            let conn = entry.value();
            let url = format!("{}{}", conn.base_url, conn.list_endpoint);

            match conn.client.get(&url).send().await {
                Ok(response) => {
                    if response.status().is_success() {
                        match response.json::<Vec<MarketplacePlugin>>().await {
                            Ok(plugins) => {
                                tracing::info!(
                                    "fetched {} plugins from marketplace '{}'",
                                    plugins.len(),
                                    conn.name
                                );
                                return Ok(plugins);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "failed to parse marketplace response from '{}': {e}",
                                    conn.name
                                );
                            }
                        }
                    } else {
                        tracing::warn!(
                            "marketplace '{}' returned status {}",
                            conn.name,
                            response.status()
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!("failed to connect to marketplace '{}': {e}", conn.name);
                }
            }
        }

        // Fall back to local reconciliation if no marketplace is available
        Ok(Vec::new())
    }

    /// Check if a plugin's minimum version is compatible with the current app version.
    pub(super) fn is_version_compatible(&self, min_version: Option<&str>) -> bool {
        let Some(min) = min_version else {
            return true;
        };
        if let (Ok(min_v), Ok(app_v)) = (
            semver::Version::parse(min),
            semver::Version::parse(&self.app_version),
        ) {
            app_v >= min_v
        } else {
            tracing::warn!("failed to parse version strings for compatibility check");
            true // fail-open on parse error
        }
    }

    /// Extract a `.tar.gz` archive into the given directory.
    fn extract_archive(archive_bytes: &[u8], dest: &std::path::Path) -> Result<(), String> {
        let gz = flate2::read::GzDecoder::new(archive_bytes);
        let mut archive = tar::Archive::new(gz);
        archive
            .unpack(dest)
            .map_err(|e| format!("failed to extract archive: {e}"))?;
        Ok(())
    }

    /// Validate that an extracted plugin directory contains a valid `plugin.json`.
    fn validate_extracted_plugin(dir: &std::path::Path) -> Result<PluginManifest, String> {
        Self::read_manifest_dir(dir)
    }

    /// A staging directory for a source, next to the final location so the
    /// final move is a rename on the same filesystem.
    fn staging_dir(install_dir: &Path, tag: &str) -> PathBuf {
        let safe: String = tag
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        install_dir.join(format!(".install-{safe}"))
    }

    /// Read and parse the `plugin.json` of a plugin directory.
    fn read_manifest_dir(dir: &Path) -> Result<PluginManifest, String> {
        let manifest_path = dir.join("plugin.json");
        if !manifest_path.exists() {
            return Err(format!(
                "plugin directory {} has no plugin.json",
                dir.display()
            ));
        }
        let content = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("failed to read plugin.json: {e}"))?;
        serde_json::from_str(&content).map_err(|e| format!("failed to parse plugin.json: {e}"))
    }

    /// Refuse a plugin name that would escape the install directory.
    ///
    /// The name comes from the plugin's own manifest, so an archive must not be
    /// able to name itself `../../etc` and have the install write there.
    fn validate_plugin_name(name: &str) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err("plugin.json has an empty name".into());
        }
        if name.contains('/') || name.contains('\\') || name.contains('\0') || name == "." {
            return Err(format!(
                "plugin name '{name}' is not usable as a directory name"
            ));
        }
        Ok(())
    }

    /// Refuse an install whose `min_version` the running Codape does not meet.
    fn check_install_compatible(&self, manifest: &PluginManifest) -> Result<(), String> {
        if self.is_version_compatible(manifest.min_version.as_deref()) {
            return Ok(());
        }
        Err(format!(
            "plugin '{}' requires Codape >= {} (current: {})",
            manifest.name,
            manifest.min_version.as_deref().unwrap_or("unknown"),
            self.app_version
        ))
    }

    /// Check a source that has no archive signature to verify.
    ///
    /// Without a configured key the old behaviour stands: say that nothing was
    /// checked and install. With a key configured, an unverifiable source is
    /// accepted only when a previous trust-on-first-use install pinned exactly
    /// these contents. Otherwise the install fails closed.
    fn check_unverifiable_source(
        &self,
        name: &str,
        kind: &str,
        install_dir: &Path,
        pin: &PluginPin,
    ) -> Result<(), String> {
        if self.public_key.is_none() {
            tracing::warn!(
                plugin = %name,
                source = kind,
                "no signing key is configured, so this {kind} source cannot be verified; \
                 this plugin is installed unverified"
            );
            return Ok(());
        }

        let store = PluginPinStore::load(&install_dir.join(PIN_FILE_NAME))?;
        let Some(existing) = store.get(name) else {
            return Err(format!(
                "a signing key is configured, but a {kind} source has no archive signature \
                 to check against it; refusing to install '{name}' unless it is already pinned \
                 by trust-on-first-use (see {PIN_FILE_NAME} in {})",
                install_dir.display()
            ));
        };
        existing
            .check(pin)
            .map_err(|e| format!("a signing key is configured; {e}"))
    }

    /// A content digest of a directory, used as its trust-on-first-use pin.
    ///
    /// Relative file names and contents are hashed in sorted order, so the pin
    /// changes if a file is added, removed or edited, and does not depend on
    /// the order the filesystem lists entries in.
    pub(super) fn directory_digest(dir: &Path) -> Result<String, String> {
        use sha2::Digest as _;

        fn collect(
            root: &Path,
            dir: &Path,
            out: &mut Vec<(String, PathBuf)>,
        ) -> Result<(), String> {
            let entries = std::fs::read_dir(dir)
                .map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
            for entry in entries.flatten() {
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
                if file_type.is_dir() {
                    collect(root, &path, out)?;
                } else if file_type.is_file() {
                    let relative = path
                        .strip_prefix(root)
                        .map_err(|_| format!("{} is outside {}", path.display(), root.display()))?
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((relative, path));
                }
            }
            Ok(())
        }

        let mut files = Vec::new();
        collect(dir, dir, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut hasher = sha2::Sha256::new();
        for (relative, path) in files {
            let contents = std::fs::read(&path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            hasher.update(relative.as_bytes());
            hasher.update([0u8]);
            hasher.update((contents.len() as u64).to_le_bytes());
            hasher.update(&contents);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Install a plugin from any supported source.
    ///
    /// A marketplace listing is not handled here: it carries a version and a
    /// download URL, so it goes through [`Self::install_plugin`]. Every other
    /// source stages into a temporary directory under `install_dir` and is
    /// moved into place with a single rename, so a failed install never leaves
    /// a half-written plugin behind.
    pub async fn install_from_source(
        &self,
        source: &PluginSource,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        match source {
            PluginSource::Marketplace { name } => Err(format!(
                "'{name}' is a marketplace listing; install it with install_plugin, which \
                 carries the listing's version and download URL"
            )),
            PluginSource::LocalDir(dir) => self.install_local_dir(dir, install_dir).await,
            PluginSource::Git { url, rev } => {
                self.install_git(url, rev.as_deref(), install_dir).await
            }
            PluginSource::Github { repo, rev, sha } => {
                let url = github_clone_url(repo)?;
                let rev = checkout_rev(rev.as_deref(), sha.as_deref())?;
                self.install_git(&url, rev, install_dir).await
            }
            PluginSource::GitSubdir {
                url,
                path,
                rev,
                sha,
            } => {
                self.install_git_subdir(url, path, rev.as_deref(), sha.as_deref(), install_dir)
                    .await
            }
            PluginSource::Archive { url, sha256 } => {
                self.install_archive(url, sha256.as_deref(), install_dir)
                    .await
            }
            PluginSource::Unsupported { kind } => Err(unsupported_source_reason(kind)),
        }
    }

    /// Install a plugin from a directory on this machine.
    ///
    /// The directory is copied, not moved or linked, so the source keeps
    /// working as a working copy. A directory has no archive and no commit, so
    /// there is nothing to pin: what protects it is that it is a path the user
    /// chose.
    pub async fn install_local_dir(
        &self,
        src: &Path,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        let manifest = Self::read_manifest_dir(src)?;
        self.check_install_compatible(&manifest)?;

        // A directory has no signature, so its pin is a digest of its contents:
        // that is what lets a configured key accept a directory only after a
        // trust-on-first-use install has recorded exactly this directory.
        // Decide before copying anything, so a refused install does no work.
        let pin = PluginPin {
            sha256: Some(Self::directory_digest(src)?),
            git_commit: None,
        };
        self.check_unverifiable_source(&manifest.name, "directory", install_dir, &pin)?;

        let staged = Self::staging_dir(install_dir, &manifest.name);
        let _ = std::fs::remove_dir_all(&staged);
        std::fs::create_dir_all(install_dir)
            .map_err(|e| format!("failed to create {}: {e}", install_dir.display()))?;
        if let Err(e) = copy_dir_recursive(src, &staged) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        self.finalize_install(&manifest.name, &staged, install_dir, &manifest, false, pin)
            .await
    }

    /// Install a plugin from a git repository.
    ///
    /// The clone is shallow unless `rev` is a full commit SHA, and the resolved
    /// commit becomes the plugin's pin: the next install of the same plugin has
    /// to come from that commit.
    pub async fn install_git(
        &self,
        url: &str,
        rev: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        validate_git_url(url)?;

        let staged = Self::staging_dir(install_dir, url);
        let _ = std::fs::remove_dir_all(&staged);
        std::fs::create_dir_all(install_dir)
            .map_err(|e| format!("failed to create {}: {e}", install_dir.display()))?;

        let commit = match Self::clone_git(url, rev, &staged).await {
            Ok(commit) => commit,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };

        let manifest = match Self::read_manifest_dir(&staged) {
            Ok(manifest) => manifest,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };
        if let Err(e) = self.check_install_compatible(&manifest) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        let pin = PluginPin {
            sha256: None,
            git_commit: Some(commit),
        };
        if let Err(e) = self.check_unverifiable_source(&manifest.name, "git", install_dir, &pin) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }
        self.finalize_install(&manifest.name, &staged, install_dir, &manifest, false, pin)
            .await
    }

    /// Install a plugin from a subdirectory of a git repository.
    ///
    /// The repository is cloned with the git path's rules (transport validation,
    /// no credential prompt, no inherited `GIT_DIR`), the resolved commit is what
    /// the install is pinned to, and `path` is then resolved *inside* the clone:
    /// an absolute path, a `..` that climbs out, or a symlink that leaves the
    /// checkout is refused before anything is read or copied.
    pub async fn install_git_subdir(
        &self,
        url: &str,
        path: &str,
        rev: Option<&str>,
        sha: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        validate_git_url(url)?;
        // Refuse a path that cannot be inside the clone before cloning it:
        // the check needs no repository, and an invalid path should not cost
        // a clone (or hand the caller a git error instead of the reason).
        Self::validate_subdir_path(path)?;
        let rev = checkout_rev(rev, sha)?;

        let clone_dir = Self::staging_dir(install_dir, &format!("{url}#{path}"));
        let _ = std::fs::remove_dir_all(&clone_dir);
        std::fs::create_dir_all(install_dir)
            .map_err(|e| format!("failed to create {}: {e}", install_dir.display()))?;

        let commit = match Self::clone_git(url, rev, &clone_dir).await {
            Ok(commit) => commit,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&clone_dir);
                return Err(e);
            }
        };

        let subdir = match Self::resolve_subdir(&clone_dir, path) {
            Ok(subdir) => subdir,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&clone_dir);
                return Err(e);
            }
        };

        let manifest = match Self::read_manifest_dir(&subdir) {
            Ok(manifest) => manifest,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&clone_dir);
                return Err(e);
            }
        };
        if let Err(e) = self.check_install_compatible(&manifest) {
            let _ = std::fs::remove_dir_all(&clone_dir);
            return Err(e);
        }

        // The subdirectory is copied into its own staging directory, so
        // `finalize_install` sees exactly the same shape a git install produces
        // and the clone can be thrown away even if the move fails.
        let staged = Self::staging_dir(install_dir, &manifest.name);
        let _ = std::fs::remove_dir_all(&staged);
        if let Err(e) = copy_dir_recursive(&subdir, &staged) {
            let _ = std::fs::remove_dir_all(&staged);
            let _ = std::fs::remove_dir_all(&clone_dir);
            return Err(e);
        }
        let _ = std::fs::remove_dir_all(&clone_dir);

        let pin = PluginPin {
            sha256: None,
            git_commit: Some(commit),
        };
        if let Err(e) =
            self.check_unverifiable_source(&manifest.name, "git subdirectory", install_dir, &pin)
        {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }
        self.finalize_install(&manifest.name, &staged, install_dir, &manifest, false, pin)
            .await
    }

    /// Resolve a `git-subdir` path against a clone, refusing anything that
    /// leaves it.
    ///
    /// The name is checked twice: syntactically, so `..` and absolute paths are
    /// rejected for the reason they are dangerous, and afterwards by
    /// canonicalising, so a symlink pointing out of the checkout is caught too.
    fn resolve_subdir(clone_root: &Path, path: &str) -> Result<PathBuf, String> {
        Self::validate_subdir_path(path)?;

        let root = clone_root
            .canonicalize()
            .map_err(|e| format!("failed to resolve {}: {e}", clone_root.display()))?;
        let resolved = clone_root.join(path).canonicalize().map_err(|_| {
            format!("git-subdir path '{path}' is not a directory in the repository")
        })?;
        if !resolved.starts_with(&root) || !resolved.is_dir() {
            return Err(format!(
                "refusing git-subdir path '{path}': it does not resolve inside the repository"
            ));
        }
        Ok(resolved)
    }

    /// The syntactic half of [`Self::resolve_subdir`]: empty, absolute and
    /// `..`-traversing paths are refused without touching a clone.
    fn validate_subdir_path(path: &str) -> Result<(), String> {
        if path.trim().is_empty() {
            return Err("git-subdir source has an empty path".to_string());
        }
        for component in Path::new(path).components() {
            match component {
                std::path::Component::ParentDir => {
                    return Err(format!(
                        "refusing git-subdir path '{path}': it climbs out of the repository"
                    ));
                }
                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                    return Err(format!("refusing git-subdir path '{path}': it is absolute"));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Clone a repository into `dest` and report the commit that landed there.
    async fn clone_git(url: &str, rev: Option<&str>, dest: &Path) -> Result<String, String> {
        let dest_arg = dest.to_string_lossy().to_string();
        let commit_rev = rev.filter(|r| is_full_commit_sha(r));

        let mut args: Vec<String> = vec!["clone".into()];
        if commit_rev.is_some() {
            // `--branch` takes a ref, not a SHA, so pinning to a commit means
            // taking the history and checking it out.
            args.push("--no-checkout".into());
        } else {
            args.push("--depth".into());
            args.push("1".into());
            if let Some(rev) = rev {
                args.push("--branch".into());
                args.push(rev.to_string());
            }
        }
        args.push("--".into());
        args.push(url.to_string());
        args.push(dest_arg.clone());

        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_git(&refs).await?;

        if let Some(sha) = commit_rev {
            run_git(&["-C", dest_arg.as_str(), "checkout", "--detach", sha]).await?;
        }

        let commit = run_git(&["-C", dest_arg.as_str(), "rev-parse", "HEAD"])
            .await?
            .trim()
            .to_string();

        if let Some(sha) = commit_rev
            && !commit.eq_ignore_ascii_case(sha)
        {
            return Err(format!(
                "git checkout is at {commit}, not the requested commit {sha}"
            ));
        }

        // The checkout is a snapshot now. Dropping `.git` keeps the installed
        // plugin from looking like a repository to the project around it.
        let _ = std::fs::remove_dir_all(dest.join(".git"));

        Ok(commit)
    }

    /// Install a plugin from an HTTPS archive.
    ///
    /// With a signing key configured, the detached signature is fetched from
    /// `<url>.sig` (hex-encoded) and checked against exactly the downloaded
    /// bytes. The manifest's own `signature` field is not used: the manifest is
    /// inside the archive, so it cannot sign that archive. The archive's
    /// SHA-256 is recorded as a pin.
    pub async fn install_archive(
        &self,
        url: &str,
        sha256: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        if !url.starts_with("https://") {
            return Err(format!(
                "refusing to install plugin from non-HTTPS URL '{url}'"
            ));
        }

        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        let bytes = match client.get(url).send().await {
            Ok(response) if response.status().is_success() => match response.bytes().await {
                Ok(bytes) => bytes.to_vec(),
                Err(e) => return Err(format!("failed to read plugin archive: {e}")),
            },
            Ok(response) => return Err(format!("download failed: HTTP {}", response.status())),
            Err(e) => return Err(format!("failed to download plugin archive: {e}")),
        };

        if let Some(expected) = sha256 {
            let digest = sha256_hex(&bytes);
            if !expected.eq_ignore_ascii_case(&digest) {
                return Err(format!(
                    "plugin archive does not match the requested SHA-256 (expected {expected}, \
                     got {digest})"
                ));
            }
        }

        // Only fetch the sidecar when there is a key to check it with: with no
        // key the archive is installed unverified, exactly as before.
        let signature = if self.public_key.is_some() {
            Some(Self::fetch_detached_signature(&client, url).await?)
        } else {
            None
        };

        self.install_archive_contents(&bytes, signature.as_deref(), install_dir)
            .await
    }

    /// Install an archive the caller has already fetched.
    ///
    /// `detached_signature_hex` is a signature over exactly `bytes`, supplied
    /// by the caller instead of read from a sidecar. With a public key
    /// configured it is mandatory; without one it is ignored and the install is
    /// reported as unverified.
    pub async fn install_archive_bytes(
        &self,
        bytes: &[u8],
        detached_signature_hex: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        self.install_archive_contents(bytes, detached_signature_hex, install_dir)
            .await
    }

    /// Fetch the detached signature that sits beside an archive.
    async fn fetch_detached_signature(
        client: &Client,
        archive_url: &str,
    ) -> Result<String, String> {
        let signature_url = format!("{archive_url}.sig");
        let response = client
            .get(&signature_url)
            .send()
            .await
            .map_err(|e| format!("failed to download signature '{signature_url}': {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "plugin signature missing: '{signature_url}' returned HTTP {} but a signing key \
                 is configured",
                response.status()
            ));
        }
        let text = response
            .text()
            .await
            .map_err(|e| format!("failed to read signature '{signature_url}': {e}"))?;
        let text = text.trim();
        if text.is_empty() {
            return Err(format!(
                "plugin signature missing: '{signature_url}' is empty but a signing key is \
                 configured"
            ));
        }
        Ok(text.to_string())
    }

    /// Extract, verify and install archive bytes.
    async fn install_archive_contents(
        &self,
        bytes: &[u8],
        detached_signature_hex: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        let digest = sha256_hex(bytes);
        let staged = Self::staging_dir(
            install_dir,
            &format!("archive-{}", &digest[..16.min(digest.len())]),
        );
        let _ = std::fs::remove_dir_all(&staged);
        std::fs::create_dir_all(&staged).map_err(|e| format!("failed to create temp dir: {e}"))?;

        if let Err(e) = Self::extract_archive(bytes, &staged) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        let manifest = match Self::read_manifest_dir(&staged) {
            Ok(manifest) => manifest,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };
        if let Err(e) = self.check_install_compatible(&manifest) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        // The signature is detached: it covers the archive bytes, not a field
        // inside the archive (which could never be self-referential anyway).
        let verified = match self.verify_signature(bytes, detached_signature_hex) {
            Ok(check) => matches!(check, SignatureCheck::Verified),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };
        if !verified {
            tracing::warn!(
                plugin = %manifest.name,
                "installing unsigned plugin: no signing key is configured, so nothing about \
                 this archive has been checked"
            );
        }

        self.finalize_install(
            &manifest.name,
            &staged,
            install_dir,
            &manifest,
            verified,
            PluginPin {
                sha256: Some(digest),
                git_commit: None,
            },
        )
        .await
    }

    /// Take the install lock, enforce the pin, move the staged plugin into
    /// place, and record what was installed.
    async fn finalize_install(
        &self,
        name: &str,
        staged: &Path,
        install_dir: &Path,
        manifest: &PluginManifest,
        verified: bool,
        pin: PluginPin,
    ) -> Result<PathBuf, String> {
        let lock = {
            self.install_locks
                .entry(name.to_string())
                .or_insert_with(|| Arc::new(TokioMutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        if let Err(e) = Self::validate_plugin_name(name) {
            let _ = std::fs::remove_dir_all(staged);
            return Err(e);
        }

        let target_dir = install_dir.join(name);
        if target_dir.exists() {
            let _ = std::fs::remove_dir_all(staged);
            return Err(format!(
                "plugin '{name}' is already installed at {}",
                target_dir.display()
            ));
        }

        // Trust on first use: the first install records what it got, and later
        // installs have to match it.
        let store = match Self::check_pin(install_dir, name, &pin) {
            Ok(store) => store,
            Err(e) => {
                let _ = std::fs::remove_dir_all(staged);
                self.set_plugin_state(name, PluginState::Error(e.clone()));
                return Err(e);
            }
        };

        if let Err(e) = std::fs::rename(staged, &target_dir) {
            let _ = std::fs::remove_dir_all(staged);
            return Err(format!("failed to finalize plugin install: {e}"));
        }

        Self::record_pin(install_dir, store, name, &pin);
        manifest.warn_unimplemented_fields();

        let handle = PluginHandle {
            name: name.to_string(),
            version: manifest.version.clone(),
            state: PluginState::Active,
            path: target_dir.clone(),
            commands: manifest.commands.clone(),
            skills: manifest.skills.clone(),
            hooks: manifest.hooks.clone(),
            agents: manifest.agents.clone(),
            mcp_servers: manifest.mcp_servers.clone(),
            output_styles: manifest.output_styles.clone(),
            themes: manifest.themes.clone(),
            workflows: manifest.workflows.clone(),
            monitors: manifest.monitors.clone(),
            lsp_servers: manifest.lsp_servers.clone(),
            channels: manifest.channels.clone(),
            binaries: manifest.binaries.clone(),
            types: manifest.types.clone(),
            settings: manifest.settings.clone(),
            experimental: manifest.experimental.clone(),
            retry_count: 0,
            max_retries: 3,
            verified,
            last_retry_at: None,
        };
        self.plugins.insert(name.to_string(), handle);

        tracing::info!(
            plugin = %name,
            version = %manifest.version,
            path = %target_dir.display(),
            "installed plugin"
        );
        self.mark_needs_refresh();

        Ok(target_dir)
    }

    /// Load the pin store and check a candidate pin against it.
    pub(super) fn check_pin(
        install_dir: &Path,
        name: &str,
        pin: &PluginPin,
    ) -> Result<PluginPinStore, String> {
        let store = PluginPinStore::load(&install_dir.join(PIN_FILE_NAME))?;
        if let Some(existing) = store.get(name) {
            existing.check(pin)?;
        }
        Ok(store)
    }

    /// Record a pin and write the store back.
    ///
    /// A pin that cannot be written does not fail the install — the plugin is
    /// already in place and correct — but it is said out loud, because the
    /// protection it would have given is now missing.
    pub(super) fn record_pin(
        install_dir: &Path,
        mut store: PluginPinStore,
        name: &str,
        pin: &PluginPin,
    ) {
        if pin.is_empty() || store.get(name) == Some(pin) {
            return;
        }
        store.plugins.insert(name.to_string(), pin.clone());
        let path = install_dir.join(PIN_FILE_NAME);
        match store.save(&path) {
            Ok(()) => tracing::info!(plugin = %name, "pinned plugin contents for future installs"),
            Err(e) => tracing::warn!(
                plugin = %name,
                "installed, but the pin could not be written to {}: {e}",
                path.display()
            ),
        }
    }

    /// Install a plugin from the marketplace.
    ///
    /// Uses atomic temp-dir staging: downloads and extracts into a temporary
    /// directory, validates the structure, then renames atomically to the final
    /// location. On failure, the temporary directory is removed.
    ///
    /// Two forms are accepted:
    /// - a real [`MarketplacePlugin`] listing, whose `url` is its download URL;
    /// - a listing whose `url` is a bare plugin name, which is looked up in the
    ///   registered marketplaces. [`Self::install_plugin_by_name`] is the typed
    ///   entry point for that form.
    ///
    /// Whichever form is used, the archive's detached signature is fetched
    /// from `<download-url>.sig` when a signing key is configured.
    pub async fn install_plugin(
        &self,
        plugin: &MarketplacePlugin,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        // `codape plugin install <source>` passes its argument through both
        // the name and the url. When that argument names a directory, a git
        // remote or an archive, install from there rather than looking it up in
        // a marketplace. A real listing's url never looks like either.
        let detected = PluginSource::detect(&plugin.url);
        if !detected.is_marketplace() {
            return self.install_from_source(&detected, install_dir).await;
        }

        // A bare string is a marketplace plugin name; anything with a scheme is
        // the download URL of an already-fetched listing.
        let marketplace_name = match &detected {
            PluginSource::Marketplace { name } if !name.contains("://") => Some(name.clone()),
            _ => None,
        };
        let plugin_name = marketplace_name
            .clone()
            .unwrap_or_else(|| plugin.name.clone());

        if marketplace_name.is_some() && self.marketplaces.is_empty() {
            return Err(format!(
                "'{plugin_name}' is a marketplace plugin name, but no marketplace is \
                 registered; call PluginManager::register_marketplace(name, base_url) first"
            ));
        }

        Self::validate_plugin_name(&plugin_name)?;
        let target_dir = install_dir.join(&plugin_name);

        // Acquire install lock for this plugin name
        let lock = {
            self.install_locks
                .entry(plugin_name.clone())
                .or_insert_with(|| Arc::new(TokioMutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        // Check if already installed
        if target_dir.exists() {
            return Err(format!(
                "plugin '{plugin_name}' is already installed at {}",
                target_dir.display()
            ));
        }

        // Mark as installing
        let handle = PluginHandle {
            name: plugin_name.clone(),
            version: plugin.version.clone(),
            state: PluginState::Installing,
            path: target_dir.clone(),
            commands: Vec::new(),
            skills: Vec::new(),
            hooks: None,
            agents: None,
            mcp_servers: None,
            output_styles: None,
            themes: None,
            workflows: None,
            monitors: None,
            lsp_servers: None,
            channels: None,
            binaries: None,
            types: None,
            settings: None,
            experimental: None,
            retry_count: 0,
            max_retries: 3,
            verified: false,
            last_retry_at: None,
        };
        self.plugins.insert(plugin_name.clone(), handle);

        // Create a temporary staging directory
        let temp_dir = install_dir.join(format!(".install-{plugin_name}"));
        let _ = std::fs::remove_dir_all(&temp_dir); // clean up any previous failed attempt

        if let Err(e) = std::fs::create_dir_all(&temp_dir) {
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error(format!("temp dir creation failed: {e}")),
            );
            return Err(format!("failed to create temp dir: {e}"));
        }

        // Download the plugin archive. Keep the URL and client that served it
        // so the detached signature can be fetched from beside the archive.
        let archive = 'download: {
            for entry in &self.marketplaces {
                let conn = entry.value();
                // `{name}` is the template's placeholder, not a format argument.
                #[allow(clippy::literal_string_with_formatting_args)]
                let download_path = conn.download_endpoint.replace("{name}", &plugin_name);
                let url = format!("{}{}", conn.base_url, download_path);

                match conn.client.get(&url).send().await {
                    Ok(response) => {
                        if response.status().is_success() {
                            match response.bytes().await {
                                Ok(bytes) => {
                                    break 'download Some((
                                        bytes.to_vec(),
                                        url,
                                        conn.client.clone(),
                                    ));
                                }
                                Err(e) => tracing::warn!("failed to read plugin archive: {e}"),
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("failed to download plugin '{plugin_name}': {e}");
                    }
                }
            }
            None
        };

        let Some((bytes, download_url, client)) = archive else {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error("download failed from all marketplaces".into()),
            );
            return Err(format!(
                "failed to download plugin '{plugin_name}' from any marketplace"
            ));
        };

        // Extract the archive into the temp directory
        if let Err(e) = Self::extract_archive(&bytes, &temp_dir) {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error(format!("extraction failed: {e}")),
            );
            return Err(e);
        }

        // Validate extracted structure
        let manifest = match Self::validate_extracted_plugin(&temp_dir) {
            Ok(m) => m,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.set_plugin_state(
                    &plugin_name,
                    PluginState::Error(format!("validation failed: {e}")),
                );
                return Err(e);
            }
        };

        // Version compatibility check
        if !self.is_version_compatible(manifest.min_version.as_deref()) {
            let _ = std::fs::remove_dir_all(&temp_dir);
            let msg = format!(
                "plugin '{plugin_name}' requires Codape >= {} (current: {})",
                manifest.min_version.as_deref().unwrap_or("unknown"),
                self.app_version
            );
            self.set_plugin_state(&plugin_name, PluginState::Error(msg.clone()));
            return Err(msg);
        }

        // Signature verification. The signature is detached (`<url>.sig`); a
        // signature inside the manifest cannot cover the archive it lives in.
        // With a configured key the detached signature is mandatory.
        let detached_signature = if self.public_key.is_some() {
            match Self::fetch_detached_signature(&client, &download_url).await {
                Ok(signature) => Some(signature),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&temp_dir);
                    self.set_plugin_state(
                        &plugin_name,
                        PluginState::Error(format!("signature verification failed: {e}")),
                    );
                    return Err(e);
                }
            }
        } else {
            None
        };
        let signature = match self.verify_signature(&bytes, detached_signature.as_deref()) {
            Ok(check) => check,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.set_plugin_state(
                    &plugin_name,
                    PluginState::Error(format!("signature verification failed: {e}")),
                );
                return Err(e);
            }
        };
        let verified = matches!(signature, SignatureCheck::Verified);
        if !verified {
            tracing::warn!(
                plugin = %plugin_name,
                "installing unsigned plugin: no signing key is configured, so nothing about \
                 this archive has been checked"
            );
        }

        // Pin the archive's contents before anything is moved into place, so a
        // marketplace that serves different bytes the second time is refused
        // rather than installed.
        let pin = PluginPin {
            sha256: Some(sha256_hex(&bytes)),
            git_commit: None,
        };
        let store = match Self::check_pin(install_dir, &plugin_name, &pin) {
            Ok(store) => store,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.set_plugin_state(&plugin_name, PluginState::Error(e.clone()));
                return Err(e);
            }
        };

        // Atomically rename temp dir to final location
        if let Err(e) = std::fs::rename(&temp_dir, &target_dir) {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error(format!("atomic rename failed: {e}")),
            );
            return Err(format!("failed to finalize plugin install: {e}"));
        }

        Self::record_pin(install_dir, store, &plugin_name, &pin);

        // Clean up the archive file if it was left in the target dir
        let archive_path = target_dir.join("plugin.tar.gz");
        if archive_path.exists() {
            let _ = std::fs::remove_file(&archive_path);
        }

        // Update state to active
        let handle = PluginHandle {
            name: plugin_name.clone(),
            version: plugin.version.clone(),
            state: PluginState::Active,
            path: target_dir.clone(),
            commands: manifest.commands,
            skills: manifest.skills,
            hooks: manifest.hooks.clone(),
            agents: manifest.agents.clone(),
            mcp_servers: manifest.mcp_servers.clone(),
            output_styles: manifest.output_styles.clone(),
            themes: manifest.themes.clone(),
            workflows: manifest.workflows.clone(),
            monitors: manifest.monitors.clone(),
            lsp_servers: manifest.lsp_servers.clone(),
            channels: manifest.channels.clone(),
            binaries: manifest.binaries.clone(),
            types: manifest.types.clone(),
            settings: manifest.settings.clone(),
            experimental: manifest.experimental.clone(),
            retry_count: 0,
            max_retries: 3,
            verified,
            last_retry_at: None,
        };
        self.plugins.insert(plugin_name.clone(), handle);

        tracing::info!("installed plugin '{plugin_name}' v{}", plugin.version);

        self.mark_needs_refresh();
        Ok(target_dir)
    }

    /// Install a plugin by its name in a registered marketplace.
    ///
    /// This is the production entry point for `codape plugin install <name>`:
    /// register the marketplace once (see [`Self::register_marketplace`]), then
    /// call this with the name the marketplace lists. It fails with a clear
    /// error if no marketplace is registered, instead of silently reporting a
    /// download failure.
    pub async fn install_plugin_by_name(
        &self,
        name: &str,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        let listing = MarketplacePlugin {
            name: name.to_string(),
            version: "latest".to_string(),
            // A bare name is what install_plugin resolves against the
            // registered marketplaces.
            url: name.to_string(),
            description: String::new(),
        };
        self.install_plugin(&listing, install_dir).await
    }

    /// Set the state of a plugin by name.
    pub(super) fn set_plugin_state(&self, name: &str, state: PluginState) {
        if let Some(mut entry) = self.plugins.get_mut(name) {
            entry.state = state;
        }
    }
}
