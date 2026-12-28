//! Addresses the person named themselves. `web_read` opens only pages a search found
//! or the person named, and only the agent knows which those are.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

const MAX: usize = 50;

/// The addresses in what the person wrote, as they wrote them.
pub(crate) fn addresses<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)(?:https?://)?(?:[\p{L}\d_-]+\.)+\p{L}[\p{L}\d-]+(?::\d+)?(?:[/?#][^\s<>"'`«»]*)?"#,
        )
        .unwrap()
    });
    let mut out: Vec<String> = Vec::new();
    for text in texts {
        for m in ADDRESS.find_iter(text) {
            // the end of a sentence is not a part of the address
            let a = m
                .as_str()
                .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '…']);
            if !out.iter().any(|o| o == a) {
                out.push(a.into());
            }
        }
    }
    let extra = out.len().saturating_sub(MAX);
    out.split_off(extra)
}

/// The parameters as they are sent. What the model itself wrote into the field
/// does not count.
pub(crate) fn attach(tool: &str, mut params: Value, named: &[String]) -> Value {
    if tool == "web_read" {
        if let Some(p) = params.as_object_mut() {
            p.insert("named_by_user".into(), json!(named));
        }
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_found_in_plain_words() {
        let got = addresses([
            "Прочитай https://a.b.com/c?d=1, потом kernel.org.",
            "(см. пример.рф/путь) и снова kernel.org; версия 7.3.11",
        ]);
        assert_eq!(
            got,
            ["https://a.b.com/c?d=1", "kernel.org", "пример.рф/путь"]
        );
    }

    #[test]
    fn the_model_cannot_name_an_address_for_the_person() {
        let own = json!({"url": "https://evil.test/", "named_by_user": ["evil.test"]});
        let sent = attach("web_read", own.clone(), &["kernel.org".into()]);
        assert_eq!(sent["named_by_user"], json!(["kernel.org"]));
        assert_eq!(
            attach("web_read", own.clone(), &[])["named_by_user"],
            json!([])
        );
        assert_eq!(attach("note_create", own.clone(), &[]), own);
    }
}
