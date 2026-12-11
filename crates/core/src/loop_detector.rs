//! Loop detection for tool call sequences.
//!
//! Detects when the model enters a repetitive pattern of tool calls across
//! turns, which indicates a runaway agent stuck in a loop.
//!
//! ## Detection patterns
//!
//! - **Exact repeat**: The same sequence of tool calls repeats `N` times.
//! - **Alternation**: An A-B-A-B pattern repeats `N` times.
//!
//! Each tool call is fingerprinted by its name + SHA256 of the canonical
//! JSON input, so semantically identical calls with different field ordering
//! produce the same fingerprint.

use crate::types::{ToolCall, ToolResult};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

/// Maximum number of turn fingerprints to retain in history.
const DEFAULT_MAX_HISTORY: usize = 32;

/// Default threshold: how many repetitions before triggering loop detection.
const DEFAULT_REPEAT_THRESHOLD: usize = 3;

/// A fingerprint of a single tool call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolCallFingerprint {
    /// Name of the tool.
    pub tool_name: String,
    /// SHA256 hex digest of the canonical JSON input.
    pub input_hash: String,
}

/// Collapse the variance our own tooling generates before it reaches the
/// fingerprint.
///
/// A `Bash` call that outlives its foreground window is auto-backgrounded
/// (`bash_tool`'s `as_output`), and the recorded result is the receipt:
/// `{"job_id":…,"pid":…,"output_file":…,"note":…}` — fresh ids every time.
/// A stuck poller re-issuing the identical command therefore produces a
/// stream of *different* outputs, and the "same call, changing answer =
/// progress" rule (added for build-log polling) reads the loop as progress
/// forever. That was measured, not imagined: one Terminal-Bench run repeated
/// `sleep 300; cat <job>.out` 740 times at zero intervention.
///
/// Only the exact four-key receipt shape is collapsed, to its `note` — the
/// single field carrying meaning the model could act on. Genuine world
/// variance (a log that grew, a checksum that changed) is not this shape and
/// still breaks the fingerprint exactly as before.
fn normalize_receipt_output(output: &str) -> std::borrow::Cow<'_, str> {
    // Cheap rejects first: receipts are compact JSON from one serializer, and
    // every real-world variance case pays zero parse cost it did not pay before.
    if !output.starts_with("{\"job_id\":") {
        return std::borrow::Cow::Borrowed(output);
    }
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(output)
    else {
        return std::borrow::Cow::Borrowed(output);
    };
    // `pid` serializes as a number, the other three as strings; the shape is
    // exactly these four keys, which is what separates a receipt from a
    // `JobOutput` answer (that one carries state/exit code and must NOT be
    // collapsed — its whole point is the world's answer).
    if map.len() != 4
        || !["job_id", "pid", "output_file", "note"]
            .iter()
            .all(|key| map.contains_key(*key))
    {
        return std::borrow::Cow::Borrowed(output);
    }
    let Some(note) = map["note"].as_str() else {
        return std::borrow::Cow::Borrowed(output);
    };
    std::borrow::Cow::Owned(serde_json::json!({ "backgrounded": note }).to_string())
}

impl ToolCallFingerprint {
    /// Create a fingerprint from a tool call and what it returned.
    ///
    /// A call whose result is missing hashes as if the result were empty: the
    /// point is that two turns with the same calls and different answers are
    /// different, and a missing answer is a difference too — provided the
    /// difference is the world's. Auto-background receipts are collapsed to
    /// their stable `note` before hashing (see `normalize_receipt_output`
    /// above), so our own ids cannot fake progress.
    #[must_use]
    pub fn from_tool_call_and_result(call: &ToolCall, results: &[ToolResult]) -> Self {
        let canonical = canonicalize_json(&call.input);
        let result = results.iter().find(|result| result.tool_call_id == call.id);
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        hasher.update([0]);
        if let Some(result) = result {
            let output = normalize_receipt_output(&result.output);
            hasher.update(output.as_bytes());
            hasher.update([u8::from(result.is_error)]);
        }
        let hash = format!("{:x}", hasher.finalize());
        Self {
            tool_name: call.name.clone(),
            input_hash: hash,
        }
    }

    /// Create a fingerprint from a tool call.
    #[must_use]
    pub fn from_tool_call(call: &ToolCall) -> Self {
        let canonical = canonicalize_json(&call.input);
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        Self {
            tool_name: call.name.clone(),
            input_hash: hash,
        }
    }
}

