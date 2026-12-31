//! Zero-copy SQL lexer supporting comments, dollar-quoted strings, Unicode identifiers,
//! and multi-statement splitting.

use crate::span::{Span, SqlSyntaxError};
use crate::token::{Token, TokenKind};

/// Zero-copy SQL lexer borrowing directly from an input `&str`.
pub struct Lexer<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    /// Creates a new [`Lexer`] over `source`.
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
        }
    }

    /// Returns the original SQL source string.
    pub fn source(&self) -> &'a str {
        self.source
    }

    /// Returns the current byte offset into the source.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Tokenizes the entire input up to (and not including) [`TokenKind::Eof`].
    pub fn tokenize(mut self) -> Result<Vec<Token<'a>>, SqlSyntaxError> {
        let mut tokens = Vec::new();
        loop {
            let tok = self.next_token()?;
            if tok.kind == TokenKind::Eof {
                break;
            }
            tokens.push(tok);
        }
        Ok(tokens)
    }

    /// Advances the lexer and returns the next [`Token`].
    pub fn next_token(&mut self) -> Result<Token<'a>, SqlSyntaxError> {
        self.skip_whitespace_and_comments()?;

        let start = self.pos;
        let Some(b) = self.peek_byte() else {
            return Ok(Token::new(TokenKind::Eof, "", Span::empty(start)));
        };

        // Single-quoted string literal.
        if b == b'\'' {
            return self.lex_single_quoted(start, TokenKind::StringLiteral);
        }

        // Hex / bit string prefixes: X'...' / B'...'
        if (b == b'x' || b == b'X') && self.peek_byte_at(1) == Some(b'\'') {
            self.pos += 1;
            return self.lex_single_quoted(start, TokenKind::HexLiteral);
        }
        if (b == b'b' || b == b'B') && self.peek_byte_at(1) == Some(b'\'') {
            self.pos += 1;
            return self.lex_single_quoted(start, TokenKind::BitLiteral);
        }

        // Double-quoted identifier.
        if b == b'"' {
            return self.lex_quoted_ident(start);
        }

        // Dollar-quoted string ($tag$...$tag$) or numbered placeholder ($1).
        if b == b'$' {
            return self.lex_dollar(start);
        }

        // Anonymous placeholder.
        if b == b'?' {
            self.pos += 1;
            return Ok(self.make_token(TokenKind::QuestionPlaceholder, start));
        }

        // Numeric literal (including 0x hex).
        if b.is_ascii_digit() {
            return self.lex_number(start);
        }

        // Bare identifier or keyword (supports Unicode alphabetic chars).
        if b == b'_' || b.is_ascii_alphabetic() || !b.is_ascii() {
            let ch = self.peek_char().unwrap_or('\0');
            if ch == '_' || ch.is_alphabetic() {
                return Ok(self.lex_ident_or_keyword(start));
            }
            let len = ch.len_utf8();
            self.pos += len;
            return Err(self.error(
                format!("unexpected character `{}`", ch),
                Span::new(start, self.pos),
            ));
        }

        self.lex_operator_or_punct(start, b)
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_byte_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.source[self.pos..].chars().next()
    }

    fn make_token(&self, kind: TokenKind, start: usize) -> Token<'a> {
        Token::new(
            kind,
            &self.source[start..self.pos],
            Span::new(start, self.pos),
        )
    }

    fn error(&self, message: impl Into<String>, span: Span) -> SqlSyntaxError {
        SqlSyntaxError::new(message, span).with_source(self.source)
    }

    fn skip_whitespace_and_comments(&mut self) -> Result<(), SqlSyntaxError> {
        loop {
            // Skip ASCII and Unicode whitespace.
            while let Some(ch) = self.peek_char() {
                if ch.is_whitespace() {
                    self.pos += ch.len_utf8();
                } else {
                    break;
                }
            }

            // Line comment: -- ... \n
            if self.peek_byte() == Some(b'-') && self.peek_byte_at(1) == Some(b'-') {
                self.pos += 2;
                while let Some(b) = self.peek_byte() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
                continue;
            }

            // Nested block comment: /* ... /* ... */ ... */
            if self.peek_byte() == Some(b'/') && self.peek_byte_at(1) == Some(b'*') {
                let start = self.pos;
                self.pos += 2;
                let mut depth = 1usize;
                while depth > 0 {
                    match (self.peek_byte(), self.peek_byte_at(1)) {
                        (Some(b'/'), Some(b'*')) => {
                            self.pos += 2;
                            depth += 1;
                        }
                        (Some(b'*'), Some(b'/')) => {
                            self.pos += 2;
                            depth -= 1;
                        }
                        (Some(_), _) => {
                            self.pos += 1;
                        }
                        (None, _) => {
                            return Err(self
                                .error("unterminated block comment", Span::new(start, self.pos)));
                        }
                    }
                }
                continue;
            }

            break;
        }
        Ok(())
    }

    fn lex_single_quoted(
        &mut self,
        start: usize,
        kind: TokenKind,
    ) -> Result<Token<'a>, SqlSyntaxError> {
        // Consume opening quote.
        self.pos += 1;
        while let Some(b) = self.peek_byte() {
            self.pos += 1;
            if b == b'\'' {
                if self.peek_byte() == Some(b'\'') {
                    // Escaped single quote ('').
                    self.pos += 1;
                } else {
                    return Ok(self.make_token(kind, start));
                }
            }
        }
        Err(self.error("unterminated string literal", Span::new(start, self.pos)))
    }

    fn lex_quoted_ident(&mut self, start: usize) -> Result<Token<'a>, SqlSyntaxError> {
        // Consume opening double quote.
        self.pos += 1;
        while let Some(b) = self.peek_byte() {
            self.pos += 1;
            if b == b'"' {
                if self.peek_byte() == Some(b'"') {
                    // Escaped double quote ("").
                    self.pos += 1;
                } else {
                    return Ok(self.make_token(TokenKind::QuotedIdent, start));
                }
            }
        }
        Err(self.error("unterminated quoted identifier", Span::new(start, self.pos)))
    }

    fn lex_dollar(&mut self, start: usize) -> Result<Token<'a>, SqlSyntaxError> {
        // Consume '$'.
        self.pos += 1;

        // Numbered placeholder: $1, $2, ...
        if let Some(next) = self.peek_byte()
            && next.is_ascii_digit()
        {
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            return Ok(self.make_token(TokenKind::DollarPlaceholder, start));
        }

        // Dollar-quoted string: $$...$$ or $tag$...$tag$.
        let tag_start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b == b'$' {
                break;
            }
            if b == b'_' || b.is_ascii_alphanumeric() {
                if self.pos == tag_start && b.is_ascii_digit() {
                    return Err(
                        self.error("invalid dollar-quote tag", Span::new(start, self.pos + 1))
                    );
                }
                self.pos += 1;
            } else {
                return Err(self.error("unexpected `$` in input", Span::new(start, self.pos)));
            }
        }

        if self.peek_byte() != Some(b'$') {
            return Err(self.error(
                "unterminated dollar-quote delimiter",
                Span::new(start, self.pos),
            ));
        }
        // Consume closing '$' of opening tag.
        self.pos += 1;
        let delim = &self.source[start..self.pos];
        let body = &self.source[self.pos..];
        let Some(rel_end) = body.find(delim) else {
            self.pos = self.source.len();
            return Err(self.error(
                "unterminated dollar-quoted string literal",
                Span::new(start, self.pos),
            ));
        };
        self.pos += rel_end + delim.len();
        Ok(self.make_token(TokenKind::DollarStringLiteral, start))
    }

    fn lex_number(&mut self, start: usize) -> Result<Token<'a>, SqlSyntaxError> {
        // Hex literal: 0x... / 0X...
        if self.bytes[start] == b'0' && matches!(self.peek_byte_at(1), Some(b'x' | b'X')) {
            self.pos += 2;
            let digits_start = self.pos;
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_hexdigit() || b == b'_' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos == digits_start {
                return Err(self.error("invalid hexadecimal literal", Span::new(start, self.pos)));
            }
            return Ok(self.make_token(TokenKind::HexLiteral, start));
        }

        let mut is_float = false;
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_digit() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }

        // Fractional part if followed by a digit (avoid eating `..`).
        if self.peek_byte() == Some(b'.')
            && self.peek_byte_at(1).is_some_and(|b| b.is_ascii_digit())
        {
            is_float = true;
            self.pos += 1;
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() || b == b'_' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }

        // Scientific notation exponent: e[+-]?digits
        if matches!(self.peek_byte(), Some(b'e' | b'E')) {
            let exp_pos = self.pos;
            self.pos += 1;
            if matches!(self.peek_byte(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let digits_start = self.pos;
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() || b == b'_' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos > digits_start {
                is_float = true;
            } else {
                self.pos = exp_pos;
            }
        }

        let kind = if is_float {
            TokenKind::FloatLiteral
        } else {
            TokenKind::IntLiteral
        };
        Ok(self.make_token(kind, start))
    }

    fn lex_ident_or_keyword(&mut self, start: usize) -> Token<'a> {
        while let Some(ch) = self.peek_char() {
            if ch == '_' || ch == '$' || ch.is_alphanumeric() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        let lexeme = &self.source[start..self.pos];
        let kind = TokenKind::lookup_keyword(lexeme).unwrap_or(TokenKind::Ident);
        Token::new(kind, lexeme, Span::new(start, self.pos))
    }

    fn lex_operator_or_punct(&mut self, start: usize, b: u8) -> Result<Token<'a>, SqlSyntaxError> {
        let next = self.peek_byte_at(1);
        let next2 = self.peek_byte_at(2);

        let (kind, len) = match (b, next, next2) {
            // 3-char operators.
            (b'-', Some(b'>'), Some(b'>')) => (TokenKind::LongArrow, 3),
            (b'<', Some(b'-'), Some(b'>')) => (TokenKind::DistanceL2, 3),
            (b'<', Some(b'='), Some(b'>')) => (TokenKind::DistanceCosine, 3),
            (b'<', Some(b'#'), Some(b'>')) => (TokenKind::DistanceInnerProduct, 3),

            // 2-char operators.
            (b'!', Some(b'='), _) => (TokenKind::NotEq, 2),
            (b'<', Some(b'>'), _) => (TokenKind::LtGt, 2),
            (b'<', Some(b'='), _) => (TokenKind::LtEq, 2),
            (b'>', Some(b'='), _) => (TokenKind::GtEq, 2),
            (b'|', Some(b'|'), _) => (TokenKind::Concat, 2),
            (b':', Some(b':'), _) => (TokenKind::DoubleColon, 2),
            (b'-', Some(b'>'), _) => (TokenKind::Arrow, 2),
            (b'@', Some(b'>'), _) => (TokenKind::Contains, 2),
            (b'<', Some(b'@'), _) => (TokenKind::ContainedBy, 2),

            // 1-char operators & punctuation.
            (b'+', _, _) => (TokenKind::Plus, 1),
            (b'-', _, _) => (TokenKind::Minus, 1),
            (b'*', _, _) => (TokenKind::Star, 1),
            (b'/', _, _) => (TokenKind::Slash, 1),
            (b'%', _, _) => (TokenKind::Percent, 1),
            (b'^', _, _) => (TokenKind::Caret, 1),
            (b'=', _, _) => (TokenKind::Eq, 1),
            (b'<', _, _) => (TokenKind::Lt, 1),
            (b'>', _, _) => (TokenKind::Gt, 1),
            (b'&', _, _) => (TokenKind::Ampersand, 1),
            (b'|', _, _) => (TokenKind::Pipe, 1),
            (b'#', _, _) => (TokenKind::Hash, 1),
            (b'~', _, _) => (TokenKind::Tilde, 1),
            (b'(', _, _) => (TokenKind::LParen, 1),
            (b')', _, _) => (TokenKind::RParen, 1),
            (b'[', _, _) => (TokenKind::LBracket, 1),
            (b']', _, _) => (TokenKind::RBracket, 1),
            (b',', _, _) => (TokenKind::Comma, 1),
            (b';', _, _) => (TokenKind::Semicolon, 1),
            (b'.', _, _) => (TokenKind::Dot, 1),
            (b':', _, _) => (TokenKind::Colon, 1),

            _ => {
                let ch = self.peek_char().unwrap_or('\0');
                let len = ch.len_utf8();
                self.pos += len;
                return Err(self.error(
                    format!("unexpected character `{}`", ch),
                    Span::new(start, self.pos),
                ));
            }
        };

        self.pos += len;
        Ok(self.make_token(kind, start))
    }
}

