//! Expression input buffer shared with the low-level keyboard hook.
//!
//! The hook classifies raw key events (see `win_hook::classify`) and applies
//! them here. The buffer only ever contains ASCII digits and `+ - * / . ( )`,
//! so slicing assumptions below are safe.

use crate::calc;

pub struct InputBuffer {
    buf: String,
}

impl InputBuffer {
    pub const MAX_LEN: usize = 128;

    pub const fn new() -> Self {
        Self { buf: String::new() }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Current buffer contents (used by tests and debugging).
    #[allow(dead_code)]
    pub fn text(&self) -> &str {
        &self.buf
    }

    pub fn push(&mut self, ch: char) {
        if self.buf.chars().count() < Self::MAX_LEN {
            self.buf.push(ch);
        }
    }

    pub fn backspace(&mut self) {
        self.buf.pop();
    }

    /// Replace the whole buffer with an expression restored from history.
    pub fn restore_from(&mut self, expr: &str) {
        self.buf.clear();
        for c in expr.chars().take(Self::MAX_LEN) {
            if matches!(c, '0'..='9' | '+' | '-' | '*' | '/' | '.' | '(' | ')') {
                self.buf.push(c);
            }
        }
    }

    /// Returns `Some((expr, value))` when the buffer should be offered as a
    /// candidate (and is therefore safe to commit).
    ///
    /// Two guards apply:
    /// 1. the expression must evaluate, and
    /// 2. it must contain at least one *non-leading* operator, so a plain
    ///    number like `123` or a lone negative literal like `-12` is never
    ///    offered — otherwise pressing Tab after any number would "replace"
    ///    text for no benefit and with real risk.
    pub fn candidate(&self) -> Option<(String, f64)> {
        if !Self::worth_committing(&self.buf) {
            return None;
        }
        let value = calc::evaluate(&self.buf)?;
        Some((self.buf.clone(), value))
    }

    fn worth_committing(s: &str) -> bool {
        // `s` is ASCII-only by construction, so byte slicing is valid.
        s.len() >= 3 && s.as_bytes()[1..].iter().any(|&b| matches!(b, b'+' | b'-' | b'*' | b'/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(seq: &str) -> InputBuffer {
        let mut b = InputBuffer::new();
        for c in seq.chars() {
            b.push(c);
        }
        b
    }

    #[test]
    fn plain_number_is_not_a_candidate() {
        assert!(build("123").candidate().is_none());
        assert!(build("-12").candidate().is_none());
        assert!(build("(7)").candidate().is_none());
    }

    #[test]
    fn valid_expression_is_a_candidate() {
        let b = build("128+256");
        assert_eq!(b.candidate(), Some(("128+256".into(), 384.0)));
    }

    #[test]
    fn incomplete_expression_keeps_buffer_but_hides_candidate() {
        let mut b = build("12+");
        assert!(b.candidate().is_none());
        assert!(!b.is_empty(), "buffer must survive an incomplete tail");
        b.push('3');
        assert_eq!(b.candidate(), Some(("12+3".into(), 15.0)));
    }

    #[test]
    fn backspace_removes_last_char() {
        let mut b = build("12+3");
        b.backspace();
        assert_eq!(b.text(), "12+");
    }

    #[test]
    fn reset_clears_everything() {
        let mut b = build("9*9");
        b.reset();
        assert!(b.is_empty());
        assert!(b.candidate().is_none());
    }

    #[test]
    fn max_len_is_enforced() {
        let mut b = InputBuffer::new();
        for _ in 0..(InputBuffer::MAX_LEN + 10) {
            b.push('1');
        }
        assert_eq!(b.text().chars().count(), InputBuffer::MAX_LEN);
    }

    #[test]
    fn leading_minus_needs_a_second_operator() {
        // "-5+3" contains a real binary operator after position 0.
        let b = build("-5+3");
        assert_eq!(b.candidate(), Some(("-5+3".into(), -2.0)));
    }
}
