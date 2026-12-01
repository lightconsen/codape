#![no_main]

use codape_telemetry::Scrubber;
use libfuzzer_sys::fuzz_target;
use std::str;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = str::from_utf8(data) else {
        return;
    };
    let scrubber = Scrubber::new();
    // The scrubber runs on every outbound telemetry event, so hostile text —
    // surrogate neighbours, IBAN lookalikes, key-shaped garbage — must never
    // panic it, and the same input must scrub the same way (its output goes
    // into redaction decisions, not just prose).
    let first = scrubber.scrub(text);
    let second = scrubber.scrub(text);
    assert_eq!(first, second);

    let mut value = serde_json::json!({ "model": text, "note": text });
    scrubber.scrub_json(&mut value);
});
