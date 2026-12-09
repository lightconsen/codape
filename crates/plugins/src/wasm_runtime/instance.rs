//! One loaded module: instantiating it and calling into it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::{
    PLUGIN_FUEL, PLUGIN_MAX_MEMORY_BYTES, PluginCommandInfo, PluginSkillInfo, PluginStore,
    PluginWasmInstance, PrescanLimits, StoreState, USER_CONFIG_FUNCTION, USER_CONFIG_MODULE,
    WasmCompilerCommand, ensure_within_size_cap, load_module, prescan_module, read_cstring,
    resolved_cache_dir, resolved_compiler_command, sandboxed_engine, write_to_memory,
    write_user_config,
};

impl PluginWasmInstance {
    /// Load a WASM module from the given path with no `userConfig` options.
    ///
    /// The file is rejected before compilation if it is larger than
    /// `PLUGIN_MAX_WASM_BYTES`. The metadata check avoids reading an oversized
    /// file into memory at all; the length is checked again after reading in
    /// case the file changed between the two calls.
    ///
    /// The module is loaded from the AOT cache when a compatible entry exists;
    /// otherwise it is compiled by the host-injected command (or a helper next
    /// to the executable). With neither available, loading **fails closed** —
    /// this function never compiles untrusted code in-process.
    pub fn new(wasm_path: &std::path::Path) -> Result<Self, String> {
        Self::load_with(wasm_path, resolved_compiler_command(), None)
    }

    /// Load a WASM module and make resolved `userConfig` options available to
    /// it through the `codape.user_config` import.
    ///
    /// `user_config` holds the same values a process plugin receives as
    /// `CODAPE_PLUGIN_OPTION_<KEY>`: one entry per resolved option, with
    /// absent optional options simply missing. The values are encoded as one
    /// JSON object; a plugin receives them only if it imports and calls
    /// `codape.user_config`. A module with no imports loads and runs exactly
    /// as before.
    pub fn new_with_options(
        wasm_path: &std::path::Path,
        user_config: HashMap<String, String>,
    ) -> Result<Self, String> {
        Self::load_with_options(wasm_path, resolved_compiler_command(), None, user_config)
    }

    /// Load with an explicit compiler command and cache directory.
    ///
    /// `compiler: None` disables compilation for this call, which makes the
    /// fail-closed path testable. `cache_dir: None` uses the resolved default.
    /// This is an internal seam; hosts configure the runtime with
    /// [`set_compiler_command`] and call [`PluginWasmInstance::new`].
    #[doc(hidden)]
    pub fn load_with(
        wasm_path: &std::path::Path,
        compiler: Option<WasmCompilerCommand>,
        cache_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::load_with_options(wasm_path, compiler, cache_dir, HashMap::new())
    }

    /// [`PluginWasmInstance::new_with_options`] with explicit compiler and
    /// cache-directory seams. Internal; used by tests.
    #[doc(hidden)]
    pub fn load_with_options(
        wasm_path: &std::path::Path,
        compiler: Option<WasmCompilerCommand>,
        cache_dir: Option<PathBuf>,
        user_config: HashMap<String, String>,
    ) -> Result<Self, String> {
        // BTreeMap gives the JSON a stable key order, so the same options
        // always produce the same bytes (useful for tests and diagnostics).
        let user_config: std::collections::BTreeMap<_, _> = user_config.into_iter().collect();
        let user_config: Arc<[u8]> = serde_json::to_vec(&user_config)
            .map_err(|e| format!("failed to serialize WASM userConfig: {e}"))?
            .into();

        let engine = sandboxed_engine()?;

        let metadata = std::fs::metadata(wasm_path)
            .map_err(|e| format!("failed to read WASM module '{}': {e}", wasm_path.display()))?;
        ensure_within_size_cap(wasm_path, metadata.len())?;
        let bytes = std::fs::read(wasm_path)
            .map_err(|e| format!("failed to read WASM module '{}': {e}", wasm_path.display()))?;
        ensure_within_size_cap(wasm_path, bytes.len() as u64)?;

        // The linear pre-scan is the first gate: it runs before any compiler
        // process is started, and the compiler repeats it for the bytes it
        // receives.
        let name = wasm_path.display().to_string();
        let scanned = prescan_module(&name, &bytes, PrescanLimits::default())?;

        let cache_dir = cache_dir.unwrap_or_else(resolved_cache_dir);
        let module = load_module(&engine, wasm_path, &scanned, compiler, &cache_dir)?;
        Ok(Self {
            engine,
            module,
            user_config,
            initialized: false,
            commands: Vec::new(),
            skills: Vec::new(),
        })
    }

