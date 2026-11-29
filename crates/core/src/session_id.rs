//! Validation for identifiers that become path fragments.
//!
//! The bridge worker joins control-plane identifiers (`session_id` on a work
//! assignment, and similar) onto worker-side base directories before it
//! spawns or deletes anything under them. `Path::join` replaces the base
//! outright when the right-hand side is absolute, and `..` walks out of it,
//! so an unvalidated id let a control-plane client name any directory on the
//! machine — and the cleanup path runs `remove_dir_all` on the result.
//!
//! The charset below makes escaping impossible by construction: a conforming
//! id is a single normal path component (no separators, no `.`, no `..`, no
//! absolute form) and bounded in length. Callers that treat the id as
//! untrusted still re-check the resolved path before deleting; this is the
//! first gate, not the only one.

/// Whether `id` is safe to join onto a base directory as a single component.
///
/// Accepts 1–64 ASCII letters, digits, `_` or `-` — the shape the CLI itself
/// generates for session ids. Rejects empty strings, separators (both `/`
/// and `\`), dot components (`.` / `..`), absolute paths, and anything
/// longer than 64 bytes.
#[must_use]
pub fn is_safe_path_segment(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_shapes_the_cli_generates() {
        assert!(is_safe_path_segment("a1b2c3"));
        assert!(is_safe_path_segment("session_01"));
        assert!(is_safe_path_segment("session-01"));
        assert!(is_safe_path_segment("A_9-z"));
        assert!(is_safe_path_segment("x"));
        assert!(is_safe_path_segment(&"a".repeat(64)));
    }

    #[test]
    fn rejects_empty_and_overlong() {
        assert!(!is_safe_path_segment(""));
        assert!(!is_safe_path_segment(&"a".repeat(65)));
    }

    #[test]
    fn rejects_traversal_and_absolute_forms() {
        // The audit's attack shapes: absolute replacement, walking out, and
        // mixed forms.
        assert!(!is_safe_path_segment("/home/alice"));
        assert!(!is_safe_path_segment("../.."));
        assert!(!is_safe_path_segment(".."));
        assert!(!is_safe_path_segment("a/b"));
        assert!(!is_safe_path_segment("a\\b"));
        assert!(!is_safe_path_segment("./x"));
        assert!(!is_safe_path_segment("."));
        assert!(!is_safe_path_segment("id/../secrets"));
    }

    #[test]
    fn rejects_non_ascii_and_whitespace() {
        assert!(!is_safe_path_segment("会话 id"));
        assert!(!is_safe_path_segment("a b"));
        assert!(!is_safe_path_segment("a\tb"));
    }
}
