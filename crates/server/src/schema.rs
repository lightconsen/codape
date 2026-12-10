//! The daemon WebSocket protocol's machine-readable contract.
//!
//! `schemas/daemon-ws-v1.json` is generated from [`daemon_schema`] and never
//! hand-edited, exactly like the stream-json schema it mirrors (see
//! `docs/agent-protocol.md`): a unit test compares the committed file byte for
//! byte, and CI regenerates it through the `codape-daemon-schema` binary.
//!
//! The file covers the four shapes one connection carries — the auth frame, a
//! request, a response, an event — as a `oneOf`. The connection's *order* (auth
//! first, then requests; events anytime) is a protocol rule the schema cannot
//! state, and is documented in `docs/server-protocol.md` instead.

use crate::session::{WsAuth, WsEvent, WsRequest, WsResponse};

/// The four frames of a daemon connection, as the schema's root.
///
/// Exists only to be described: no code sends this type, because a daemon
/// connection is not one value of this union — it is a stream of them.
/// `untagged` is what puts the four under one root `anyOf` while keeping each
/// shape's own tag field (`type` on a request, `event` on an event) intact.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[serde(untagged)]
// The variants are never constructed on purpose: only their descriptions are
// read, and a constructor here would be a frame no connection ever carries.
#[allow(dead_code, missing_docs)]
enum DaemonWire {
    Auth(WsAuth),
    Request(WsRequest),
    Response(WsResponse),
    Event(WsEvent),
}

/// The daemon wire contract as a JSON Schema (2020-12) document.
///
/// Normalized to sorted keys through [`codape_events::normalize_schema`]:
/// `serde_json`'s map is insertion-ordered whenever any crate in the build
/// graph enables its `preserve_order` feature, which a workspace build sees and
/// a single-crate build does not. Without the normalization the same code would
/// print two different byte streams depending on which packages `cargo`
/// happened to unify features across — a false schema drift on CI.
#[must_use]
pub fn daemon_schema() -> serde_json::Value {
    let schema = schemars::schema_for!(DaemonWire);
    codape_events::normalize_schema(
        serde_json::to_value(&schema).expect("a schema is serializable"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contract names every frame kind a client can send and the server
    /// can answer with, so a missing variant is a failed check rather than a
    /// host that guesses.
    #[test]
    fn the_schema_names_the_frame_kinds() {
        let schema = daemon_schema();
        let defs = schema
            .get("$defs")
            .and_then(|d| d.as_object())
            .expect("the schema has definitions");
        for name in [
            "WsAuth",
            "WsRequest",
            "WsResponse",
            "WsEvent",
            "SessionInfo",
            "ResumableSession",
        ] {
            assert!(defs.contains_key(name), "missing {name} in the schema");
        }
        // An internally tagged enum inlines as a `oneOf` of branch objects, each
        // carrying its tag as a `const`-valued `type` property — that set is the
        // vocabulary a client may send and a server may answer with.
        let tags = |path: &str| -> Vec<&str> {
            defs[path]["oneOf"]
                .as_array()
                .expect("a tagged enum inlines as oneOf")
                .iter()
                .filter_map(|branch| {
                    branch
                        .get("properties")?
                        .get("type")?
                        .get("const")?
                        .as_str()
                })
                .collect()
        };
        for kind in [
            "query",
            "list_sessions",
            "resume_session",
            "mod_activate",
            "interrupt",
        ] {
            assert!(tags("WsRequest").contains(&kind), "missing {kind} request");
        }
        for kind in [
            "session_list",
            "session_resumed",
            "elicitation_request",
            "mod_ui",
            "mod_panel",
            "mod_recorded",
            "query_ok",
        ] {
            assert!(
                tags("WsResponse").contains(&kind),
                "missing {kind} response"
            );
        }
    }

    /// The committed schema is the contract hosts parse; this is the same
    /// guard `scripts/check-protocol-schema.py` runs in CI, at the byte level.
    #[test]
    fn the_committed_schema_matches_the_code() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/server has a parent")
            .parent()
            .expect("workspace root")
            .join("schemas")
            .join("daemon-ws-v1.json");
        let committed = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} is not readable: {error}", path.display()));
        let generated = serde_json::to_string_pretty(&daemon_schema()).unwrap() + "\n";
        assert_eq!(
            committed, generated,
            "the committed schema drifted; regenerate it with \
             cargo run -p codape-server --bin codape-daemon-schema > schemas/daemon-ws-v1.json"
        );
    }

    /// The daemon's contract is served to hosts written in other languages, and a
    /// `format` outside JSON Schema's vocabulary — which is what `u64` and
    /// `NonZeroU32` used to emit — makes a strict validator refuse the document.
    #[test]
    fn the_emitted_daemon_schema_holds_no_invented_formats() {
        assert_eq!(
            codape_events::unknown_formats(&daemon_schema()),
            Vec::<String>::new(),
            "the shipped contract must validate, not merely parse",
        );
    }
}
