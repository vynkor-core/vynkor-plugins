//! Split text into overlapping chunks on paragraph, then line, then word
//! boundaries. Sizes are in characters (not bytes), so Cyrillic text gets
//! the same chunk length as ASCII.

pub const CHUNK_CHARS: usize = 1200;
pub const OVERLAP_CHARS: usize = 200;
pub const MAX_CHUNKS_PER_FILE: usize = 400;

fn normalize(text: &str) -> String {
    // Collapse runs of blank lines and trailing spaces; keep paragraphs.
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.lines() {
        let l = line.trim_end();
        if l.trim().is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(l);
    }
    out
}

/// Byte index of the best cut at or before `max_chars` characters into `s`.
fn cut(s: &str, max_chars: usize) -> usize {
    let limit = s
        .char_indices()
        .nth(max_chars)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    if limit == s.len() {
        return limit;
    }
    let window = &s[..limit];
    let min = window.len() / 2;
    for sep in ["\n\n", "\n", ". ", " "] {
        if let Some(i) = window.rfind(sep) {
            if i >= min {
                return i + sep.len();
            }
        }
    }
    limit
}

pub fn chunks(text: &str) -> Vec<String> {
    let t = normalize(text);
    let mut out = Vec::new();
    let mut rest = t.as_str();
    while !rest.trim().is_empty() && out.len() < MAX_CHUNKS_PER_FILE {
        let end = cut(rest, CHUNK_CHARS);
        let piece = rest[..end].trim();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        if end >= rest.len() {
            break;
        }
        // Step back OVERLAP_CHARS (to a word start) so context carries over.
        let consumed = &rest[..end];
        let back = consumed
            .chars()
            .rev()
            .take(OVERLAP_CHARS)
            .map(char::len_utf8)
            .sum::<usize>();
        let mut start = end - back;
        if let Some(sp) = rest[start..end].find(char::is_whitespace) {
            start += sp + 1;
        }
        if start == 0 || start >= end {
            start = end;
        }
        rest = &rest[start..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_one_chunk() {
        assert_eq!(chunks("  hello\n\n\n\nworld  \n"), ["hello\n\nworld"]);
        assert!(chunks("   \n\n ").is_empty());
    }

    #[test]
    fn long_text_splits_on_paragraphs_with_overlap() {
        let para = |i: usize| format!("Paragraph {i}. {}", "word ".repeat(60));
        let text: String = (0..10).map(para).collect::<Vec<_>>().join("\n\n");
        let c = chunks(&text);
        assert!(c.len() >= 3, "{}", c.len());
        for ch in &c {
            assert!(ch.chars().count() <= CHUNK_CHARS, "{}", ch.chars().count());
        }
        assert!(c[0].starts_with("Paragraph 0."));
        // overlap: the start of chunk 2 appears at the end of chunk 1
        let head: String = c[1].chars().take(20).collect();
        assert!(c[0].contains(head.trim()), "no overlap: {head:?}");
    }

    #[test]
    fn cyrillic_counts_characters_and_never_splits_a_char() {
        let text = "Привет мир. ".repeat(400);
        let c = chunks(&text);
        assert!(c.len() > 1);
        assert!(c.iter().all(|ch| ch.chars().count() <= CHUNK_CHARS));
    }

    #[test]
    fn one_huge_word_still_progresses() {
        let c = chunks(&"x".repeat(CHUNK_CHARS * 3));
        // 1200-char pieces stepping 1000 (200 overlap): 0, 1000, 2000, 3000.
        assert_eq!(c.len(), 4);
    }

    #[test]
    fn capped() {
        let c = chunks(&"word ".repeat(CHUNK_CHARS * 200));
        assert_eq!(c.len(), MAX_CHUNKS_PER_FILE);
    }
}
