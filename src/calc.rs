// A deliberately small, safe recursive-descent calculator.
// Grammar: expr = term (('+'|'-') term)*
//         term = unary (('*'|'/') unary)*
//         unary = ('+'|'-') unary | primary
//         primary = number | '(' expr ')'

pub fn evaluate(input: &str) -> Option<f64> {
    let mut p = Parser { s: input.as_bytes(), pos: 0 };
    let value = p.expr()?;
    p.ws();
    if p.pos != p.s.len() || !value.is_finite() {
        return None;
    }
    Some(value)
}

pub fn format_result(value: f64) -> String {
    if value.fract().abs() < 1e-10 && value.abs() < 9.0e15 {
        format!("{:.0}", value)
    } else {
        let mut s = format!("{:.10}", value);
        while s.contains('.') && s.ends_with('0') { s.pop(); }
        if s.ends_with('.') { s.pop(); }
        s
    }
}

struct Parser<'a> { s: &'a [u8], pos: usize }

impl Parser<'_> {
    fn ws(&mut self) { while self.pos < self.s.len() && self.s[self.pos].is_ascii_whitespace() { self.pos += 1; } }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.pos < self.s.len() && self.s[self.pos] == c {
            self.pos += 1;
            true
        } else { false }
    }

    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        loop {
            if self.eat(b'+') { v += self.term()?; }
            else if self.eat(b'-') { v -= self.term()?; }
            else { break; }
        }
        Some(v)
    }

    fn term(&mut self) -> Option<f64> {
        let mut v = self.unary()?;
        loop {
            if self.eat(b'*') { v *= self.unary()?; }
            else if self.eat(b'/') {
                let rhs = self.unary()?;
                if rhs == 0.0 { return None; }
                v /= rhs;
            } else { break; }
        }
        Some(v)
    }

    fn unary(&mut self) -> Option<f64> {
        if self.eat(b'+') { self.unary() }
        else if self.eat(b'-') { Some(-self.unary()?) }
        else { self.primary() }
    }

    fn primary(&mut self) -> Option<f64> {
        if self.eat(b'(') {
            let v = self.expr()?;
            if !self.eat(b')') { return None; }
            return Some(v);
        }
        self.number()
    }

    fn number(&mut self) -> Option<f64> {
        self.ws();
        let start = self.pos;
        let mut seen_digit = false;
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
            seen_digit = true; self.pos += 1;
        }
        if self.pos < self.s.len() && self.s[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
                seen_digit = true; self.pos += 1;
            }
        }
        if !seen_digit { return None; }
        std::str::from_utf8(&self.s[start..self.pos]).ok()?.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn precedence() { assert_eq!(evaluate("128+256*2"), Some(640.0)); }
    #[test] fn parentheses() { assert_eq!(evaluate("(100+200)*3"), Some(900.0)); }
    #[test] fn decimals() { assert_eq!(evaluate("12.5*8"), Some(100.0)); }
    #[test] fn division_by_zero_rejected() { assert_eq!(evaluate("1/0"), None); }
    #[test] fn trailing_garbage_rejected() { assert_eq!(evaluate("1+2abc"), None); }
    #[test] fn unary_minus() { assert_eq!(evaluate("-2+5"), Some(3.0)); }
}