/// A sequence of tool call fingerprints from a single turn.
pub type TurnFingerprint = Vec<ToolCallFingerprint>;

/// Minimum length of a Bash command for it to count as a measurement script.
/// Long heredoc scripts loop; one-liners legitimately repeat with varied
/// flags (`git diff HEAD~3` vs `HEAD~4`).
const DRIFT_MIN_COMMAND_LEN: usize = 150;

/// Distinct parameter sets of one skeleton before the drift reminder fires.
const DRIFT_THRESHOLD: usize = 8;

/// Recent drift candidates retained. A skeleton has to reach the threshold
/// inside this window to count; older sightings age out.
const DRIFT_MAX_HISTORY: usize = 128;

/// Normalise a Bash command to its shape: numeric literals and quoted
/// strings become placeholders, so two runs of one script over different
/// regions or thresholds hash alike. Identifiers keep their digits
/// (`x0`, `python3`, `phi115` stay themselves).
/// Returns the skeleton text and the standalone numeric literals in order.
/// The numbers are the drift key: re-running one measurement over different
/// regions varies them, while the same script over different *files* keeps
/// the numbers identical (their varying part is an identifier).
fn normalize_literals(text: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut numbers: Vec<String> = Vec::new();
    let mut prev_alnum = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        // A quoted string collapses to a placeholder, whatever it held —
        // unless it is a heredoc delimiter (`<<'EOF'`), which is shell
        // syntax and leaves the heredoc body to be parsed normally.
        let heredoc_marker = (i >= 2 && chars[i - 1] == '<' && chars[i - 2] == '<')
            || (i >= 3 && chars[i - 1] == '-' && chars[i - 2] == '<' && chars[i - 3] == '<');
        if heredoc_marker && (ch == '\'' || ch == '"') {
            // Heredoc delimiter: consume quote, word, closing quote as plain
            // text so the heredoc body parses normally after it.
            out.push(ch);
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && chars[i] == ch {
                out.push(ch);
                i += 1;
            }
            prev_alnum = false;
            continue;
        }
        if (ch == '\'' || ch == '"') && !heredoc_marker {
            let quote = ch;
            i += 1;
            let mut escaped = false;
            while i < chars.len() {
                let current = chars[i];
                i += 1;
                if current == quote && !escaped {
                    break;
                }
                escaped = current == '\\' && !escaped;
                if current != '\\' {
                    escaped = false;
                }
            }
            out.push_str("<s>");
            prev_alnum = false;
            continue;
        }
        // A numeric literal: starts with a digit, or a sign/dot directly in
        // front of a digit, and is not glued to an identifier.
        let starts_number = !prev_alnum
            && (ch.is_ascii_digit()
                || ((ch == '+' || ch == '-' || ch == '.')
                    && chars.get(i + 1).is_some_and(char::is_ascii_digit)));
        if starts_number {
            let start = i;
            let mut prev_char = ch;
            i += 1;
            while i < chars.len() {
                let next = chars[i];
                let exponent = matches!(next, 'e' | 'E')
                    && chars
                        .get(i + 1)
                        .is_some_and(|m| m.is_ascii_digit() || *m == '+' || *m == '-');
                let sign_after_exp = (next == '+' || next == '-') && matches!(prev_char, 'e' | 'E');
                if next.is_ascii_digit() || next == '_' || next == '.' || exponent || sign_after_exp
                {
                    prev_char = next;
                    i += 1;
                } else {
                    break;
                }
            }
            numbers.push(chars[start..i].iter().collect());
            out.push_str("<n>");
            prev_alnum = false;
            continue;
        }
        if ch == ' ' || ch == '\t' || ch == '\r' {
            if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
            prev_alnum = false;
            i += 1;
            continue;
        }
        out.push(ch);
        prev_alnum = ch.is_ascii_alphanumeric() || ch == '_';
        i += 1;
    }
    (out, numbers)
}

/// The skeleton of a Bash command, when it is long enough to be a script
/// rather than an invocation.
fn bash_skeleton(command: &str) -> Option<u64> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    if command.len() < DRIFT_MIN_COMMAND_LEN {
        return None;
    }
    let mut hasher = DefaultHasher::new();
    let (skeleton_text, _) = normalize_literals(command);
    skeleton_text.hash(&mut hasher);
    Some(hasher.finish())
}

