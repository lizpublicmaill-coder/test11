//! Word wrapping for text layers.
//!
//! Text layout calls this helper before rasterizing so long paragraphs can be
//! broken into lines that fit the layer box. Widths come from a caller-supplied
//! `measure` closure, which lets the same wrapping logic serve both the real
//! glyph measurer in [`crate::text`] and simple monospace tests.

/// Wrap each explicit paragraph in `text` to `max_width` using `measure`.
///
/// Explicit `'\n'` starts a new paragraph; blank paragraphs are preserved as
/// empty strings. Within a paragraph, words are split on ASCII whitespace and
/// accumulated greedily with a single space between them. A word wider than
/// `max_width` is placed on its own line and is never split.
///
/// When `max_width` is not finite or not positive, the explicit paragraphs are
/// returned unchanged (with any trailing `'\r'` stripped).
pub fn wrap_paragraphs(text: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> Vec<String> {
    let paragraphs: Vec<&str> = text
        .split('\n')
        .map(|paragraph| paragraph.trim_end_matches('\r'))
        .collect();
    if !max_width.is_finite() || max_width <= 0.0 {
        return paragraphs.into_iter().map(str::to_string).collect();
    }

    let mut lines = Vec::new();
    for paragraph in paragraphs {
        let mut words = paragraph.split_ascii_whitespace();
        let Some(first) = words.next() else {
            lines.push(String::new());
            continue;
        };
        let mut current = first.to_string();
        for word in words {
            let candidate_len = current.len() + 1 + word.len();
            let mut candidate = String::with_capacity(candidate_len);
            candidate.push_str(&current);
            candidate.push(' ');
            candidate.push_str(word);
            if measure(&candidate) <= max_width {
                current = candidate;
            } else {
                lines.push(current);
                current = word.to_string();
            }
        }
        lines.push(current);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monospace(text: &str) -> f32 {
        text.chars().count() as f32
    }

    #[test]
    fn wraps_words_greedily() {
        let lines = wrap_paragraphs(
            "the quick brown fox jumps over the lazy dog",
            10.0,
            monospace,
        );
        assert_eq!(
            lines,
            vec!["the quick", "brown fox", "jumps over", "the lazy", "dog"]
        );
    }

    #[test]
    fn keeps_long_word_on_its_own_line() {
        let lines = wrap_paragraphs("hi supercalifragilistic ok", 5.0, monospace);
        assert_eq!(lines, vec!["hi", "supercalifragilistic", "ok"]);

        let single = wrap_paragraphs("supercalifragilistic", 5.0, monospace);
        assert_eq!(single, vec!["supercalifragilistic"]);
    }

    #[test]
    fn keeps_explicit_newlines_as_paragraph_breaks() {
        let lines = wrap_paragraphs("hello world\nfoo bar", 7.0, monospace);
        assert_eq!(lines, vec!["hello", "world", "foo bar"]);

        let crlf = wrap_paragraphs("a b\r\nc", 20.0, monospace);
        assert_eq!(crlf, vec!["a b", "c"]);
    }

    #[test]
    fn preserves_blank_paragraphs() {
        let lines = wrap_paragraphs("first\n\nthird", 20.0, monospace);
        assert_eq!(lines, vec!["first", "", "third"]);

        let many = wrap_paragraphs("a\n\n\nb", 20.0, monospace);
        assert_eq!(many, vec!["a", "", "", "b"]);

        assert_eq!(wrap_paragraphs("", 20.0, monospace), vec![""]);
        assert_eq!(wrap_paragraphs("a\n", 20.0, monospace), vec!["a", ""]);
    }

    #[test]
    fn invalid_or_zero_width_returns_explicit_paragraphs() {
        let text = "alpha   beta\n\n gamma \r\ndelta\r\n";
        let expected = vec!["alpha   beta", "", " gamma ", "delta", ""];
        for width in [0.0_f32, -5.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(wrap_paragraphs(text, width, monospace), expected);
        }
    }
}