/// Splits a SQL string into individual statement slices separated by top-level `;` tokens.
///
/// Correctly ignores semicolons inside comments, single-quoted strings, dollar-quoted
/// strings, and double-quoted identifiers. Empty/whitespace-only segments are omitted.
pub fn split_statements(source: &str) -> Result<Vec<(Span, &str)>, SqlSyntaxError> {
    let mut lexer = Lexer::new(source);
    let mut statements = Vec::new();
    let mut stmt_start: Option<usize> = None;
    let mut last_end = 0usize;

    loop {
        let tok = lexer.next_token()?;
        match tok.kind {
            TokenKind::Semicolon => {
                if let Some(start) = stmt_start.take() {
                    let span = Span::new(start, last_end);
                    statements.push((span, span.slice(source)));
                }
            }
            TokenKind::Eof => {
                if let Some(start) = stmt_start.take() {
                    let span = Span::new(start, last_end);
                    statements.push((span, span.slice(source)));
                }
                break;
            }
            _ => {
                if stmt_start.is_none() {
                    stmt_start = Some(tok.span.start);
                }
                last_end = tok.span.end;
            }
        }
    }

    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexes_comments_and_nested_block_comments() {
        let sql = "-- line comment\nSELECT /* outer /* inner */ still outer */ 1;";
        let tokens = Lexer::new(sql).tokenize().unwrap();
        let kinds: Vec<_> = tokens.iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Select,
                TokenKind::IntLiteral,
                TokenKind::Semicolon
            ]
        );
    }

    #[test]
    fn lexes_dollar_strings_and_placeholders() {
        let sql = "SELECT $1, ?, $$hello; world$$, $tag$body$tag$";
        let tokens = Lexer::new(sql).tokenize().unwrap();
        assert_eq!(tokens[1].kind, TokenKind::DollarPlaceholder);
        assert_eq!(tokens[1].lexeme, "$1");
        assert_eq!(tokens[3].kind, TokenKind::QuestionPlaceholder);
        assert_eq!(tokens[5].kind, TokenKind::DollarStringLiteral);
        assert_eq!(tokens[7].kind, TokenKind::DollarStringLiteral);
    }

    #[test]
    fn lexes_multi_char_operators() {
        let sql = "|| :: -> ->> @> <@ <-> <=> <#> != <> <= >=";
        let tokens = Lexer::new(sql).tokenize().unwrap();
        let kinds: Vec<_> = tokens.iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Concat,
                TokenKind::DoubleColon,
                TokenKind::Arrow,
                TokenKind::LongArrow,
                TokenKind::Contains,
                TokenKind::ContainedBy,
                TokenKind::DistanceL2,
                TokenKind::DistanceCosine,
                TokenKind::DistanceInnerProduct,
                TokenKind::NotEq,
                TokenKind::LtGt,
                TokenKind::LtEq,
                TokenKind::GtEq,
            ]
        );
    }

    #[test]
    fn split_statements_respects_strings_and_comments() {
        let sql = "SELECT 'a;b'; /* ; */ SELECT $$c;d$$; -- ;\nSELECT 1";
        let stmts = split_statements(sql).unwrap();
        assert_eq!(stmts.len(), 3);
        assert_eq!(stmts[0].1, "SELECT 'a;b'");
        assert_eq!(stmts[1].1, "SELECT $$c;d$$");
        assert_eq!(stmts[2].1, "SELECT 1");
    }

    #[test]
    fn unterminated_block_comment_errors() {
        let err = Lexer::new("/* /* unclosed */").tokenize().unwrap_err();
        assert!(err.message.contains("unterminated block comment"));
    }
}
