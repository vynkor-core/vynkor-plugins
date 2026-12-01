//! Event-type patterns, same syntax as the kernel's subscriptions: `*`
//! stands for any run of characters (dots included).

/// `pattern` matches the concrete `event_type`.
pub fn matches(pattern: &str, event_type: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == event_type;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !event_type.starts_with(first) || event_type.len() < first.len() + last.len() {
        return false;
    }
    if !event_type[first.len()..].ends_with(last) {
        return false;
    }
    let mut rest = &event_type[first.len()..event_type.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// Every event `requested` (itself possibly a pattern) can match is also
/// matched by `allowed`. Conservative for patterns, like the kernel.
pub fn covers(allowed: &str, requested: &str) -> bool {
    if allowed == "*" || allowed == requested {
        return true;
    }
    if !requested.contains('*') {
        return matches(allowed, requested);
    }
    match allowed.strip_suffix('*') {
        Some(prefix) if !prefix.contains('*') => requested.starts_with(prefix),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert!(matches("plugin.presence.*", "plugin.presence.arrived"));
        assert!(!matches("plugin.presence.*", "plugin.presences.arrived"));
        assert!(matches(
            "plugin.*.stt_speech_started",
            "plugin.stt.stt_speech_started"
        ));
        assert!(matches("a.b", "a.b"));
        assert!(!matches("a.b", "a.bc"));
        assert!(covers("plugin.presence.*", "plugin.presence.left"));
        assert!(covers("plugin.*", "plugin.presence.*"));
        assert!(!covers("plugin.presence.arrived", "plugin.presence.*"));
    }
}
