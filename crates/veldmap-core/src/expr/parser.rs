//! Recursive-descent lexer and parser for user-entered [`BandExpr`] formulas.

use super::MAX_EXPR_BANDS_SINGLE;
use super::ast::{BandExpr, BandExprError, BinaryOp, UnaryOp};

impl BandExpr {
    /// Parse a user-entered formula string such as `"(b0 - b1) / (b0 + b1)"`,
    /// `"nd(b0, b1)"`, or `"2.5 * (b0 - b1) / (b0 + 6 * b1 - 7.5 * b2 + 1)"`.
    pub fn parse(input: &str) -> Result<Self, BandExprError> {
        let tokens = tokenize(input)?;
        if tokens.is_empty() {
            return Err(BandExprError::Parse("empty expression".to_owned()));
        }
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
        };
        let expr = parser.parse_add_sub()?;
        if parser.pos < parser.tokens.len() {
            return Err(BandExprError::Parse(format!(
                "unexpected trailing token `{}`",
                parser.tokens[parser.pos].describe()
            )));
        }
        // Validate bounds immediately so parsed expressions are always compilable.
        expr.compile()?;
        Ok(expr)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    Comma,
}

impl Token {
    fn describe(&self) -> String {
        match self {
            Self::Number(v) => format!("{v}"),
            Self::Ident(s) => s.clone(),
            Self::Plus => "+".to_owned(),
            Self::Minus => "-".to_owned(),
            Self::Star => "*".to_owned(),
            Self::Slash => "/".to_owned(),
            Self::Caret => "^".to_owned(),
            Self::LParen => "(".to_owned(),
            Self::RParen => ")".to_owned(),
            Self::Comma => ",".to_owned(),
        }
    }
}

