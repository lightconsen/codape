# config Module Inspection

## Goal

Configuration layers: defaults → user config (`~/.codape/settings.json`) → project config (`.codape/settings.json`) → local config (`.codape/settings.local.json`), plus a managed/enterprise layer. Manages settings, feature flags, experiments, and enterprise policies.

## Design

### Key Types

- **`ConfigService`** (`settings.rs`) — Loads and merges configuration from all three levels.
- **`Settings`** (`settings.rs`) — Strongly-typed configuration struct with `config_version`, `api_key`, `provider`, `context_window`, and validation.
- **`ProviderSettings`** (`settings.rs`) — `base_url` and `request_timeout_secs` for the Anthropic-protocol endpoint, so an Anthropic-compatible provider is configured in `settings.json` instead of a per-provider environment wrapper. Only the **user** and **managed** layers contribute this block: a repository-controlled settings file must not redirect the endpoint that receives the API key. Validation requires an `http(s)://` URL and a timeout greater than zero.
- **`ContextWindowSettings`** (`settings.rs`) — Per-model context-window overrides plus an optional default.
- **`PermissionsSettings`** (`settings.rs`) — Claude-compatible `allow`/`deny`/`ask` rule strings; parsed/validated at load, compiled against the session cwd by `permission_rules::install_settings_rules`.
- **`RuntimeOverrides`** (`settings.rs`) — Environment-variable and CLI-arg overrides.
- **`ConfigError`** (`settings.rs`) — Error enum with `Io`, `Json`, `Validation`, `UnknownField`, and `TooLarge` variants.
- **`ConfigDiff`/`ConfigDiffEntry`** (`settings.rs`) — Structured diff between current settings and defaults with `render()` for human-readable output.
- **`config_home()`** (`settings.rs`) — Returns `~/.codape`.
- **`managed.rs`** — OS-level managed-settings carriers. `load_managed_plist` converts a macOS MDM property list (via the `plist` crate) to `Settings`; `load_managed_registry` reads `HKLM\SOFTWARE\Codape` (via `winreg`, Windows-only) and converts registry values to `Settings`. `default_managed_plist_path`, `DEFAULT_MACOS_MANAGED_PLIST_DOMAIN` and `WINDOWS_MANAGED_REGISTRY_KEY` expose the defaults.
- **`TelemetrySubConfig`** (`settings.rs`) — Endpoint/batch/sampling settings plus optional export-channel settings: `otlp_endpoint`, `otlp_headers`, `datadog_api_key`, `datadog_site`, `datadog_endpoint` (see [`docs/telemetry.md`](telemetry.md#channels)). `strict: true` enables the strict/HIPAA redaction mode; it is OR-ed with `CODAPE_HIPAA` and can only add the stricter mode, never remove it.
- **`FeatureFlags`** (`flags.rs`) — Toggleable features, including context-window experiment values. (The project-level override API in `flags.rs` has no caller yet; if it is ever wired up it must pass through workspace trust, because `.codape/flags.json` is a file a repository can write.)
- **`Experiments`** (`experiments.rs`) — A/B experiment configuration with disk caching.
- **`resolve_api_key()`** (`settings.rs`) — Resolves `keyring://` URI references to OS keychain secrets.
- **`migrate_settings()`** (`settings.rs`) — Schema migration chain (v0 → v1 → v2 → v3 → v4).

### Configuration Hierarchy

```
Defaults (compiled)
  ↓ override
~/.codape/settings.json (user-level)
  ↓ override
.codape/settings.json (project-level)
  ↓ override
.codape/settings.local.json (local, gitignored by convention; written by /init)
  ↓ override
managed sources (managed_settings.json → macOS plist → Windows registry; see below)
  ↓ override
Environment variables / CLI args
```

Every key is **winner-take-all** under merge except `permissions`: a higher
layer replaces the whole value rather than merging into it (the `telemetry`
sub-config is replaced wholesale, not field-by-field). Permission rules are
unioned across layers (defaults → user → project → local → managed) with stable
deduplication, because the layers are additive: a user allow must survive a
project layer that only adds a deny. A higher layer can neutralize a lower allow
with a deny/ask rule, but cannot delete it.

The project layer is found by walking up from the working directory, and the
walk **stops at the home directory and at the config home**. Without that stop,
a session started anywhere below `$HOME` — where most repositories live — found
`~/.codape/settings.json` as its nearest ancestor and loaded the user's own file
a second time as *project* config. The project file is migrated and written back
on load, so merely running `codape` rewrote the user's settings. The user file is
never a project override.

### Context Window Overrides

`context_window` maps model names to context-window sizes in tokens and may
carry a `default` for models without a per-model entry:

```json
{
  "context_window": {
    "default": 64000,
    "models": {
      "my-gateway-alias": 200000,
      "claude-sonnet-4-6": 200000
    }
  }
}
```

The value flows through every settings source and the normal merge chain.
Validation rejects zero windows and blank model names, so a mistyped value
cannot turn compaction off.

`Settings::context_window_overrides()` converts the field into the
`codape_core::types::ContextWindowOverrides` type used by the resolver.
Resolution precedence, environment variables, the client-data file
(`~/.codape/context_windows.json`), experiment syntax, and the built-in model
table are documented in [`docs/compact.md`](compact.md).

### Provider Endpoint and Timeout

`provider` selects an Anthropic-compatible endpoint and sets the HTTP request
timeout, so a provider such as a gateway or a regional endpoint needs neither
an environment variable nor a launch wrapper:

```json
{
  "model": "my-gateway-alias",
  "api_key": "sk-…",
  "provider": {
    "base_url": "https://api.example.com/anthropic",
    "request_timeout_secs": 3000
  }
}
```

`base_url` must start with `http://` or `https://`; `request_timeout_secs` must
be greater than zero (the transport default is 120 s). The block is honoured
only from the user and managed layers — project and project-local settings
cannot redirect the endpoint that receives the API key. Plugins cannot supply
it either.

### Environment Variables

Provider variables are read from both prefixes. The `CODAPE_*` spelling wins,
so a session can override a globally exported environment configuration:

| Setting | Codape | Claude-compatible |
|---|---|---|
| API key | `CODAPE_API_KEY`, `CODAPE_AUTH_TOKEN` | `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` |
| Base URL | `CODAPE_BASE_URL` | `ANTHROPIC_BASE_URL` |
| Model | `CODAPE_MODEL` | `ANTHROPIC_MODEL`, `OPENAI_MODEL` |
| Request timeout | `CODAPE_REQUEST_TIMEOUT_SECS` (seconds) | `API_TIMEOUT_MS` (milliseconds, rounded up) |
| Output ceiling | `CODAPE_MAX_TOKENS` | — |
| Provider-outage retries | `CODAPE_OUTAGE_RETRIES` | — |
| Outage retry base/ceiling | `CODAPE_OUTAGE_RETRY_BASE_MS`, `CODAPE_OUTAGE_RETRY_CEILING_MS` (milliseconds) | — |

`CODAPE_MAX_TOKENS` sets the per-request output ceiling (`max_tokens`). Unset,
blank, zero or non-numeric leaves the engine default (32 768). A value is
clamped to half the model's context window, because a request carries
`input + max_tokens` and one that cannot fit is rejected before compaction has
anything to compact. Raising it beyond the compaction reserve also means a
request sent at the compaction line can be rejected once, learned from, and
retried after compacting — which is why this is opt-in. A named agent
definition's `max_tokens` wins over it. See [`docs/compact.md`](compact.md).

A turn that stops on `max_tokens` having produced no text and no tool call is
re-asked once at twice the ceiling, but only when the doubled value still fits
the window *and* stays at or below half of it. At the default 32 768 that is
never true on a window of 64 K or less, so leaving this variable unset keeps
the behaviour unchanged; setting it is what makes the retry reachable. See
[`docs/compact.md`](compact.md#thresholds).

`CODAPE_OUTAGE_RETRIES` sets how many consecutive provider-outage turns a
session with work in it re-asks before ending the run (default **8**; `0`
disables the outage retry). A turn that succeeds resets the count. Each re-ask
waits `CODAPE_OUTAGE_RETRY_BASE_MS` (default 5000 ms), doubling per retry up to
`CODAPE_OUTAGE_RETRY_CEILING_MS` (default 300000 ms), so the default allowance
waits about 15 minutes between the first and last re-ask and rides out a
gateway returning `429 Upstream model provider is temporarily unavailable`
for several minutes. Invalid values are logged and ignored, leaving the
default for that field. The benchmark adapters forward all three variables
into the task container.

`settings.json` may also carry a Claude-compatible `env` object; it is applied
to the process at startup, before providers, the model resolver and feature
flags read the environment:

```json
{
  "env": {
    "CODAPE_BASE_URL": "https://api.example.com/anthropic",
    "CODAPE_API_KEY": "sk-…",
    "CODAPE_MODEL": "my-gateway-alias"
  }
}
```

Like `provider`, `env` is honoured only from the user and managed layers —
project and project-local settings are stripped during resolution, so a cloned
repository cannot inject variables. An explicit `provider` block or
`api_key` setting wins over the corresponding environment variable.

### UI Themes

Built-in themes are `dark` (default), `light`, `high-contrast` and
`tokyo-night`. Switch at runtime with `/theme <name>` (which also saves the
choice as `statusline.theme`) or set that key directly:

```json
{ "statusline": { "theme": "light" } }
```

`statusline.format` replaces the default statusline layout with a template.
Placeholders are bracketed and expanded from session state:

| Placeholder | Value |
|---|---|
| `[model]` | active model id |
| `[title]` | session title (shown once a title has been generated) |
| `[tokens]` | total tokens used in the session |
| `[cost]` | session cost |
| `[branch]` | current git branch |

An unknown placeholder is left visible as written, so a typo is visible rather
than silently dropped; an empty template falls back to the default layout.

```json
{ "statusline": { "format": "[branch] > [model] ([tokens])", "theme": "dark" } }
```

Custom themes are JSON files in `~/.codape/themes/`. The theme is keyed by
its `name` field, not the file name, and every colour field is required (the
same keys a built-in serializes: `background`, `foreground`, `dim`, `accent`,
`accent_secondary`, `user`, `assistant`, `tool`, `statusbar_bg`,
`statusbar_fg`, `error`, `warning`, `success`, `border`, `selection_bg`,
`selection_fg`, `input_bg`, `input_fg`, `overlay_bg`, `overlay_border`,
`vim_normal`, `vim_insert`, `notif_info`, `notif_warning`, `notif_error`):

```json
{
  "name": "my-theme",
  "background": "#1a1a2e",
  "foreground": "#e0e0e0",
  "...": "the remaining colour fields"
}
```

`/theme` lists built-ins, installed files and plugin themes. A file that fails
to parse is ignored by the loader; `/theme` reports "Theme could not be
loaded" if a name it accepted could not be registered.

Theme colours are 24-bit RGB. On a terminal that reports only 256 colours —
macOS Terminal.app is the common case, identified via `TERM_PROGRAM` — every
colour is mapped to the nearest xterm-256 entry before it is applied, because
Terminal.app renders 24-bit background sequences unreliably. Terminals that
advertise truecolor through `COLORTERM` or a `-direct` `TERM` keep the exact
palette.

### External Editor

`ctrl+x` in the TUI writes the prompt to a temporary Markdown file, hands the
terminal to an editor, and reads the file back when the editor exits
successfully. Two keys name that editor, and they are read from `settings.json`
first:

```json
{ "visual": "code -w", "editor": "vim" }
```

`visual` is preferred over `editor` (the same split the shell makes: `$VISUAL`
is the full-screen editor, `$EDITOR` the line one). When neither is set, the
process's `$VISUAL` then `$EDITOR` is used. The value is a program plus its
arguments, split on whitespace with quotes honoured; it is **not** run through a
shell, so `&&` chains and globs stay literal arguments rather than becoming
something the person did not write.

Both keys are allowed in a settings file but deliberately unmodelled: no layer
merges them, and they are the machine's own configuration. They still have to
appear in `KNOWN_SETTINGS_FIELDS` — a key outside that list rejects the whole
file (see *Invalid Files and Size Cap*), which would have discarded every other
setting in a file that named an editor.

### Output Style (`output_style`)

`/style <name>` records the style's **name** here, and a session start applies it
as appended system instructions:

```json
{ "output_style": "explanatory" }
```

The name rather than the prompt text: the text comes from a plugin manifest or
from the built-in styles, so storing the resolved prompt would pin a copy that a
later plugin update could not revise. A name this session cannot resolve — the
plugin that contributed it was removed — is dropped at startup rather than
applied, which is the same rule `/style` follows when it is typed. An explicit
`--append-system-prompt` outranks the persisted value, because that flag is a
request for this run.

Both modes apply it. The style's text occupies its own slot in the session,
separate from the appended prompt, and the three sources are joined in a fixed
order at submit time: an explicit `--append-system-prompt` (or one a command
added), then the style, then the session note. Keeping them apart is what makes
them additive: applying a style mid-session used to overwrite the append slot
outright, discarding the flag, and a headless run's operating note — the
"non-interactive, do not ask" paragraph — used to fill that slot before the
style was applied, so a persisted style was silently dropped on every `-p`
run.

The write is a read-modify-write of the whole document, so a style change does
not drop the file's other keys. `output_style` is in `KNOWN_SETTINGS_FIELDS`
for the reason given above: without it, the file `/style` itself writes would be
rejected whole at the next load.

### Permission Rules (`permissions.allow` / `deny` / `ask`)

Codape reads the Claude-compatible rule block from any settings layer:

```json
{
  "permissions": {
    "allow": ["Bash(git status)", "Bash(ls:*)", "Read(./docs/**)"],
    "deny":  ["Bash(rm:*)", "Read(./.env)", "Read(~/secrets/**)"],
    "ask":   ["Edit", "Write(src/prod/**)"]
  }
}
```

Supported syntax:

| Form | Meaning |
|---|---|
| `Tool` | the whole tool is allowed/denied/asked (`Edit`). |
| `Tool(glob)` | a path glob matched against the call's rule subject (Read/Write/Edit `file_path`, a file list, …). |
| `Bash(command)` | exact command match. |
| `Bash(prefix:*)` | the command starts with `prefix` at a word boundary (`git diff:*` matches `git diff --stat`, not `git differences`). |
| `Bash(glob)` | a glob over the whole command (`Bash(*)`, `Bash(ls *.rs)`). |
| `PowerShell(...)` | the same forms with PowerShell command semantics (segments split on `;`, `|`, `&&`; `:*` prefix matching). |

Path patterns accept two spellings: `./x` and bare `src/**` are relative to
the session cwd, `~/x` to the home directory, `//tmp/x` and `/etc/**` are
absolute. `*` does not cross `/`; `**` does. Matching happens against the
argument as written and a canonical form that the OS will actually open:
symlinks are followed **before** lexical `..` folding, and a not-yet-created
target resolves its nearest existing ancestor then re-attaches the missing
components. The canonical form is authoritative when it exists, so a lexical
spelling such as `link/../secret` cannot widen an allow rule. If the path
cannot be canonicalized at all, a lexical absolute form is used. Rule patterns
resolve the longest existing glob-free prefix the same way, so
`Read(./link/**)` matches files reached through a symlinked `link`.
The canonical path is not just a check-time spelling. `Read`, `Write`, `Edit`
and `NotebookEdit` open the file first, ask the OS for the **handle's** real
path (`/proc/self/fd` on Linux, `fcntl(F_GETPATH)` on macOS,
`GetFinalPathNameByHandle` on Windows), and use that same handle for the
read/write. The dispatcher compares the handle path with the subjects the
pre-dispatch check saw; a path that changed in between is re-evaluated by the
engine and refused unless the rules allow it. Write truncates only after this
verification, and the actual path is also re-checked against the sandbox path
policy. A Write that created a new file and then failed verification removes it
through the same parent-directory capability that created it, so cleanup cannot
delete a different file after a path swap. Directory-walk tools (`Grep`, `Glob`,
`ListDir`) open the root as a `cap-std` directory capability, verify the
capability's real path, and then
enumerate and open entries through that open handle. A rename or symlink swap of
the ambient root after the check therefore cannot redirect the walk. Symlinks
below the root are reported but never followed (and are not read as files).

Bash rules are matched against each command **segment**, not the raw string.
The splitter understands top-level quotes/escapes, `;`, `&&`, `||`, `|`, `|&`,
`&`, newlines, comments, `$(...)`/backticks, a wrapping `( ... )`, `sh -c`/
`eval` scripts, and leading `NAME=value` assignments. Common wrappers (`sudo`,
`env`, `timeout`, `nohup`, `xargs`, `find -exec`, ...) and the `time`/`!`
keywords have their inner command recovered as an additional segment, so a deny
rule still sees what they will run. For **deny/ask**, matching any segment
applies to the whole call. For **allow**, every segment must be covered by at
least one allow rule (rules compose), so `cd repo && git diff` is not
auto-approved by a rule that only covers `git diff`. `PowerShell(...)` and
`pwsh(...)` use the same command semantics as `Bash(...)`: `:*` prefix
matching, per-segment matching over `;`/`|`/`&&`, and the same opaque
analysis. PowerShell-specific wrappers and cmdlets (`Start-Process`,
`Invoke-Expression`/`iex`, `Invoke-Command`, `Start-Job`, `cmd`, ...) are
treated as opaque rather than modelled. Script blocks (`ForEach-Object { ... }`,
`Where-Object { ... }`), the `&` call operator and `-EncodedCommand` are opaque
too; their inner text is still split into segments so a deny rule can see a
command inside the block, but an allow rule never auto-approves it. The
`PowerShell` tool runs `pwsh -NoProfile -NonInteractive -Command ...` with the
same sanitized environment as Bash.

Wrappers whose arguments run another command are recovered for deny matching:
`awk` `system(...)`/`| "cmd"`, `sed`'s `e` command, `docker`/`podman exec`,
`kubectl exec`, and `ssh host command`. They remain opaque, so allow rules do
not approve them automatically.

A construct the analysis cannot fully model — shell functions/aliases, `source`,
`eval`, control flow, directly executed scripts (`./deploy.sh`), nested
interpreters (`python -c`, `sh -c`, ...), here-documents, process substitution,
dynamic command names, assignments to `PATH`/`IFS`/`BASH_ENV`/loader variables,
etc. — is marked **opaque**. Opaque calls are never auto-approved by an allow rule, including a
whole-tool `Bash` allow and the auto-classifier hook; without an approval
channel they are denied. The shell is also started with `--noprofile`/
`--norc` semantics (`sh` is non-interactive), `BASH_ENV`/`ENV`/exported
functions/`LD_PRELOAD`-style variables removed, and `PATH` stripped of relative
and workspace entries (home toolchain entries still work). This is not a full
POSIX parser, but security no longer depends on parsing every construct:
anything outside the modelled subset asks. Bash rules are not a sandbox;
`bypass-permissions` explicitly opts out of the guard, and a command that runs
another interpreter can still do anything that interpreter allows.

Precedence inside the rule set is **deny > ask > allow**. A configured deny is
evaluated before the plan/accept-edits shortcuts; `bypass-permissions` and
`dont-ask` remain hard mode overrides and ignore rules. Rules are installed in
the REPL, served sessions, and sub-agents (a child recompiles them against its
own working directory).

Malformed rules reject the **whole settings file** (the next layer wins), like
any other invalid value. Unknown subkeys such as `defaultMode` or
`additionalDirectories` are ignored for settings-file compatibility; those two
features are not implemented.

> **Security note:** project and local settings may grant `allow` rules, for
> settings-file compatibility. Cloning a repository therefore can pre-approve
> tools. Managed `deny`/`ask` rules still win, but review repository permission
> blocks like any other executable configuration. Plugins may never set
> `permissions`.

### Workspace Trust (a cloned repository is asked about once)

`.codape/settings.json` is committed to the repository, so `git clone` +
`codape` would otherwise run code the repository author wrote. Three keys can
do that, and they are the only three:

| Key | Why it needs a decision |
|---|---|
| `hooks` | Every entry is a command the host runs at a lifecycle event. |
| `permissions.allow` | Pre-approves tool calls, including `Bash`. |
| `mcp_servers` | Launches an external process and connects to it. |

`permissions.deny`/`ask` are **not** in that set: they only tighten what the
session may do, and refusing them would let a repository make its own sandbox
looser by writing something the host then ignores. Everything else in the file
— model, budget, vim mode, a deny rule — applies without asking.

When a workspace's project or project-local settings carry any of the three
keys, the first interactive run asks once, names the file and the counts, and
records the answer in `~/.codape/workspace_trust.json` **keyed by the workspace
path**. Trusting one clone says nothing about another. The answer can be
changed with `/trust` in the REPL, and `CODAPE_TRUST_WORKSPACE=1` records a
trusted decision up front for CI or a disposable container (`=0` refuses for
one run without touching the record).

An untrusted workspace loses exactly those three keys and keeps the rest. A
non-interactive run has nobody to ask, so it refuses unless the environment
says otherwise — a `-p` run in a fresh clone therefore ignores that clone's
hooks rather than running them. `--setting-sources` does not change this; it
reports provenance, not permission.

### Source Policies (repository-controlled files cannot relax privacy)

`load_settings_file` applies two policies after parsing, both keyed on the
settings *source*:

- **`permission_mode`** — project/local settings may not set `auto` or
  `bypass-permissions`; the value is dropped so the next layer wins.
- **`permissions`** — project/local settings may grant allow rules, but only
  in a workspace the user has trusted (see *Workspace Trust* above);
  plugin-supplied `permissions` is never taken.
- **`telemetry_enabled`** — project/local settings may only **disable**
  telemetry. An attempt to set `true` is dropped, so a repository-committed
  `.codape/settings.json` can never turn telemetry on for a user who has not
  consented. User, flag, and managed sources may enable it.

### Invalid Files and Size Cap

A settings file is applied **whole or not at all**: an oversized file
(> `MAX_SETTINGS_FILE_BYTES`, 2 MiB), an unknown key, invalid JSON, or a failed
validation rejects the entire file, and `ConfigService::resolve` falls back to
the next layer. A file is never partially applied.

One exception is the **restrictive re-read**: an unrecognized `permission_mode`
is dropped (with a warning) rather than rejecting the file, so the remaining keys
still apply and the effective mode falls back to the most restrictive default
(`"default"`). Every other invalid value rejects the whole file.

### Enterprise Carriers

Managed carriers are merged in a fixed order, lowest priority first. Every
carrier is finalized as the `"managed"` source, so (unlike project settings) it
may enable telemetry and security-sensitive permission modes. All carriers go
through the same unknown-key check, migration and validation as a normal
settings file.

| Carrier | Status |
|---|---|
| Remote HTTP | Implemented — `remote_settings.rs` (checksum-verified fetch, disk cache, fail-open, `LoadingBarrier`). |
| Managed file | Implemented — `ConfigService::with_managed_settings_path` reads a `ManagedSettings` document, verifies its SHA-256 checksum (mismatch ⇒ ignored, fail closed), and merges it after user/project settings. Default path `<config_dir>/managed_settings.json`, overridable with `CODAPE_MANAGED_SETTINGS_PATH` so it can point at an admin-controlled location. |
| macOS plist (MDM) | Implemented — `ConfigService::with_managed_settings_plist(path)` reads a property list with the `plist` crate; `with_default_macos_managed_plist()` selects `/Library/Managed Preferences/dev.codape.plist`. The top level must be a dictionary of settings keys (`model`, `permission_mode`, `telemetry_enabled`, `telemetry`, …). Merged after the managed file. No checksum is verified (the OS protects `/Library/Managed Preferences`); the file is still size-capped, validated, and rejected whole on an unknown key. |
| Windows HKLM registry | Implemented, **unverified** — `ConfigService::with_managed_settings_registry_key(path)` (or `with_default_windows_managed_registry()` for `HKLM\SOFTWARE\Codape`) reads values via `winreg`. Merged last. The reader is compile-gated to Windows and has not been executed on the macOS development machine; its pure value-conversion layer is unit-tested on every platform. |

#### Windows registry value mapping

The registry has no boolean or float type, so a few keys are normalized:

| Key | Registry type | Mapping |
|---|---|---|
| `model`, `permission_mode`, `api_key` | `REG_SZ` | string |
| `telemetry_enabled` | `REG_DWORD` or `REG_SZ` | `0`/`false` ⇒ `false`, non-zero/`true` ⇒ `true` |
| `config_version` | `REG_DWORD`/`REG_QWORD`, or numeric `REG_SZ` | unsigned integer |
| `max_budget_usd` | `REG_SZ` | decimal number |
| `telemetry`, `hooks`, `mcp_servers`, `context_window`, `permissions` | `REG_SZ` | JSON value |
| other supported names | `REG_SZ`, `REG_DWORD`, `REG_QWORD`, `REG_MULTI_SZ` | string, number, number, array |

Unknown value names and unparseable values cause the whole registry carrier to
be skipped with a warning — a typo must not silently produce a partial policy.
Other value types (for example `REG_BINARY`) are ignored. Missing keys are
treated as absent.

`org_policy.rs` (model allowlists, tool blocks, budget caps) is an in-memory
enforcement layer with no runtime consumer wired yet — it is not a settings
carrier.

**No `preserveOnWrite` needed:** in layouts where managed keys can live in the
same `settings.json` the CLI rewrites, a non-managed write could delete an
admin key, so those systems need a preservation flag. In Codape, managed
settings are a separate source (file/remote) applied *after* user/project
settings, so a rewrite of a user or project file can never delete a managed
value. The mechanism has no trigger here, so adding it would be dead code.

## Current Status

The `codape-config` crate is implemented with no stubs. `WINNER_ONLY_UNDER_MERGE`
and `preserveOnWrite` are deliberate ⚪ (see above). The macOS plist carrier is
implemented and tested on macOS; the Windows registry carrier is implemented and
compile-gated but **unverified** — it has not run on this development machine.

### Export-channel settings

`telemetry` may carry the optional OTLP and Datadog channel settings:

```json
{
  "telemetry": {
    "otlp_endpoint": "http://localhost:4318",
    "otlp_headers": "x-api-key=collector-key",
    "datadog_api_key": "…",
    "datadog_site": "datadoghq.eu",
    "datadog_endpoint": "https://http-intake.logs.datadoghq.eu/api/v2/logs"
  }
}
```

The telemetry crate reads the equivalent `CODAPE_OTLP_*` / `CODAPE_DATADOG_*`
environment variables directly (see [`docs/telemetry.md`](telemetry.md#channels));
embedders that construct `codape_telemetry::ChannelConfig` can pass these
settings explicitly with `TelemetryUploader::with_channels`.

### Secret store (MCP tokens)

`secret_store.rs` persists the MCP OAuth tokens both `OAuthManager` and the
`McpAuth` tool read. The OS keychain (service `codape`, one account per store
path) is preferred; `CODAPE_DISABLE_KEYCHAIN` forces the private-file fallback
at `~/.codape/mcp_tokens.json`, which is what CI uses.

The fallback file is written atomically from a sibling temp file:

- **Unix** — the temp file is created with mode `0600` and renamed over the
  target, so the credential is never world-readable, including on overwrite.
- **Windows** — the temp file's DACL is replaced with an explicit, protected
  DACL that grants only the process token's user SID full access, then read
  back and verified to contain exactly that one ACE. If the DACL cannot be
  applied and verified the write **fails closed**: the temp file is discarded
  and no token file is written, rather than renaming a credential into place
  under an inherited ACL. This path is compile-gated to Windows and has not
  been executed on a Windows host in this tree.

A plaintext file left by an older version is migrated on the next successful
keychain read or write: it is removed, or tightened to owner-only if removal
fails.

### Tests

`cargo test -p codape-config` covers:

- macOS plist loading, unknown-key rejection, missing-file handling, and
  precedence over the managed JSON file (compile-gated to macOS).
- registry value conversion (`REG_SZ`/`REG_DWORD`/`REG_QWORD`/`REG_MULTI_SZ`,
  boolean/float/JSON normalization, invalid values), on every platform.
- registry carrier inertness on non-Windows.
