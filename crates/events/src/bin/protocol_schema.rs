//! Prints the committed protocol schema. The CI guard diffing its output
//! against `schemas/protocol-v1.json` is what turns "the schema drifted" into
//! a failed check instead of a stale document.

fn main() {
    let schema = codape_events::protocol_schema();
    println!(
        "{}",
        serde_json::to_string_pretty(&schema).expect("a schema is serializable")
    );
}
