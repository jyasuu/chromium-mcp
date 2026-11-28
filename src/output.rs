//! Optional output budget.
//!
//! `--max-output-chars N` caps the size of text-returning tools so one greedy
//! call (e.g. `get_content` on a huge page) cannot blow up the model's context.
//! `0` (the default) means "no limit", i.e. the original behaviour.

/// Truncate `text` to at most `max_chars` characters (not bytes), appending a
/// short note telling the caller how to narrow the request. `max_chars == 0`
/// disables truncation.
pub fn apply_budget(text: String, max_chars: usize, hint: &str) -> String {
    if max_chars == 0 {
        return text;
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text;
    }
    let cut: String = text.chars().take(max_chars).collect();
    format!(
        "{cut}\n…[truncated: showing {max_chars} of {total} chars. {hint}]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_means_unlimited() {
        let s = "x".repeat(10_000);
        assert_eq!(apply_budget(s.clone(), 0, "hint"), s);
    }

    #[test]
    fn under_budget_untouched() {
        assert_eq!(apply_budget("hello".into(), 10, "h"), "hello");
    }

    #[test]
    fn over_budget_truncated_with_hint() {
        let out = apply_budget("abcdefghij".into(), 4, "use a selector");
        assert!(out.starts_with("abcd\n"));
        assert!(out.contains("4 of 10"));
        assert!(out.contains("use a selector"));
    }

    #[test]
    fn counts_chars_not_bytes() {
        // 5 CJK chars = 15 bytes; must not split inside a char or panic.
        let out = apply_budget("你好世界啊".into(), 3, "h");
        assert!(out.starts_with("你好世\n"));
    }
}
