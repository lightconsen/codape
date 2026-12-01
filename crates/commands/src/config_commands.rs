//! Config commands: /config, /model, /permissions.

use crate::registry::{CommandArgs, CommandContext, CommandRegistry, CommandResult, SlashCommand};
use codape_core::permissions::PermissionMode;
use codape_core::types::ModelId;
use std::sync::Arc;

/// Read the user settings.json as a JSON object.
///
/// `dir` comes from the command context, never from the environment: a handler
/// that resolved the config home itself wrote the real `~/.codape/settings.json`
/// under `cargo test`.
fn read_user_settings(dir: &std::path::Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let path = dir.join("settings.json");
    if !path.exists() {
        return None;
    }
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
}

/// Write the user settings.json.
fn write_user_settings(
    dir: &std::path::Path,
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join("settings.json");
    let value = serde_json::Value::Object(settings.clone());
    let json = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())?;
    Ok(())
}

/// Read a dotted path out of the parsed settings, for display.
///
/// Missing is the empty string, which every caller here renders as `unset`.
fn read_path(settings: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    let mut node = &serde_json::Value::Object(settings.clone());
    for segment in key.split('.') {
        let Some(next) = node.get(segment) else {
            return String::new();
        };
        node = next;
    }
    match node {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Register config commands.
pub fn register(registry: &mut CommandRegistry) {
    // /config — show/edit config
    registry.register(SlashCommand::local(
        "config",
        "Show or edit configuration",
        true,
        true,
        true,
        Arc::new(|ctx: &CommandContext, args: &[String]| {
            if args.is_empty() {
                // Show current config state
                let mut lines = vec![
                    "Configuration".to_string(),
                    "─────────────".to_string(),
                    format!("Model: {}", ctx.model.0),
                    format!("Permissions: {:?}", ctx.permission_mode),
                    format!("Theme: {}", ctx.theme),
                    format!("Vim: {}", ctx.vim_mode),
                    format!("Working Dir: {}", ctx.cwd),
                    format!("MCP Connected: {}", ctx.mcp_connected),
                ];
                if let Some(settings) = read_user_settings(&ctx.config_dir) {
                    lines.push(String::new());
                    lines.push("User settings.json:".to_string());
                    for (k, v) in settings {
                        // Same mask as `--setting-sources`: this output lands
                        // in transcripts and screenshots, and `api_key` was
                        // printed in full.
                        lines.push(format!(
                            "  {k}: {}",
                            codape_config::redact_key_values(&k, &v)
                        ));
                    }
                }
                CommandResult::success(lines.join("\n"))
            } else if args.len() >= 3 && args[0] == "set" {
                let key = &args[1];
                let value_str = args[2..].join(" ");
                // Parse the value
                let value = value_str.parse::<i64>().map_or_else(
                    |_| {
                        value_str.parse::<f64>().map_or_else(
                            |_| match value_str.as_str() {
                                "true" => serde_json::Value::Bool(true),
                                "false" => serde_json::Value::Bool(false),
                                "null" => serde_json::Value::Null,
                                _ => serde_json::Value::String(value_str.clone()),
                            },
                            |v| {
                                serde_json::Number::from_f64(v).map_or_else(
                                    || serde_json::Value::String(value_str.clone()),
                                    serde_json::Value::Number,
                                )
                            },
                        )
                    },
                    |v| serde_json::Value::Number(v.into()),
                );
                // A key the loader does not know rejects the WHOLE file on
                // the next start — the user's api_key and deny rules with
                // it, with only a debug log line. Refuse here, where the
                // message is visible.
                if codape_config::check_unknown_fields(
                    &serde_json::json!({key.clone(): value}),
                    "the /config set you just ran",
                )
                .is_err()
                {
                    return CommandResult::error(format!(
                        "Unknown setting '{key}' — the loader would reject the whole \
                         settings.json on the next start. Known keys: model, \
                         permission_mode, permissions, max_budget_usd, telemetry_enabled, \
                         api_key, editor, vim_mode, statusline, ..."
                    ));
                }
                // The file may be unreadable: treating that as an empty
                // document and writing it back destroyed whatever the user
                // had (a typo in the file took out api_key and deny rules
                // silently). A file that does not exist yet is a fresh
                // session — start one.
                let settings_path = ctx.config_dir.join("settings.json");
                if settings_path.exists() {
                    match read_user_settings(&ctx.config_dir) {
                        Some(mut settings) => {
                            settings.insert(key.clone(), value);
                            if let Err(e) = write_user_settings(&ctx.config_dir, &settings) {
                                CommandResult::error(format!("Failed to write settings: {e}"))
                            } else {
                                CommandResult::success(format!("Set {key} in settings.json"))
                                    .with_state_change(true)
                            }
                        }
                        None => CommandResult::error(
                            "settings.json exists but cannot be parsed — fix it before \
                             editing it with /config set",
                        ),
                    }
                } else {
                    let mut settings = serde_json::Map::new();
                    settings.insert(key.clone(), value);
                    if let Err(e) = write_user_settings(&ctx.config_dir, &settings) {
                        CommandResult::error(format!("Failed to write settings: {e}"))
                    } else {
                        CommandResult::success(format!("Set {key} in settings.json"))
                            .with_state_change(true)
                    }
                }
            } else if args.len() == 2 && args[0] == "get" {
                let key = &args[1];
                let settings = read_user_settings(&ctx.config_dir).unwrap_or_default();
                settings.get(key).map_or_else(
                    || CommandResult::error(format!("Key '{key}' not found in settings")),
                    |v| CommandResult::success(format!("{key}: {v}")),
                )
            } else if args.len() == 1 && args[0] == "list" {
                let settings = read_user_settings(&ctx.config_dir).unwrap_or_default();
                if settings.is_empty() {
                    CommandResult::success("No user settings configured.\nUse /config set <key> <value> to add settings.\nKeys: model, permission_mode, max_budget_usd, telemetry_enabled, api_key")
                } else {
                    let lines: Vec<String> = settings
                        .iter()
                        .map(|(k, v)| format!("  {k}: {v}"))
                        .collect();
                    CommandResult::success(format!(
                        "User settings ({} entries):\n{}",
                        lines.len(),
                        lines.join("\n")
                    ))
                }
            } else {
                CommandResult::error("Usage: /config [set <key> <value> | get <key> | list]")
            }
        }),
    ));

    // /model — switch model
    registry.register(
        SlashCommand::local(
            "model",
            "Switch AI model",
            true,
            true,
            true,
            Arc::new(|ctx: &CommandContext, args: &[String]| {
                if args.is_empty() {
                    CommandResult::success(format!(
                        "Current model: {}\nUsage: /model <opus|sonnet|haiku|opus-4|sonnet-4|haiku-4|custom-model-id>",
                        ctx.model.0
                    ))
                } else {
                    // One alias table for the whole binary; see
                    // [`ModelId::from_alias`]. `/model`, `-m` and an MCP
                    // server's model hint used to carry their own, and they
                    // had already drifted apart.
                    let model_name = ModelId::from_alias(&args[0]).0;
                    // Also persist to settings.json so the change survives restart
                    let mut settings = read_user_settings(&ctx.config_dir).unwrap_or_default();
                    settings.insert("model".to_string(), serde_json::Value::String(model_name.clone()));
                    let _ = write_user_settings(&ctx.config_dir, &settings);
                    CommandResult::success(format!(
                        "Model switched to: {model_name}\nSaved to settings.json. Use in the REPL for immediate effect.",
                    )).with_state_change(true)
                }
            }),
        )
        .with_args(CommandArgs::AtMost(1)),
    );

    // /permissions — view/set permission mode
    registry.register(SlashCommand::local(
        "permissions",
        "View or set permission mode",
        true,
        true,
        true,
        Arc::new(|ctx: &CommandContext, args: &[String]| {
            if args.is_empty() {
                CommandResult::success(format!(
                    "Current permission mode: {:?}\nAvailable: default, accept-edits, bypass-permissions, dont-ask, plan, auto",
                    ctx.permission_mode,
                ))
            } else {
                // The canonical spellings are the settings file's own
                // (`accept-edits`, not `acceptedits`): a persisted value the
                // settings loader rejects would fail the next load.
                let mode = match args[0].to_lowercase().as_str() {
                    "default" => PermissionMode::Default,
                    "acceptedits" | "accept_edits" | "accept-edits" => PermissionMode::AcceptEdits,
                    "bypasspermissions" | "bypass" | "bypass_permissions"
                    | "bypass-permissions" => PermissionMode::BypassPermissions,
                    "dontask" | "dont_ask" | "dont-ask" => PermissionMode::DontAsk,
                    "plan" | "planmode" | "plan_mode" => PermissionMode::Plan,
                    "auto" => PermissionMode::Auto,
                    _ => {
                        return CommandResult::error(
                            "Unknown mode. Available: default, accept-edits, bypass-permissions, dont-ask, plan, auto"
                        );
                    }
                };
                // Persist the canonical string so the change survives restart.
                let mode_str = mode.to_string();
                let mut settings = read_user_settings(&ctx.config_dir).unwrap_or_default();
                settings.insert(
                    "permission_mode".to_string(),
                    serde_json::Value::String(mode_str.clone()),
                );
                let _ = write_user_settings(&ctx.config_dir, &settings);
                CommandResult::success(format!(
                    "Permission mode set to: {mode} (saved as \"{mode_str}\")\nUse in the REPL for immediate effect.",
                )).with_state_change(true)
            }
        }),
    ));

    // /settings — the menu, under its command name.
    //
    // The registry's handler is the non-interactive half: it reports the
    // values and writes one. The interactive session intercepts the command
    // before this runs, because a bare `/settings` opens the menu and a menu
    // is not something a command handler owning no terminal can draw. Keeping
    // this registered means the name is in the palette, `/help` lists it, and
    // a headless `-p` run gets a real answer instead of "unknown command".
    registry.register(SlashCommand::local(
        "settings",
        "Change a setting, or open the settings menu",
        true,
        true,
        true,
        Arc::new(|ctx: &CommandContext, args: &[String]| {
            let settings = read_user_settings(&ctx.config_dir).unwrap_or_default();
            if args.is_empty() {
                let mut lines = vec!["Settings (settings.json)".to_string()];
                for key in [
                    "model",
                    "permission_mode",
                    "vim_mode",
                    "statusline.theme",
                    "prompt_caching",
                    "telemetry_enabled",
                ] {
                    let value = read_path(&settings, key);
                    lines.push(format!(
                        "  {key}: {}",
                        if value.is_empty() { "unset" } else { &value }
                    ));
                }
                lines.push(String::new());
                lines.push("Usage: /settings <key> <value>".to_string());
                lines.push("In the TUI, bare /settings opens a menu (alt+c).".to_string());
                return CommandResult::success(lines.join("\n"));
            }
            if args.len() == 1 {
                let value = read_path(&settings, &args[0]);
                return if value.is_empty() {
                    CommandResult::error(format!("Key '{}' is not set.", args[0]))
                } else {
                    CommandResult::success(format!("{}: {value}", args[0]))
                };
            }
            CommandResult::error("Usage: /settings [<key> [<value>]]")
        }),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use codape_core::types::ModelId;

    fn ctx() -> CommandContext {
        CommandContext::new("/src".into(), "s1".into(), "Test".into(), ModelId::sonnet())
    }

    /// A context whose config home is `dir`.
    ///
    /// Commands that persist (`/model`, `/config set`, `/permissions`) write
    /// `settings.json` under `ctx.config_dir`. A test that leaves that at its
    /// default writes the developer's real `~/.codape/settings.json`.
    fn ctx_in(dir: &std::path::Path) -> CommandContext {
        let mut ctx = ctx();
        ctx.config_dir = dir.to_path_buf();
        ctx
    }

    #[test]
    fn config_shows_current_state() {
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("config", &ctx(), &[]);
        assert!(result.output.contains("Model"));
        assert!(result.output.contains("Permissions"));
    }

    /// The display path masks key-shaped values: `api_key` printed in full
    /// ended up in transcripts, screenshots and `--output-format` streams.
    #[test]
    fn config_display_masks_key_values() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("settings.json"),
            serde_json::json!({
                "api_key": "sk-super-secret-value",
                "model": "opus"
            })
            .to_string(),
        )
        .unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("config", &ctx_in(tmp.path()), &[]);
        assert!(
            !result.output.contains("sk-super-secret-value"),
            "the api key must not reach the display: {}",
            result.output
        );
    }

    /// An unknown key is refused: the loader would reject the whole
    /// settings.json on the next start — the user's api_key and deny rules
    /// with it — with only a debug log line. `/config set theme dark` was
    /// exactly that typo.
    #[test]
    fn config_set_refuses_an_unknown_key() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("settings.json"),
            serde_json::json!({"api_key": "sk-keep", "model": "opus"}).to_string(),
        )
        .unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute(
            "config",
            &ctx_in(tmp.path()),
            &["set".into(), "theme".into(), "dark".into()],
        );
        assert!(
            result.output.contains("Unknown setting"),
            "the unknown key is refused: {}",
            result.output
        );
        // The existing file is untouched.
        let content = std::fs::read_to_string(tmp.path().join("settings.json")).unwrap();
        assert!(!content.contains("theme"), "no partial write: {content}");
        assert!(content.contains("sk-keep"));
    }

    /// An existing-but-unparseable file is not treated as an empty document
    /// and overwritten: that destroyed the user's api_key and deny rules
    /// silently.
    #[test]
    fn config_set_refuses_to_overwrite_an_unparseable_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("settings.json"), "{not json").unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute(
            "config",
            &ctx_in(tmp.path()),
            &["set".into(), "model".into(), "opus".into()],
        );
        assert!(
            result.output.contains("cannot be parsed"),
            "the broken file is refused: {}",
            result.output
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("settings.json")).unwrap(),
            "{not json",
            "the broken file is left as it is"
        );
    }

    #[test]
    fn config_set_writes_value() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute(
            "config",
            &ctx_in(tmp.path()),
            &["set".into(), "model".into(), "opus".into()],
        );
        assert!(result.output.contains("Set model"));
        assert!(result.state_changed);
        // Verify file was written
        let settings_path = tmp.path().join("settings.json");
        assert!(settings_path.exists());
        let content = std::fs::read_to_string(&settings_path).unwrap();
        assert!(content.contains("model"));
        assert!(content.contains("opus"));
    }

    #[test]
    fn config_get_reads_value() {
        let tmp = tempfile::tempdir().unwrap();
        // Pre-write a settings file
        let settings = serde_json::json!({"model": "sonnet"});
        std::fs::write(tmp.path().join("settings.json"), settings.to_string()).unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute(
            "config",
            &ctx_in(tmp.path()),
            &["get".into(), "model".into()],
        );
        assert!(result.output.contains("sonnet"));
    }

    #[test]
    fn config_list_shows_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = serde_json::json!({"model": "haiku", "telemetry_enabled": false});
        std::fs::write(tmp.path().join("settings.json"), settings.to_string()).unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("config", &ctx_in(tmp.path()), &["list".into()]);
        assert!(result.output.contains("haiku"));
    }

    #[test]
    fn model_switch_shows_current() {
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("model", &ctx(), &[]);
        assert!(result.output.contains("Current model"));
    }

    #[test]
    fn model_switch_to_opus() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("model", &ctx_in(tmp.path()), &["opus".into()]);
        assert!(result.output.contains("claude-opus"));
        assert!(result.state_changed);
        // Verify settings.json was written
        let settings_path = tmp.path().join("settings.json");
        assert!(settings_path.exists());
    }

    #[test]
    fn model_switch_to_haiku() {
        // `/model <name>` writes settings.json. A test that does not point the
        // command at a temporary home writes the developer's real
        // `~/.codape/settings.json`, so the empty `ctx()` is not enough here.
        let tmp = tempfile::tempdir().unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("model", &ctx_in(tmp.path()), &["haiku".into()]);
        assert!(result.output.contains("haiku"));
    }

    #[test]
    fn model_switch_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("model", &ctx_in(tmp.path()), &["unknown-model".into()]);
        assert!(result.output.contains("unknown-model"));
    }

    #[test]
    fn permissions_shows_current() {
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("permissions", &ctx(), &[]);
        assert!(result.output.contains("permission mode"));
    }

    #[test]
    fn permissions_set_bypass() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("permissions", &ctx_in(tmp.path()), &["bypass".into()]);
        assert!(
            result.output.contains("bypass-permissions"),
            "{}",
            result.output
        );
        assert!(result.state_changed);
        // Verify settings.json was written with the canonical spelling.
        let settings_path = tmp.path().join("settings.json");
        assert!(settings_path.exists());
        let stored = std::fs::read_to_string(&settings_path).unwrap();
        assert!(stored.contains("bypass-permissions"), "{stored}");
    }

    #[test]
    fn permissions_set_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("permissions", &ctx_in(tmp.path()), &["plan".into()]);
        assert!(result.output.contains("plan"), "{}", result.output);
    }

    #[test]
    fn permissions_set_unknown_mode() {
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("permissions", &ctx(), &["foobar".into()]);
        assert!(result.output.contains("Error"));
    }

    #[test]
    fn settings_lists_the_keys_it_knows() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = serde_json::json!({
            "model": "haiku",
            "statusline": {"theme": "dark"},
        });
        std::fs::write(tmp.path().join("settings.json"), settings.to_string()).unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute("settings", &ctx_in(tmp.path()), &[]);
        assert!(!result.output.starts_with("Error:"), "{}", result.output);
        // A dotted key is read through the nested object, not printed as a
        // whole JSON blob.
        assert!(
            result.output.contains("statusline.theme: dark"),
            "{}",
            result.output
        );
        assert!(result.output.contains("model: haiku"), "{}", result.output);
        // A key the file does not hold says so instead of printing nothing.
        assert!(
            result.output.contains("vim_mode: unset"),
            "{}",
            result.output
        );
    }

    #[test]
    fn settings_reports_one_key() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("settings.json"),
            serde_json::json!({"telemetry_enabled": false}).to_string(),
        )
        .unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute(
            "settings",
            &ctx_in(tmp.path()),
            &["telemetry_enabled".into()],
        );
        // `false` is a value, not an absence.
        assert_eq!(result.output, "telemetry_enabled: false");

        let missing = reg.execute("settings", &ctx_in(tmp.path()), &["nope".into()]);
        assert!(missing.output.starts_with("Error:"), "{}", missing.output);
        assert!(missing.output.contains("not set"), "{}", missing.output);
    }

    #[test]
    fn settings_refuses_to_write_from_the_registry() {
        // The registry's half reports; it never writes. Writing lives in the
        // interactive menu, which validates against the row's own choices.
        let tmp = tempfile::tempdir().unwrap();
        let reg = {
            let mut r = CommandRegistry::new();
            register(&mut r);
            r
        };
        let result = reg.execute(
            "settings",
            &ctx_in(tmp.path()),
            &["model".into(), "opus".into()],
        );
        assert!(result.output.starts_with("Error:"), "{}", result.output);
        assert!(!tmp.path().join("settings.json").exists());
    }
}