    /// Create a fresh, resource-limited `Store` for a single plugin call.
    ///
    /// Every call gets its own store, so the fuel budget and memory ceiling are
    /// reset per call rather than accumulating across calls.
    fn new_store(&self) -> Result<PluginStore, String> {
        let limits = wasmtime::StoreLimitsBuilder::new()
            .memory_size(PLUGIN_MAX_MEMORY_BYTES)
            .build();
        let mut store = wasmtime::Store::new(
            &self.engine,
            StoreState {
                limits,
                user_config: Arc::clone(&self.user_config),
            },
        );
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(PLUGIN_FUEL)
            .map_err(|e| format!("failed to set WASM fuel: {e}"))?;
        Ok(store)
    }

    /// Build a linker with the one host interface a plugin may import.
    ///
    /// The function is defined unconditionally: a module that does not import
    /// it is instantiated with an empty import set exactly as before. WASI is
    /// still absent, so a module importing anything else fails to instantiate.
    fn linker(&self) -> Result<wasmtime::Linker<StoreState>, String> {
        let mut linker = wasmtime::Linker::new(&self.engine);
        linker
            .func_wrap(
                USER_CONFIG_MODULE,
                USER_CONFIG_FUNCTION,
                |mut caller: wasmtime::Caller<'_, StoreState>, ptr: i32, capacity: i32| -> i32 {
                    write_user_config(&mut caller, ptr, capacity)
                },
            )
            .map_err(|e| format!("failed to define the WASM user_config import: {e}"))?;
        Ok(linker)
    }

    /// Check if initialized.
    #[must_use]
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Get discovered commands.
    #[must_use]
    pub fn commands(&self) -> &[PluginCommandInfo] {
        &self.commands
    }

    /// Get discovered skills.
    #[must_use]
    pub fn skills(&self) -> &[PluginSkillInfo] {
        &self.skills
    }

    /// Perform the codape initialize handshake.
    pub fn initialize(&mut self) -> Result<serde_json::Value, String> {
        let config = serde_json::json!({
            "protocolVersion": "1.0",
            "capabilities": {},
            "clientInfo": {
                "name": "codape",
                "version": env!("CARGO_PKG_VERSION")
            }
        });
        let result = self.call_with_json("codape_initialize", Some(&config.to_string()))?;
        self.initialized = true;
        Ok(result)
    }

    /// Discover commands from the plugin.
    pub fn list_commands(&mut self) -> Result<Vec<PluginCommandInfo>, String> {
        let result = self.call_with_json("codape_commands_list", None)?;
        let commands: Vec<PluginCommandInfo> = serde_json::from_value(result)
            .map_err(|e| format!("failed to parse commands/list response: {e}"))?;
        self.commands.clone_from(&commands);
        Ok(commands)
    }

    /// Discover skills from the plugin.
    pub fn list_skills(&mut self) -> Result<Vec<PluginSkillInfo>, String> {
        let result = self.call_with_json("codape_skills_list", None)?;
        let skills: Vec<PluginSkillInfo> = serde_json::from_value(result)
            .map_err(|e| format!("failed to parse skills/list response: {e}"))?;
        self.skills.clone_from(&skills);
        Ok(skills)
    }

    /// Execute a plugin command.
    pub fn execute_command(&mut self, name: &str, args: &[String]) -> Result<String, String> {
        let args_json =
            serde_json::to_string(args).map_err(|e| format!("failed to serialize args: {e}"))?;
        let result = self.call_with_two_strings("codape_command_execute", name, &args_json)?;
        match result {
            serde_json::Value::String(s) => Ok(s),
            other => Ok(other.to_string()),
        }
    }

    /// Execute a plugin skill.
    pub fn execute_skill(
        &mut self,
        name: &str,
        context: &serde_json::Value,
    ) -> Result<String, String> {
        let ctx_json = context.to_string();
        let result = self.call_with_two_strings("codape_skill_execute", name, &ctx_json)?;
        match result {
            serde_json::Value::String(s) => Ok(s),
            other => Ok(other.to_string()),
        }
    }

    /// Internal helper: call a guest function that takes an optional JSON
    /// string and returns a JSON string pointer.
    fn call_with_json(
        &self,
        method: &str,
        params_json: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        tokio::task::block_in_place(|| {
            let mut store = self.new_store()?;
            let linker = self.linker()?;
            let instance = linker
                .instantiate(&mut store, &self.module)
                .map_err(|e| format!("failed to instantiate WASM module: {e}"))?;

            let memory = instance
                .get_memory(&mut store, "memory")
                .ok_or("WASM module does not export 'memory'")?;
            let alloc = instance
                .get_typed_func::<i32, i32>(&mut store, "alloc")
                .map_err(|e| format!("WASM module missing 'alloc': {e}"))?;
            let dealloc = instance
                .get_typed_func::<(i32, i32), ()>(&mut store, "dealloc")
                .map_err(|e| format!("WASM module missing 'dealloc': {e}"))?;

            let result_ptr = if let Some(json) = params_json {
                let func = instance
                    .get_typed_func::<(i32, i32), i32>(&mut store, method)
                    .map_err(|e| format!("WASM module missing '{method}': {e}"))?;
                let (ptr, len) = write_to_memory(&memory, &mut store, &alloc, json)?;
                let r = func
                    .call(&mut store, (ptr, len))
                    .map_err(|e| format!("WASM call '{method}' failed: {e:#}"))?;
                let _ = dealloc.call(&mut store, (ptr, len));
                r
            } else {
                let func = instance
                    .get_typed_func::<(), i32>(&mut store, method)
                    .map_err(|e| format!("WASM module missing '{method}': {e}"))?;
                func.call(&mut store, ())
                    .map_err(|e| format!("WASM call '{method}' failed: {e}"))?
            };

            let result_json = read_cstring(&memory, &store, result_ptr)?;
            let result_len = i32::try_from(result_json.len())
                .map_err(|_| "WASM result exceeds i32 length".to_string())?;
            let _ = dealloc.call(&mut store, (result_ptr, result_len));

            serde_json::from_str(&result_json)
                .map_err(|e| format!("failed to parse WASM JSON result: {e}"))
        })
    }

    /// Internal helper: call a guest function that takes two strings
    /// `(ptr1, len1, ptr2, len2) -> i32`.
    fn call_with_two_strings(
        &self,
        method: &str,
        s1: &str,
        s2: &str,
    ) -> Result<serde_json::Value, String> {
        tokio::task::block_in_place(|| {
            let mut store = self.new_store()?;
            let linker = self.linker()?;
            let instance = linker
                .instantiate(&mut store, &self.module)
                .map_err(|e| format!("failed to instantiate WASM module: {e}"))?;

            let memory = instance
                .get_memory(&mut store, "memory")
                .ok_or("WASM module does not export 'memory'")?;
            let alloc = instance
                .get_typed_func::<i32, i32>(&mut store, "alloc")
                .map_err(|e| format!("WASM module missing 'alloc': {e}"))?;
            let dealloc = instance
                .get_typed_func::<(i32, i32), ()>(&mut store, "dealloc")
                .map_err(|e| format!("WASM module missing 'dealloc': {e}"))?;
            let func = instance
                .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, method)
                .map_err(|e| format!("WASM module missing '{method}': {e}"))?;

            let (p1, l1) = write_to_memory(&memory, &mut store, &alloc, s1)?;
            let (p2, l2) = write_to_memory(&memory, &mut store, &alloc, s2)?;

            let result_ptr = func
                .call(&mut store, (p1, l1, p2, l2))
                .map_err(|e| format!("WASM call '{method}' failed: {e:#}"))?;

            let _ = dealloc.call(&mut store, (p1, l1));
            let _ = dealloc.call(&mut store, (p2, l2));

            let result_json = read_cstring(&memory, &store, result_ptr)?;
            let result_len = i32::try_from(result_json.len())
                .map_err(|_| "WASM result exceeds i32 length".to_string())?;
            let _ = dealloc.call(&mut store, (result_ptr, result_len));

            serde_json::from_str(&result_json)
                .map_err(|e| format!("failed to parse WASM JSON result: {e}"))
        })
    }
}