fn tokenize(input: &str) -> Result<Vec<Token>, BandExprError> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                out.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                out.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                out.push(Token::Star);
                i += 1;
            }
            b'/' => {
                out.push(Token::Slash);
                i += 1;
            }
            b'^' => {
                out.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                out.push(Token::LParen);
                i += 1;
            }
            b')' => {
                out.push(Token::RParen);
                i += 1;
            }
            b',' => {
                out.push(Token::Comma);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    i += 1;
                    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let slice = &input[start..i];
                let num: f64 = slice
                    .parse()
                    .map_err(|_| BandExprError::Parse(format!("invalid number `{slice}`")))?;
                if !num.is_finite() {
                    return Err(BandExprError::NonFiniteConstant);
                }
                out.push(Token::Number(num));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Ident(input[start..i].to_ascii_lowercase()));
            }
            _ => {
                return Err(BandExprError::Parse(format!(
                    "unexpected character `{}` at byte {i}",
                    input[i..].chars().next().unwrap_or('?')
                )));
            }
        }
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn expect(&mut self, expected: &Token) -> Result<(), BandExprError> {
        match self.next() {
            Some(tok) if tok == expected => Ok(()),
            Some(tok) => Err(BandExprError::Parse(format!(
                "expected `{}`, found `{}`",
                expected.describe(),
                tok.describe()
            ))),
            None => Err(BandExprError::Parse(format!(
                "expected `{}`, reached end of expression",
                expected.describe()
            ))),
        }
    }

    fn parse_add_sub(&mut self) -> Result<BandExpr, BandExprError> {
        let mut lhs = self.parse_mul_div()?;
        loop {
            match self.peek() {
                Some(Token::Plus) => {
                    self.next();
                    let rhs = self.parse_mul_div()?;
                    lhs = BandExpr::binary(BinaryOp::Add, lhs, rhs);
                }
                Some(Token::Minus) => {
                    self.next();
                    let rhs = self.parse_mul_div()?;
                    lhs = BandExpr::binary(BinaryOp::Sub, lhs, rhs);
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_mul_div(&mut self) -> Result<BandExpr, BandExprError> {
        let mut lhs = self.parse_pow()?;
        loop {
            match self.peek() {
                Some(Token::Star) => {
                    self.next();
                    let rhs = self.parse_pow()?;
                    lhs = BandExpr::binary(BinaryOp::Mul, lhs, rhs);
                }
                Some(Token::Slash) => {
                    self.next();
                    let rhs = self.parse_pow()?;
                    lhs = BandExpr::binary(BinaryOp::Div, lhs, rhs);
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_pow(&mut self) -> Result<BandExpr, BandExprError> {
        let base = self.parse_unary()?;
        if matches!(self.peek(), Some(Token::Caret)) {
            self.next();
            let exp = self.parse_unary()?;
            Ok(BandExpr::binary(BinaryOp::Pow, base, exp))
        } else {
            Ok(base)
        }
    }

    fn parse_unary(&mut self) -> Result<BandExpr, BandExprError> {
        match self.peek() {
            Some(Token::Plus) => {
                self.next();
                self.parse_unary()
            }
            Some(Token::Minus) => {
                self.next();
                let inner = self.parse_unary()?;
                if let BandExpr::Const(v) = inner {
                    Ok(BandExpr::Const(-v))
                } else {
                    Ok(BandExpr::unary(UnaryOp::Neg, inner))
                }
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<BandExpr, BandExprError> {
        let Some(tok) = self.next() else {
            return Err(BandExprError::Parse(
                "unexpected end of expression".to_owned(),
            ));
        };
        match tok {
            Token::Number(v) => Ok(BandExpr::Const(*v)),
            Token::LParen => {
                let inner = self.parse_add_sub()?;
                self.expect(&Token::RParen)?;
                Ok(inner)
            }
            Token::Ident(name) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.parse_call(name)
                } else {
                    parse_band_ident(name)
                }
            }
            other => Err(BandExprError::Parse(format!(
                "unexpected token `{}`",
                other.describe()
            ))),
        }
    }

    fn parse_call(&mut self, name: &str) -> Result<BandExpr, BandExprError> {
        self.expect(&Token::LParen)?;
        let mut args = Vec::new();
        if !matches!(self.peek(), Some(Token::RParen)) {
            loop {
                args.push(self.parse_add_sub()?);
                if matches!(self.peek(), Some(Token::Comma)) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;

        let take1 = |mut v: Vec<BandExpr>| -> Result<BandExpr, BandExprError> {
            if v.len() == 1 {
                Ok(v.remove(0))
            } else {
                Err(BandExprError::Parse(format!(
                    "`{name}` expects 1 argument, got {}",
                    v.len()
                )))
            }
        };
        let take2 = |mut v: Vec<BandExpr>| -> Result<(BandExpr, BandExpr), BandExprError> {
            if v.len() == 2 {
                let b = v.remove(1);
                let a = v.remove(0);
                Ok((a, b))
            } else {
                Err(BandExprError::Parse(format!(
                    "`{name}` expects 2 arguments, got {}",
                    v.len()
                )))
            }
        };

        match name {
            "abs" => Ok(BandExpr::unary(UnaryOp::Abs, take1(args)?)),
            "sqrt" => Ok(BandExpr::unary(UnaryOp::Sqrt, take1(args)?)),
            "ln" => Ok(BandExpr::unary(UnaryOp::Ln, take1(args)?)),
            "log10" => Ok(BandExpr::unary(UnaryOp::Log10, take1(args)?)),
            "min" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(BinaryOp::Min, a, b))
            }
            "max" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(BinaryOp::Max, a, b))
            }
            "pow" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(BinaryOp::Pow, a, b))
            }
            "nd" => {
                let (a, b) = take2(args)?;
                Ok(BandExpr::binary(
                    BinaryOp::Div,
                    BandExpr::binary(BinaryOp::Sub, a.clone(), b.clone()),
                    BandExpr::binary(BinaryOp::Add, a, b),
                ))
            }
            "clamp" => {
                if args.len() != 3 {
                    return Err(BandExprError::Parse(format!(
                        "`clamp` expects 3 arguments, got {}",
                        args.len()
                    )));
                }
                let hi = args.remove(2);
                let lo = args.remove(1);
                let x = args.remove(0);
                Ok(BandExpr::clamp(x, lo, hi))
            }
            _ => Err(BandExprError::Parse(format!("unknown function `{name}`"))),
        }
    }
}

fn parse_band_ident(ident: &str) -> Result<BandExpr, BandExprError> {
    let digits = ident
        .strip_prefix("band")
        .or_else(|| ident.strip_prefix('b'))
        .ok_or_else(|| {
            BandExprError::Parse(format!("unknown identifier `{ident}` (expected b0..b3)"))
        })?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BandExprError::Parse(format!(
            "unknown identifier `{ident}` (expected b0..b3)"
        )));
    }
    let idx: u8 = digits
        .parse()
        .map_err(|_| BandExprError::Parse(format!("band index out of range: `{ident}`")))?;
    if usize::from(idx) >= MAX_EXPR_BANDS_SINGLE {
        return Err(BandExprError::BandIndexOutOfRange {
            index: idx,
            max_bands: MAX_EXPR_BANDS_SINGLE,
        });
    }
    Ok(BandExpr::Band(idx))
}