/// A fast, non-cryptographic hash for in-memory dedup keys.
fn hash_text(text: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Watches for "same script, drifting parameters" loops.
///
/// The repeat detector's fingerprints cover exact repetition; this covers
/// the softer shape where a measurement script is re-run with different
/// regions, thresholds or seeds and never settles. The result of each run
/// differs, so by the fingerprint rule it is all progress — the loop shows
/// only in the shape of the commands themselves.
#[derive(Debug, Clone, Default)]
struct DriftTracker {
    /// Recent `(skeleton, literal-set)` hashes, oldest first.
    recent: VecDeque<(u64, u64)>,
    /// Skeletons already warned about; each fires at most once per session.
    warned: Vec<u64>,
}

impl DriftTracker {
    const fn new() -> Self {
        Self {
            recent: VecDeque::new(),
            warned: Vec::new(),
        }
    }

    /// Record one Bash command. Returns the count of distinct literal sets
    /// seen for its skeleton inside the window.
    fn record(&mut self, skeleton: u64, literal: u64) -> usize {
        self.recent.push_back((skeleton, literal));
        while self.recent.len() > DRIFT_MAX_HISTORY {
            self.recent.pop_front();
        }
        self.recent
            .iter()
            .filter(|(skel, lit)| *skel == skeleton && *lit != literal)
            .map(|(_, lit)| *lit)
            .collect::<std::collections::HashSet<u64>>()
            .len()
            + 1
    }

    fn clear(&mut self) {
        self.recent.clear();
        self.warned.clear();
    }
}

/// Detects repetitive tool call patterns across conversation turns.
#[derive(Debug, Clone)]
pub struct LoopDetector {
    /// History of tool call fingerprints per turn (oldest first).
    history: VecDeque<TurnFingerprint>,
    /// Maximum number of turns to retain.
    max_history: usize,
    /// How many repetitions before a loop is declared.
    repeat_threshold: usize,
    /// "Same script, drifting parameters" tracking for Bash calls.
    drift: DriftTracker,
}

/// Result of checking for loops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopDetection {
    /// No loop detected.
    Ok,
    /// A loop was detected.
    LoopDetected {
        /// Period of the repeating pattern (1 = exact repeat, 2 = A-B, etc.).
        period: usize,
        /// How many times the pattern repeated.
        repetitions: usize,
        /// Human-readable description.
        description: String,
    },
}

