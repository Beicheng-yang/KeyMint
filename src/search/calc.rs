//! 纯算式递归下降计算器，支持四则运算、一元负号与括号。
//! 作者：yangyang

const MAX_LEN: usize = 128;
const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalcError {
    TooLong,
    TooDeep,
    DivZero,
    NonFinite,
    Syntax,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CalcCard {
    pub expr: String,
    pub value: Option<String>,
    pub hint: Option<&'static str>,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> Result<f64, CalcError> {
        let mut lhs = self.parse_term()?;
        while let Some(op @ (b'+' | b'-')) = self.peek() {
            self.pos += 1;
            let rhs = self.parse_term()?;
            lhs = if op == b'+' { lhs + rhs } else { lhs - rhs };
            if !lhs.is_finite() {
                return Err(CalcError::NonFinite);
            }
        }
        Ok(lhs)
    }

    fn parse_term(&mut self) -> Result<f64, CalcError> {
        let mut lhs = self.parse_unary()?;
        while let Some(op @ (b'*' | b'/')) = self.peek() {
            self.pos += 1;
            let rhs = self.parse_unary()?;
            if op == b'/' {
                if rhs == 0.0 {
                    return Err(CalcError::DivZero);
                }
                lhs /= rhs;
            } else {
                lhs *= rhs;
            }
            if !lhs.is_finite() {
                return Err(CalcError::NonFinite);
            }
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<f64, CalcError> {
        match self.peek() {
            Some(b'-') => {
                self.enter()?;
                self.pos += 1;
                let value = self.parse_unary();
                self.depth -= 1;
                value.map(|v| -v)
            }
            Some(b'+') => {
                self.enter()?;
                self.pos += 1;
                let value = self.parse_unary();
                self.depth -= 1;
                value
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<f64, CalcError> {
        if self.peek() == Some(b'(') {
            self.enter()?;
            self.pos += 1;
            let value = self.parse_expr()?;
            let close = self.peek();
            self.depth -= 1;
            if close != Some(b')') {
                return Err(CalcError::Syntax);
            }
            self.pos += 1;
            return Ok(value);
        }
        self.parse_number()
    }

    fn parse_number(&mut self) -> Result<f64, CalcError> {
        self.skip_ws();
        let start = self.pos;
        let mut digits = 0usize;
        let mut dots = 0usize;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                digits += 1;
                self.pos += 1;
            } else if b == b'.' && dots == 0 {
                dots += 1;
                self.pos += 1;
            } else {
                break;
            }
        }
        if digits == 0 {
            return Err(CalcError::Syntax);
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| CalcError::Syntax)?;
        let value = slice.parse::<f64>().map_err(|_| CalcError::Syntax)?;
        if !value.is_finite() {
            return Err(CalcError::NonFinite);
        }
        Ok(value)
    }

    fn enter(&mut self) -> Result<(), CalcError> {
        if self.depth >= MAX_DEPTH {
            return Err(CalcError::TooDeep);
        }
        self.depth += 1;
        Ok(())
    }
}

pub fn evaluate(input: &str) -> Result<f64, CalcError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CalcError::Syntax);
    }
    if trimmed.chars().count() > MAX_LEN {
        return Err(CalcError::TooLong);
    }
    let mut parser = Parser {
        bytes: trimmed.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let value = parser.parse_expr()?;
    if parser.peek().is_some() {
        return Err(CalcError::Syntax);
    }
    if !value.is_finite() {
        return Err(CalcError::NonFinite);
    }
    Ok(value)
}

pub fn format_value(value: f64) -> String {
    let value = if value == 0.0 { 0.0 } else { value };
    if value.abs() >= 1e15 || (value != 0.0 && value.abs() < 1e-9) {
        return format!("{value:.6e}");
    }
    let mut text = format!("{value:.10}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        "0".into()
    } else {
        text
    }
}

/// 仅当输入为纯算式字符且包含至少一个运算符与数字时触发计算结果卡。
pub fn match_query(query: &str) -> Option<CalcCard> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut has_digit = false;
    let mut has_op = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if matches!(ch, '+' | '-' | '*' | '/') {
            has_op = true;
        } else if !matches!(ch, '.' | '(' | ')' | ' ' | '\t') {
            return None;
        }
    }
    if !has_digit || !has_op {
        return None;
    }
    match evaluate(trimmed) {
        Ok(value) => Some(CalcCard {
            expr: trimmed.into(),
            value: Some(format_value(value)),
            hint: None,
        }),
        Err(CalcError::DivZero) => Some(CalcCard {
            expr: trimmed.into(),
            value: None,
            hint: Some("除数不能为零"),
        }),
        Err(CalcError::NonFinite) => Some(CalcCard {
            expr: trimmed.into(),
            value: None,
            hint: Some("结果超出计算范围"),
        }),
        Err(CalcError::TooLong) => Some(CalcCard {
            expr: trimmed.into(),
            value: None,
            hint: Some("算式长度超出上限（最多 128 字符）"),
        }),
        Err(CalcError::TooDeep) => Some(CalcCard {
            expr: trimmed.into(),
            value: None,
            hint: Some("括号嵌套过深（最多 16 层）"),
        }),
        Err(CalcError::Syntax) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_arithmetic_unary_parens_and_decimals() {
        assert_eq!(match_query("1280*1.15").unwrap().value.as_deref(), Some("1472"));
        assert_eq!(match_query("0.1 + 0.2").unwrap().value.as_deref(), Some("0.3"));
        assert_eq!(match_query("-(3 + 4) * 2.5").unwrap().value.as_deref(), Some("-17.5"));
        assert_eq!(match_query("10 / (2 + 3) - 1").unwrap().value.as_deref(), Some("1"));
        assert_eq!(match_query(".5 + .25").unwrap().value.as_deref(), Some("0.75"));
        assert_eq!(evaluate("-42"), Ok(-42.0));
        assert_eq!(evaluate("5 - 5"), Ok(0.0));
    }

    #[test]
    fn handles_div_zero_non_finite_and_invalid_syntax() {
        let div_zero = match_query("10/0").unwrap();
        assert_eq!(div_zero.value, None);
        assert_eq!(div_zero.hint, Some("除数不能为零"));

        let overflow = match_query("1e308*10");
        assert!(overflow.is_none()); // 'e' 不属于纯算式字符
        let too_long = format!("{}*{}", "9".repeat(120), "9".repeat(8));
        assert_eq!(evaluate(&too_long), Err(CalcError::TooLong));
        assert_eq!(
            match_query(&too_long).unwrap().hint,
            Some("算式长度超出上限（最多 128 字符）")
        );

        assert_eq!(evaluate("1+"), Err(CalcError::Syntax));
        assert_eq!(evaluate("(1+2"), Err(CalcError::Syntax));
        assert_eq!(evaluate("1+2)"), Err(CalcError::Syntax));
        assert_eq!(evaluate("."), Err(CalcError::Syntax));
        // 未输完的算式不误报错误卡
        assert!(match_query("1280*").is_none());
        // 纯数字或文件搜索词不触发计算卡
        assert!(match_query("2026").is_none());
        assert!(match_query("calc.exe").is_none());
    }

    #[test]
    fn enforces_length_and_depth_limits() {
        let max_ok = format!("{}1+1{}", "(".repeat(16), ")".repeat(16));
        assert_eq!(evaluate(&max_ok), Ok(2.0));
        let too_deep = format!("{}1+1{}", "(".repeat(17), ")".repeat(17));
        assert_eq!(evaluate(&too_deep), Err(CalcError::TooDeep));
        assert_eq!(
            match_query(&too_deep).unwrap().hint,
            Some("括号嵌套过深（最多 16 层）")
        );

        let too_long = "1+".repeat(65) + "1";
        assert_eq!(evaluate(&too_long), Err(CalcError::TooLong));
        assert_eq!(
            match_query(&too_long).unwrap().hint,
            Some("算式长度超出上限（最多 128 字符）")
        );
    }
}
