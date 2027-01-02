//! DeepSeek writes its tool calls as tags and its server turns them into
//! `tool_calls`. Now and then the tags come through as plain text:
//!
//! ```text
//! <｜DSML｜function_calls>
//! <｜DSML｜invoke name="weather_now">
//! <｜DSML｜parameter name="place" string="true">Tashkent</｜DSML｜parameter>
//! </｜DSML｜invoke>
//! </｜DSML｜function_calls>
//! ```
//!
//! Nobody should see or hear them, and the call in them is still wanted.

use serde_json::{Map, Value};

/// What was in a text that had the tags.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// The text without them.
    pub text: String,
    /// Name and parameters of every call that came whole.
    pub calls: Vec<(String, Value)>,
}

struct Tag<'a> {
    start: usize,
    end: usize,
    closing: bool,
    /// `invoke name="x"`
    body: &'a str,
}

fn is_bar(c: char) -> bool {
    c == '|' || c == '｜'
}

enum Head {
    /// Byte length of `<｜DSML｜` or `</｜DSML｜`, and whether it closes.
    Full(usize, bool),
    /// The text ends before it is clear.
    Unclear,
    Other,
}

/// `s` starts with `<`.
fn head(s: &str) -> Head {
    const WORD: &str = "DSML";
    let mut rest = &s[1..];
    let closing = rest.starts_with('/');
    if closing {
        rest = &rest[1..];
    }
    let after = rest.trim_start_matches(is_bar);
    if after.is_empty() {
        return Head::Unclear;
    }
    if after.len() == rest.len() {
        return Head::Other;
    }
    let Some(tail) = after.strip_prefix(WORD) else {
        return if WORD.starts_with(after) {
            Head::Unclear
        } else {
            Head::Other
        };
    };
    Head::Full(s.len() - tail.trim_start_matches(is_bar).len(), closing)
}

/// Where the first tag starts, if there is one.
fn first(text: &str) -> Option<usize> {
    text.match_indices('<')
        .map(|(i, _)| i)
        .find(|i| matches!(head(&text[*i..]), Head::Full(..)))
}

fn tags(text: &str) -> Vec<Tag<'_>> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = text[from..].find('<') {
        let start = from + i;
        from = start + 1;
        if let Head::Full(len, closing) = head(&text[start..]) {
            let Some(close) = text[start + len..].find('>') else {
                break;
            };
            let end = start + len + close + 1;
            out.push(Tag {
                start,
                end,
                closing,
                body: text[start + len..end - 1].trim(),
            });
            from = end;
        }
    }
    out
}

fn attr<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    let at = body.find(&format!("{name}=\""))? + name.len() + 2;
    body[at..].split_once('"').map(|(v, _)| v)
}