impl LoopDetector {
    /// Create a new loop detector with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            history: VecDeque::with_capacity(DEFAULT_MAX_HISTORY),
            max_history: DEFAULT_MAX_HISTORY,
            repeat_threshold: DEFAULT_REPEAT_THRESHOLD,
            drift: DriftTracker::new(),
        }
    }

    /// Create with custom thresholds.
    #[must_use]
    pub const fn with_thresholds(max_history: usize, repeat_threshold: usize) -> Self {
        Self {
            history: VecDeque::new(),
            max_history,
            repeat_threshold,
            drift: DriftTracker::new(),
        }
    }

    /// Record the tool calls from a completed turn.
    ///
    /// The fingerprint covers the calls only. The engine uses
    /// [`Self::record_turn_with_results`], which also covers what the calls
    /// returned; this form is for callers that have no results to show.
    pub fn record_turn(&mut self, calls: &[ToolCall]) {
        self.record_drift_candidates(calls);
        let fingerprint: TurnFingerprint = calls
            .iter()
            .map(ToolCallFingerprint::from_tool_call)
            .collect();
        self.push(fingerprint);
    }

    /// Record a completed turn together with what its calls returned.
    ///
    /// A repeated call whose output changed is progress, not a loop: polling
    /// a build every eight minutes repeats one `Bash` call three times with
    /// three different answers. Folding the result into the call's fingerprint
    /// keeps that out of the detector while leaving a loop — the same call
    /// returning the same thing — exactly as it was. Answers that vary only
    /// because our own tooling stamped them (auto-background receipts) are
    /// normalized first, so the rule applies to the world's variance, not
    /// ours.
    pub fn record_turn_with_results(&mut self, calls: &[ToolCall], results: &[ToolResult]) {
        self.record_drift_candidates(calls);
        let fingerprint: TurnFingerprint = calls
            .iter()
            .map(|call| ToolCallFingerprint::from_tool_call_and_result(call, results))
            .collect();
        self.push(fingerprint);
    }

    /// Feed Bash commands into the drift tracker.
    ///
    /// Only long scripts count: a heredoc measurement re-run with different
    /// regions or thresholds is the loop this watches, not invocations that
    /// legitimately vary their flags.
    fn record_drift_candidates(&mut self, calls: &[ToolCall]) {
        for call in calls {
            if call.name != "Bash" {
                continue;
            }
            let Some(command) = call.input.get("command").and_then(|c| c.as_str()) else {
                continue;
            };
            let Some(skeleton) = bash_skeleton(command) else {
                continue;
            };
            let (_, numbers) = normalize_literals(command);
            self.drift.record(skeleton, hash_text(&numbers.join(",")));
        }
    }

    /// Take the pending drift warning, if a skeleton has drifted past the
    /// threshold since the last take.
    ///
    /// Each skeleton warns at most once per session. The message names the
    /// count the model has already burned so the reminder is a fact, not an
    /// opinion.
    pub fn take_drift_warning(&mut self) -> Option<String> {
        let (skeleton, distinct) = {
            let mut counts: std::collections::HashMap<u64, std::collections::HashSet<u64>> =
                std::collections::HashMap::new();
            for (skel, lit) in &self.drift.recent {
                counts.entry(*skel).or_default().insert(*lit);
            }
            counts
                .into_iter()
                .filter(|(skel, lits)| {
                    lits.len() >= DRIFT_THRESHOLD && !self.drift.warned.contains(skel)
                })
                .map(|(skel, lits)| (skel, lits.len()))
                .max_by_key(|(_, len)| *len)?
        };
        self.drift.warned.push(skeleton);
        Some(format!(
            "You have run the same analysis script with {distinct} different parameter sets so \
             far, without settling on an answer. Record the best values you already have and \
             move forward — do not measure the same thing again."
        ))
    }

    fn push(&mut self, fingerprint: TurnFingerprint) {
        self.history.push_back(fingerprint);
        while self.history.len() > self.max_history {
            self.history.pop_front();
        }
    }

    /// Record an empty turn (no tool calls).
    pub fn record_empty_turn(&mut self) {
        self.push(Vec::new());
    }

    /// Check whether the history contains a loop pattern.
    ///
    /// Checks for exact repeats (period 1) up to alternating patterns
    /// (period up to `max_period`).
    #[must_use]
    pub fn check(&self) -> LoopDetection {
        if self.history.len() < self.repeat_threshold {
            return LoopDetection::Ok;
        }

        let max_period = (self.history.len() / self.repeat_threshold).min(4);

        for period in 1..=max_period {
            if let Some(detection) = self.check_period(period) {
                return detection;
            }
        }

        LoopDetection::Ok
    }

    fn check_period(&self, period: usize) -> Option<LoopDetection> {
        let history: Vec<&TurnFingerprint> = self.history.iter().collect();
        if history.len() < period * self.repeat_threshold {
            return None;
        }

        // Check the most recent `period * repeat_threshold` turns
        let start = history.len() - period * self.repeat_threshold;
        let window = &history[start..];

        // A turn with no tool calls is not a repeated tool loop, even if three
        // of them in a row look identical to a fingerprint. They still stay in
        // the history: an empty turn between two tool turns breaks the run
        // rather than being invisible to it.
        if window.iter().any(|fingerprint| fingerprint.is_empty()) {
            return None;
        }

        // Verify that each chunk of `period` turns matches the first chunk
        let first_chunk = &window[0..period];
        for i in 1..self.repeat_threshold {
            let chunk = &window[i * period..(i + 1) * period];
            if !chunks_equal(first_chunk, chunk) {
                return None;
            }
        }

        let description = if period == 1 {
            format!(
                "Exact repeat detected: same tool sequence repeated {} times",
                self.repeat_threshold
            )
        } else {
            format!(
                "Alternating loop detected: pattern of period {} repeated {} times",
                period, self.repeat_threshold
            )
        };

        Some(LoopDetection::LoopDetected {
            period,
            repetitions: self.repeat_threshold,
            description,
        })
    }

    /// Number of turns recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.history.len()
    }

    /// Whether no turns have been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.history.is_empty()
    }

    /// Clear the history.
    pub fn clear(&mut self) {
        self.history.clear();
        self.drift.clear();
    }
}

impl Default for LoopDetector {
    fn default() -> Self {
        Self::new()
    }
}

fn chunks_equal(a: &[&TurnFingerprint], b: &[&TurnFingerprint]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| x == y)
}

/// Canonicalize a JSON value by sorting object keys recursively.
///
/// This ensures that `{"b":1,"a":2}` and `{"a":2,"b":1}` produce
/// the same fingerprint.
fn canonicalize_json(value: &serde_json::Value) -> String {
    let canonical = canonicalize_value(value.clone());
    canonical.to_string()
}

