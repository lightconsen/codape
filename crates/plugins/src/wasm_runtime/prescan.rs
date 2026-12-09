//! Reading a module's imports before compiling it.

use super::{PLUGIN_MAX_WAT_BYTES, PrescanLimits};

/// Linearly scan `bytes` and reject a module that asks the compiler for too
/// much work, before any compiler sees it.
///
/// The scan enforces four independent limits:
/// - the code section's byte length;
/// - the number of declared functions;
/// - the total number of operators across every function body;
/// - the deepest `block`/`loop`/`if` nesting.
///
/// It also translates WAT input to the binary format first, so the text form
/// cannot bypass the limits that the binary form is subject to. On success it
/// returns the exact bytes that were scanned (an owned copy for WAT input), so
/// the caller compiles the same bytes the scan approved.
///
/// This is a work bound, not a correctness check: it deliberately does not
/// run wasmparser's validator. wasmtime still validates the module.
#[cfg(feature = "wasm-runtime")]
pub(super) fn prescan_module<'a>(
    name: &str,
    bytes: &'a [u8],
    limits: PrescanLimits,
) -> Result<std::borrow::Cow<'a, [u8]>, String> {
    let binary = if bytes.starts_with(b"\0asm") {
        std::borrow::Cow::Borrowed(bytes)
    } else {
        if bytes.len() > PLUGIN_MAX_WAT_BYTES {
            return Err(format!(
                "WASM module '{name}' is not a binary module and its {} byte text form \
                 exceeds the {PLUGIN_MAX_WAT_BYTES} byte plugin limit (PLUGIN_MAX_WAT_BYTES)",
                bytes.len()
            ));
        }
        wat::parse_bytes(bytes)
            .map_err(|e| format!("failed to parse WASM text module '{name}': {e}"))?
    };

    let mut function_count = 0usize;
    let mut operator_count = 0usize;
    let mut code_section_bytes = 0usize;

    for payload in wasmparser::Parser::new(0).parse_all(&binary) {
        let payload =
            payload.map_err(|e| format!("failed to pre-scan WASM module '{name}': {e}"))?;
        match payload {
            wasmparser::Payload::FunctionSection(reader) => {
                function_count = function_count.max(reader.count() as usize);
                if function_count > limits.max_functions {
                    return Err(format!(
                        "WASM module '{name}' declares {function_count} functions, which exceeds \
                         the {} function plugin limit (PLUGIN_MAX_FUNCTIONS)",
                        limits.max_functions
                    ));
                }
            }
            wasmparser::Payload::CodeSectionStart { count, range, .. } => {
                // The function section normally precedes the code section; the
                // code section's own count is a second, independent view.
                function_count = function_count.max(count as usize);
                if function_count > limits.max_functions {
                    return Err(format!(
                        "WASM module '{name}' declares {function_count} functions, which exceeds \
                         the {} function plugin limit (PLUGIN_MAX_FUNCTIONS)",
                        limits.max_functions
                    ));
                }
                code_section_bytes = code_section_bytes.max(range.end.saturating_sub(range.start));
                if code_section_bytes > limits.max_code_section_bytes {
                    return Err(format!(
                        "WASM module '{name}' has a {code_section_bytes} byte code section, which \
                         exceeds the {} byte plugin limit (PLUGIN_MAX_CODE_SECTION_BYTES)",
                        limits.max_code_section_bytes
                    ));
                }
            }
            wasmparser::Payload::CodeSectionEntry(body) => {
                let mut reader = body
                    .get_operators_reader()
                    .map_err(|e| format!("failed to pre-scan WASM module '{name}': {e}"))?;
                let mut depth = 0usize;
                while !reader.eof() {
                    let operator = reader
                        .read()
                        .map_err(|e| format!("failed to pre-scan WASM module '{name}': {e}"))?;
                    operator_count += 1;
                    if operator_count > limits.max_operators {
                        return Err(format!(
                            "WASM module '{name}' contains more than {} operators, which exceeds \
                             the operator plugin limit (PLUGIN_MAX_OPERATORS)",
                            limits.max_operators
                        ));
                    }
                    match operator {
                        wasmparser::Operator::Block { .. }
                        | wasmparser::Operator::Loop { .. }
                        | wasmparser::Operator::If { .. } => {
                            depth += 1;
                            if depth > limits.max_nesting_depth {
                                return Err(format!(
                                    "WASM module '{name}' nests block/loop/if {depth} levels deep, \
                                     which exceeds the {} level plugin limit \
                                     (PLUGIN_MAX_NESTING_DEPTH)",
                                    limits.max_nesting_depth
                                ));
                            }
                        }
                        // `else` stays in the same frame; `end` closes one.
                        wasmparser::Operator::End => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Ok(binary)
}
