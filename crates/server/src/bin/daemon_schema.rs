//! Prints the committed daemon WebSocket schema. The CI guard diffing its
//! output against `schemas/daemon-ws-v1.json` is what turns "the wire changed
//! but the contract did not" into a failed check instead of a stale document.

fn main() {
    let schema = codape_server::daemon_schema();
    println!(
        "{}",
        serde_json::to_string_pretty(&schema).expect("a schema is serializable")
    );
}