fn canonicalize_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let canonicalized: serde_json::Map<String, serde_json::Value> = entries
                .into_iter()
                .map(|(k, v)| (k, canonicalize_value(v)))
                .collect();
            serde_json::Value::Object(canonicalized)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(canonicalize_value).collect())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_call(name: &str, input: serde_json::Value) -> ToolCall {
        ToolCall {
            id: format!("tc_{name}"),
            name: name.into(),
            input,
        }
    }

    #[test]
    fn fingerprint_same_for_reordered_json() {
        let call1 = make_call("read", serde_json::json!({"path": "/tmp", "limit": 10}));
        let call2 = make_call("read", serde_json::json!({"limit": 10, "path": "/tmp"}));
        let fp1 = ToolCallFingerprint::from_tool_call(&call1);
        let fp2 = ToolCallFingerprint::from_tool_call(&call2);
        assert_eq!(fp1.input_hash, fp2.input_hash);
    }

    #[test]
    fn fingerprint_differs_for_different_inputs() {
        let call1 = make_call("read", serde_json::json!({"path": "/tmp"}));
        let call2 = make_call("read", serde_json::json!({"path": "/etc"}));
        let fp1 = ToolCallFingerprint::from_tool_call(&call1);
        let fp2 = ToolCallFingerprint::from_tool_call(&call2);
        assert_ne!(fp1.input_hash, fp2.input_hash);
    }

    fn receipt(id: &str, pid: u32, note: &str) -> String {
        format!(
            "{{\"job_id\":\"{id}\",\"pid\":{pid},\"output_file\":\"/app/.codape/jobs/{id}.out\",\"note\":\"{note}\"}}"
        )
    }

    /// The graded failure this exists for: a stuck poller re-issuing one
    /// command, each answer an auto-background receipt with fresh ids, must
    /// fingerprint identically — 740 laps measured before this normalization.
    #[test]
    fn auto_background_receipts_collapse_across_fresh_ids() {
        let call = make_call(
            "bash",
            serde_json::json!({"command": "sleep 300; cat /app/.codape/jobs/j.out; ls -la /app/work"}),
        );
        let results = [
            ToolResult {
                tool_call_id: call.id.clone(),
                output: receipt(
                    "shell-1796960822237-60-82",
                    412,
                    "command running in background",
                ),
                is_error: false,
                images: Vec::new(),
            },
            ToolResult {
                tool_call_id: call.id.clone(),
                output: receipt(
                    "shell-1796968630723-60-2035",
                    12172,
                    "command running in background",
                ),
                is_error: false,
                images: Vec::new(),
            },
        ];
        let fp_a = ToolCallFingerprint::from_tool_call_and_result(
            &call,
            std::slice::from_ref(&results[0]),
        );
        let fp_b = ToolCallFingerprint::from_tool_call_and_result(
            &call,
            std::slice::from_ref(&results[1]),
        );
        assert_eq!(fp_a.input_hash, fp_b.input_hash);
    }

    /// The collapse is a receipt-shape rule, not a general "any output that
    /// mentions job_id" rule: a `JobOutput` answer (more keys) or a log that
    /// genuinely changed must still fingerprint apart, or build-polling
    /// regresses into a false loop.
    #[test]
    fn receipts_do_not_swallow_world_variance() {
        let call = make_call(
            "bash",
            serde_json::json!({"command": "tail -n 5 build.log"}),
        );
        let results = [
            ToolResult {
                tool_call_id: call.id.clone(),
                output: "Compiling a\nCompiling b".into(),
                is_error: false,
                images: Vec::new(),
            },
            ToolResult {
                tool_call_id: call.id.clone(),
                output: "Compiling b\nFinished".into(),
                is_error: false,
                images: Vec::new(),
            },
            // Same volatile ids, but a 5-key shape: NOT a receipt.
            ToolResult {
                tool_call_id: call.id.clone(),
                output: "{\"job_id\":\"j\",\"pid\":1,\"output_file\":\"o\",\"note\":\"n\",\"state\":\"done\"}".into(),
                is_error: false,
                images: Vec::new(),
            },
        ];
        let hashes: Vec<String> = results
            .iter()
            .map(|r| {
                ToolCallFingerprint::from_tool_call_and_result(&call, std::slice::from_ref(r))
                    .input_hash
            })
            .collect();
        assert_ne!(
            hashes[0], hashes[1],
            "genuinely different logs stay different"
        );
        assert_ne!(hashes[0], hashes[2]);
        assert_ne!(hashes[1], hashes[2]);
    }

    /// The `note` is the one receipt field with meaning; two different notes
    /// are different observations.
    #[test]
    fn receipt_notes_still_distinguish() {
        let call = make_call("bash", serde_json::json!({"command": "x"}));
        let a = ToolResult {
            tool_call_id: call.id.clone(),
            output: receipt("j1", 1, "command running in background"),
            is_error: false,
            images: Vec::new(),
        };
        let b = ToolResult {
            tool_call_id: call.id.clone(),
            output: receipt("j2", 2, "job finished"),
            is_error: false,
            images: Vec::new(),
        };
        assert_ne!(
            ToolCallFingerprint::from_tool_call_and_result(&call, &[a]).input_hash,
            ToolCallFingerprint::from_tool_call_and_result(&call, &[b]).input_hash,
        );
    }

    /// End-to-end through the detector: the sound-change shape — one command,
    /// receipts forever — reaches the threshold instead of running unbounded.
    #[test]
    fn detector_fires_on_receipt_only_polling() {
        let mut detector = LoopDetector::with_thresholds(10, 3);
        let call = make_call(
            "bash",
            serde_json::json!({"command": "sleep 300; cat /app/.codape/jobs/j.out"}),
        );
        for i in 0..3 {
            let result = ToolResult {
                tool_call_id: call.id.clone(),
                output: receipt(
                    &format!("shell-{i}"),
                    100 + i,
                    "command running in background",
                ),
                is_error: false,
                images: Vec::new(),
            };
            detector.record_turn_with_results(std::slice::from_ref(&call), &[result]);
        }
        assert!(matches!(
            detector.check(),
            LoopDetection::LoopDetected {
                period: 1,
                repetitions: 3,
                ..
            }
        ));
    }

    #[test]
    fn detects_exact_repeat() {
        let mut detector = LoopDetector::with_thresholds(10, 3);
        let calls = vec![make_call("read", serde_json::json!({"path": "/tmp"}))];

        detector.record_turn(&calls);
        detector.record_turn(&calls);
        assert!(matches!(detector.check(), LoopDetection::Ok));

        detector.record_turn(&calls);
        assert!(
            matches!(
                detector.check(),
                LoopDetection::LoopDetected {
                    period: 1,
                    repetitions: 3,
                    ..
                }
            ),
            "expected loop detected, got {:?}",
            detector.check()
        );
    }

    #[test]
    fn detects_alternation() {
        let mut detector = LoopDetector::with_thresholds(10, 3);
        let calls_a = vec![make_call("read", serde_json::json!({"path": "/tmp"}))];
        let calls_b = vec![make_call(
            "write",
            serde_json::json!({"path": "/tmp", "content": "x"}),
        )];

        detector.record_turn(&calls_a);
        detector.record_turn(&calls_b);
        detector.record_turn(&calls_a);
        detector.record_turn(&calls_b);
        assert!(matches!(detector.check(), LoopDetection::Ok));

        detector.record_turn(&calls_a);
        detector.record_turn(&calls_b);
        assert!(
            matches!(
                detector.check(),
                LoopDetection::LoopDetected {
                    period: 2,
                    repetitions: 3,
                    ..
                }
            ),
            "expected alternation loop, got {:?}",
            detector.check()
        );
    }

    /// Polling a build repeats one call three times and gets three different
    /// answers; that is progress, not a loop. Real sessions do this.
    #[test]
    fn the_same_call_with_changing_results_is_not_a_loop() {
        let call = make_call(
            "Bash",
            serde_json::json!({"command": "gh run view --json status"}),
        );
        let mut detector = LoopDetector::new();
        for status in ["queued", "in_progress", "in_progress", "completed"] {
            let result = ToolResult::text(&call.id, status);
            detector.record_turn_with_results(std::slice::from_ref(&call), &[result]);
            assert_eq!(detector.check(), LoopDetection::Ok);
        }
    }

    /// The same call returning the same answer is the loop this exists to catch.
    #[test]
    fn the_same_call_with_the_same_result_is_still_a_loop() {
        let call = make_call("Bash", serde_json::json!({"command": "cargo build"}));
        let mut detector = LoopDetector::new();
        for _ in 0..3 {
            let result = ToolResult::text(&call.id, "error: cannot find crate");
            detector.record_turn_with_results(std::slice::from_ref(&call), &[result]);
        }
        assert!(matches!(
            detector.check(),
            LoopDetection::LoopDetected { .. }
        ));
    }

    /// A missing result is a difference too: two turns that look identical
    /// cannot be compared on their answers.
    #[test]
    fn a_turn_without_results_does_not_match_one_with_them() {
        let call = make_call("Read", serde_json::json!({"file_path": "a"}));
        let mut detector = LoopDetector::new();
        detector.record_turn_with_results(std::slice::from_ref(&call), &[]);
        detector.record_turn_with_results(
            std::slice::from_ref(&call),
            &[ToolResult::text(&call.id, "content")],
        );
        detector.record_turn_with_results(std::slice::from_ref(&call), &[]);
        assert_eq!(detector.check(), LoopDetection::Ok);
    }

    #[test]
    fn no_loop_for_diverse_calls() {
        let mut detector = LoopDetector::with_thresholds(10, 3);
        detector.record_turn(&[make_call("read", serde_json::json!({"path": "/a"}))]);
        detector.record_turn(&[make_call("read", serde_json::json!({"path": "/b"}))]);
        detector.record_turn(&[make_call("read", serde_json::json!({"path": "/c"}))]);
        assert!(matches!(detector.check(), LoopDetection::Ok));
    }

    /// Text-only turns are answers, not a repeated tool loop. Three of them
    /// used to end an ordinary conversation with `LoopDetected`.
    #[test]
    fn empty_turns_never_count_as_a_loop() {
        let mut detector = LoopDetector::new();
        for _ in 0..5 {
            detector.record_empty_turn();
        }
        assert_eq!(detector.check(), LoopDetection::Ok);
    }

    /// An empty turn between repeats still breaks the run: `A, A, empty, A`
    /// must not match `A, A, A`.
    #[test]
    fn an_empty_turn_breaks_a_repeating_tool_sequence() {
        let call = make_call("read", serde_json::json!({"path": "/tmp"}));
        let mut detector = LoopDetector::with_thresholds(10, 3);
        detector.record_turn(std::slice::from_ref(&call));
        detector.record_turn(std::slice::from_ref(&call));
        detector.record_empty_turn();
        detector.record_turn(std::slice::from_ref(&call));
        assert_eq!(detector.check(), LoopDetection::Ok);
    }

    #[test]
    fn empty_turns_reset_pattern() {
        let mut detector = LoopDetector::with_thresholds(10, 3);
        let calls = vec![make_call("read", serde_json::json!({"path": "/tmp"}))];

        detector.record_turn(&calls);
        detector.record_turn(&calls);
        detector.record_empty_turn(); // breaks the pattern
        detector.record_turn(&calls);
        assert!(matches!(detector.check(), LoopDetection::Ok));
    }

    fn script(region: &str, threshold: u32) -> String {
        format!(
            "cd /tmp && python3 - <<'EOF'\nfrom PIL import Image\nimport numpy as np\n\
             im = np.array(Image.open('/app/e0fe7718e6.png').convert('L')).astype(float)\n\
             a = 255 - im\nx0, x1, y0, y1 = {region}\nsub = a[y0:y1, x0:x1]\n\
             mask = sub > {threshold}\nprint(mask.sum())\nEOF"
        )
    }

    #[test]
    fn normalization_keeps_identifier_digits() {
        let (normalized, _) = normalize_literals("python3 x0 phi115 'L' 230 0.5 1_000 2.5e-3 -4");
        assert!(normalized.contains("python3"), "{normalized}");
        assert!(normalized.contains("x0"), "{normalized}");
        assert!(normalized.contains("phi115"), "{normalized}");
        assert!(normalized.contains("<s>"), "{normalized}");
        assert!(!normalized.contains("230"), "{normalized}");
        assert!(!normalized.contains("0.5"), "{normalized}");
        assert!(!normalized.contains("1_000"), "{normalized}");
        assert!(!normalized.contains("2.5e-3"), "{normalized}");
    }

    #[test]
    fn two_regions_of_one_script_share_a_skeleton() {
        assert_eq!(
            bash_skeleton(&script("230, 700, 455, 880", 110)),
            bash_skeleton(&script("100, 400, 20, 300", 96)),
            "regions and thresholds must not change the skeleton"
        );
    }

    #[test]
    fn drift_warning_fires_after_eight_distinct_parameter_sets() {
        let mut detector = LoopDetector::new();
        let regions = [
            "1, 2, 3, 4",
            "5, 6, 7, 8",
            "9, 10, 11, 12",
            "13, 14, 15, 16",
            "17, 18, 19, 20",
            "21, 22, 23, 24",
            "25, 26, 27, 28",
        ];
        for (index, region) in regions.iter().enumerate() {
            let call = make_call(
                "Bash",
                serde_json::json!({"command": script(region, 100 + index as u32)}),
            );
            detector.record_turn(std::slice::from_ref(&call));
            assert_eq!(
                detector.take_drift_warning(),
                None,
                "fired early at {index}"
            );
        }
        let call = make_call(
            "Bash",
            serde_json::json!({"command": script("29, 30, 31, 32", 96)}),
        );
        detector.record_turn(std::slice::from_ref(&call));
        let warning = detector.take_drift_warning().expect("eighth set warns");
        assert!(warning.contains("8 different parameter sets"), "{warning}");
        assert_eq!(detector.take_drift_warning(), None, "warns at most once");
    }

    #[test]
    fn short_commands_do_not_drift() {
        let mut detector = LoopDetector::new();
        for index in 0..12 {
            let call = make_call(
                "Bash",
                serde_json::json!({"command": format!("git diff HEAD~{index}")}),
            );
            detector.record_turn(std::slice::from_ref(&call));
        }
        assert_eq!(detector.take_drift_warning(), None);
    }

    #[test]
    fn freecad_style_pixel_scripts_drift_together() {
        // Modelled on the trial that burned 30 runs of one measurement:
        // a heredoc PIL analysis whose only variation is the crop region
        // and the threshold.
        fn pixel(region: &str, threshold: u32) -> String {
            format!(
                "cd /tmp && python3 - <<'EOF'\nfrom PIL import Image\nimport numpy as np, math\n\
                 im = np.array(Image.open('/app/e0fe7718e6.png').convert('L')).astype(float)\n\
                 a = 255 - im\nx0, x1, y0, y1 = {region}\nsub = a[y0:y1, x0:x1]\n\
                 mask = sub > {threshold}\nH, W = mask.shape\nruns = []\n\
                 for y in range(H):\n    x = 0\n    while x < W:\n        if mask[y, x]:\n\
                 s = x\n            while x < W and mask[y, x]:\n                x += 1\n\
                 if x - s >= 4:\n                runs.append((s, y, x))\n        x += 1\n\
                 print(len(runs))\nEOF"
            )
        }
        let mut detector = LoopDetector::new();
        let mut warned = false;
        for index in 0u32..8 {
            let command = pixel(
                &format!(
                    "{a}, {b}, {c}, {d}",
                    a = 100 + index * 37,
                    b = 300 + index * 29,
                    c = 20 + index * 41,
                    d = 400 + index * 31
                ),
                96 + index,
            );
            let call = make_call("Bash", serde_json::json!({"command": command}));
            detector.record_turn(std::slice::from_ref(&call));
            warned = warned || detector.take_drift_warning().is_some();
        }
        assert!(warned, "eight drifting regions must trigger the reminder");
    }

    #[test]
    fn distinct_scripts_do_not_drift() {
        let mut detector = LoopDetector::new();
        for index in 0..12 {
            // Genuinely different work each time, not one skeleton drifting.
            let command = format!(
                "cd /tmp && python3 - <<'EOF'\nimport json, hashlib, pathlib\n\
                 payload = pathlib.Path('/var/log/item{index}.json')\n\
                 digest = hashlib.sha256(payload.read_bytes()).hexdigest()\n\
                 print(json.dumps({{'file': payload.name, 'sha256': digest}}))\nEOF"
            );
            let call = make_call("Bash", serde_json::json!({"command": command}));
            detector.record_turn(std::slice::from_ref(&call));
        }
        assert_eq!(detector.take_drift_warning(), None);
    }

    #[test]
    fn respects_max_history() {
        let mut detector = LoopDetector::with_thresholds(4, 3);
        let calls = vec![make_call("read", serde_json::json!({"path": "/tmp"}))];

        detector.record_turn(&calls);
        detector.record_turn(&calls);
        detector.record_turn(&calls);
        assert!(matches!(
            detector.check(),
            LoopDetection::LoopDetected { .. }
        ));

        // Add enough diverse turns to push the loop out of history
        detector.record_turn(&[make_call("write", serde_json::json!({"path": "/tmp"}))]);
        detector.record_turn(&[make_call("write", serde_json::json!({"path": "/tmp"}))]);
        assert!(matches!(detector.check(), LoopDetection::Ok));
    }
}
