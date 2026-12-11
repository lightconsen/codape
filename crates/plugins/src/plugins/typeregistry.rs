//! The TypeScript declaration registry a plugin's `types` component is
//!
//! Split out of the plugins monolith.

/// One `.d.ts` declaration made available to the session.
///
/// `source` is the file text. Codape has no TypeScript runtime, so "loaded"
/// here means exactly this: the declaration is read into memory and exposed
/// through [`PluginTypeRegistry`] so `/plugin components` can list it and
/// [`PluginManager::export_plugin_types`](super::PluginManager::export_plugin_types) can write it to a stable directory.
/// There is no LSP or tool that consumes the declaration at runtime — Codape
/// does not run a TypeScript language server against it — and it is never
/// executed, type-checked, or compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTypeFile {
    /// The plugin that exported the declaration.
    pub plugin: String,
    /// The declaration name (an object key, or derived from the file name).
    pub name: String,
    /// The path, relative to the plugin directory.
    pub path: String,
    /// The file text, read from disk.
    pub source: String,
}

/// The `.d.ts` declarations of the active plugins, read into memory.
///
/// This is the runtime consumer for the manifest `types` field: the plugin
/// crate validated the declaration, [`PluginManager::export_plugin_types`](super::PluginManager::export_plugin_types)
/// writes it to a stable directory, and this registry reads the files back so
/// `/plugin components` can list them. There is no TypeScript execution here —
/// see [`PluginTypeFile`] for what "loaded" means.
#[derive(Debug, Clone, Default)]
pub struct PluginTypeRegistry {
    pub(super) files: Vec<PluginTypeFile>,
    pub(super) errors: Vec<(String, String)>,
}

impl PluginTypeRegistry {
    /// The declarations that were read, in plugin-name order.
    #[must_use]
    pub fn list(&self) -> &[PluginTypeFile] {
        &self.files
    }

    /// The declaration with the given name, if any.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&PluginTypeFile> {
        self.files.iter().find(|file| file.name == name)
    }

    /// The source text of a declaration, for printing.
    #[must_use]
    pub fn render(&self, name: &str) -> Option<&str> {
        self.get(name).map(|file| file.source.as_str())
    }

    /// Whether any declaration was read.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Declarations that could not be read, as `(plugin, error)`.
    ///
    /// A missing file is reported here rather than silently skipped: a plugin
    /// whose types do not load is exactly the case a caller needs to know
    /// about.
    #[must_use]
    pub fn errors(&self) -> &[(String, String)] {
        &self.errors
    }
}