/// `None` when the text has no such tags, which is nearly always.
pub fn find(text: &str) -> Option<Found> {
    let start = first(text)?;
    let tags = tags(text);
    let mut calls = Vec::new();
    let mut open: Option<(String, Map<String, Value>)> = None;
    let mut it = tags.iter().peekable();
    while let Some(t) = it.next() {
        if t.body.starts_with("invoke") {
            if t.closing {
                if let Some((name, params)) = open.take() {
                    calls.push((name, Value::Object(params)));
                }
            } else {
                open = attr(t.body, "name")
                    .filter(|n| !n.is_empty())
                    .map(|n| (n.to_string(), Map::new()));
            }
        } else if t.body.starts_with("parameter") && !t.closing {
            let whole = it
                .peek()
                .filter(|n| n.closing && n.body.starts_with("parameter"));
            match (attr(t.body, "name"), whole) {
                (Some(key), Some(close)) => {
                    let raw = &text[t.end..close.start];
                    let value = if attr(t.body, "string") == Some("true") {
                        Value::String(raw.to_string())
                    } else {
                        serde_json::from_str(raw.trim())
                            .unwrap_or_else(|_| Value::String(raw.to_string()))
                    };
                    if let Some((_, params)) = &mut open {
                        params.insert(key.to_string(), value);
                    }
                }
                // half a parameter: a call without it is not the call it meant
                _ => open = None,
            }
        }
    }
    let after = match tags.last() {
        Some(t) if t.closing => {
            // a last tag cut short has no end, so it is not among `tags`
            let rest = &text[t.end..];
            let cut = rest
                .match_indices('<')
                .find(|(i, _)| !matches!(head(&rest[*i..]), Head::Other));
            &rest[..cut.map_or(rest.len(), |(i, _)| i)]
        }
        _ => "",
    };
    let text = [text[..start].trim(), after.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Some(Found { text, calls })
}

/// Lets a streamed answer through up to the first tag. What may turn out to be
/// the beginning of one waits for the next piece.
#[derive(Debug, Default)]
pub struct Sieve {
    held: String,
    stopped: bool,
}

impl Sieve {
    pub fn feed(&mut self, piece: &str) -> String {
        if self.stopped {
            return String::new();
        }
        self.held.push_str(piece);
        for (i, _) in self.held.match_indices('<') {
            match head(&self.held[i..]) {
                Head::Full(..) => {
                    self.stopped = true;
                    let mut out = std::mem::take(&mut self.held);
                    out.truncate(i);
                    return out;
                }
                Head::Unclear => {
                    let rest = self.held.split_off(i);
                    return std::mem::replace(&mut self.held, rest);
                }
                Head::Other => {}
            }
        }
        std::mem::take(&mut self.held)
    }

    /// What was held back and turned out to be nothing.
    pub fn rest(&mut self) -> String {
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CALL: &str = "<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"weather_now\">\n\
        <｜DSML｜parameter name=\"place\" string=\"true\">Ташкент</｜DSML｜parameter>\n\
        <｜DSML｜parameter name=\"days\" string=\"false\">3</｜DSML｜parameter>\n\
        </｜DSML｜invoke>\n</｜DSML｜function_calls>";

    #[test]
    fn the_call_is_read_and_the_tags_are_gone() {
        let f = find(&format!("Смотрю.\n\n{CALL}")).unwrap();
        assert_eq!(f.text, "Смотрю.");
        assert_eq!(
            f.calls,
            [(
                "weather_now".to_string(),
                json!({"place": "Ташкент", "days": 3})
            )]
        );
    }

    #[test]
    fn other_spellings_of_the_same_tags() {
        let other = CALL
            .replace("function_calls", "tool_calls")
            .replace('｜', "||");
        assert_eq!(find(&other).unwrap().calls, find(CALL).unwrap().calls);
    }

    #[test]
    fn two_calls_and_one_without_parameters() {
        let t = "<｜DSML｜function_calls><｜DSML｜invoke name=\"a\"></｜DSML｜invoke>\
                 <｜DSML｜invoke name=\"b\"><｜DSML｜parameter name=\"q\" string=\"true\">x < y</｜DSML｜parameter>\
                 </｜DSML｜invoke></｜DSML｜function_calls>";
        assert_eq!(
            find(t).unwrap().calls,
            [
                ("a".to_string(), json!({})),
                ("b".to_string(), json!({"q": "x < y"}))
            ]
        );
    }

    #[test]
    fn a_call_cut_short_is_dropped_never_guessed() {
        let whole = find(CALL).unwrap().calls.len();
        assert_eq!(whole, 1);
        let body = CALL.find("</｜DSML｜invoke>").unwrap();
        for (i, _) in CALL.char_indices().filter(|(i, _)| *i > 12 && *i <= body) {
            let f = find(&format!("Да. {}", &CALL[..i])).unwrap();
            assert_eq!((f.text.as_str(), f.calls.len()), ("Да.", 0), "cut at {i}");
        }
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for t in [
            "",
            "a < b | c",
            "<b>DSML</b>",
            "DSML is a format",
            "if x <| y",
            "<|im_end|>",
        ] {
            assert_eq!(find(t), None, "{t}");
        }
    }

    #[test]
    fn a_stream_shows_everything_but_the_tags() {
        let run = |text: &str| {
            let mut s = Sieve::default();
            let mut out: String = text.chars().map(|c| s.feed(&c.to_string())).collect();
            out.push_str(&s.rest());
            out
        };
        assert_eq!(run(&format!("Смотрю. {CALL}")), "Смотрю. ");
        for t in ["a < b, <b>x</b> <|im_end|> <", "1 <| 2", "конец <｜DS"] {
            assert_eq!(run(t), t);
        }
        let mut s = Sieve::default();
        assert_eq!(s.feed("раз <"), "раз ");
        assert_eq!(s.feed("b> два"), "<b> два");
    }
}
