//! Text truncation helpers that never split a multi-byte character.
//!
//! `String::truncate` and `&s[..n]` panic when `n` is not a UTF-8 character
//! boundary, and the release profile sets `panic = "abort"`, so a single
//! Chinese character straddling the limit kills the whole process. Every
//! display truncation in the codebase should go through these helpers.

/// The largest byte index at or below `limit` that lies on a character
/// boundary of `text`.
#[must_use]
pub const fn floor_char_boundary(text: &str, limit: usize) -> usize {
    if limit >= text.len() {
        return text.len();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// The longest prefix of `text` that fits in `limit` bytes without splitting
/// a character.
#[must_use]
pub fn truncate_on_char_boundary(text: &str, limit: usize) -> &str {
    &text[..floor_char_boundary(text, limit)]
}

/// Truncate `text` in place to at most `limit` bytes without splitting a
/// character.
pub fn truncate_string_on_char_boundary(text: &mut String, limit: usize) {
    let end = floor_char_boundary(text, limit);
    text.truncate(end);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_is_truncated_at_the_limit() {
        assert_eq!(truncate_on_char_boundary("hello world", 5), "hello");
    }

    #[test]
    fn limit_beyond_length_returns_the_whole_string() {
        assert_eq!(truncate_on_char_boundary("short", 100), "short");
    }

    #[test]
    fn backs_off_to_a_boundary_inside_a_cjk_character() {
        // 汉 is 3 bytes: a limit landing on its second or third byte must
        // return the prefix without it rather than panicking.
        let text = "ab汉cd";
        assert_eq!(truncate_on_char_boundary(text, 3), "ab");
        assert_eq!(truncate_on_char_boundary(text, 4), "ab");
        assert_eq!(truncate_on_char_boundary(text, 5), "ab汉");
    }

    #[test]
    fn backs_off_inside_an_emoji() {
        // 🦀 is 4 bytes.
        let text = "x🦀y";
        assert_eq!(truncate_on_char_boundary(text, 2), "x");
        assert_eq!(truncate_on_char_boundary(text, 5), "x🦀");
    }

    #[test]
    fn zero_limit_returns_empty() {
        assert_eq!(truncate_on_char_boundary("abc", 0), "");
    }

    #[test]
    fn in_place_truncation_matches_the_borrowing_variant() {
        let mut owned = "ab汉cd".to_string();
        truncate_string_on_char_boundary(&mut owned, 3);
        assert_eq!(owned, "ab");
    }

    #[test]
    fn floor_matches_str_method_on_ascii() {
        assert_eq!(floor_char_boundary("hello", 3), 3);
        assert_eq!(floor_char_boundary("hello", 10), 5);
    }
}
