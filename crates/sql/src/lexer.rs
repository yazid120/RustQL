use crate::error::ParseError;

/// A lexical token. Keywords are not distinguished: the parser recognizes them
/// (case-insensitively) among `Word`s. Words are returned as written.
#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// Unquoted identifier or keyword.
    Word(String),
    /// Backtick-quoted identifier, unescaped.
    QuotedIdent(String),
    /// Numeric literal, source text preserved (`"12"`, `"1.5e3"`, `".5"`).
    Number(String),
    /// String literal, unescaped.
    Str(String),
    Punct(&'static str),
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub tok: Tok,
    /// Byte offset of the token start.
    pub offset: usize,
    /// 1-based line.
    pub line: u32,
    /// 1-based column, counted in chars.
    pub col: u32,
}

struct Lexer<'a> {
    sql: &'a str,
    pos: usize,
    line: u32,
    col: u32,
}

impl Lexer<'_> {
    fn peek(&self) -> Option<char> {
        self.sql.get(self.pos..)?.chars().next()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.sql.get(self.pos..)?.chars().nth(n)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    fn bump_while(&mut self, f: impl Fn(char) -> bool) {
        while self.peek().is_some_and(&f) {
            self.bump();
        }
    }

    fn text_from(&self, start: usize) -> String {
        self.sql.get(start..self.pos).unwrap_or("").to_string()
    }

    fn error_at(&self, offset: usize, line: u32, col: u32) -> ParseError {
        ParseError::near(self.sql, offset, line, col)
    }

    /// Skips whitespace and comments. Errors on an unterminated `/* ... */`.
    fn skip_trivia(&mut self) -> Result<(), ParseError> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('#') => self.bump_while(|c| c != '\n'),
                Some('-')
                    if self.peek_at(1) == Some('-')
                        && self.peek_at(2).is_none_or(char::is_whitespace) =>
                {
                    self.bump_while(|c| c != '\n');
                }
                Some('/') if self.peek_at(1) == Some('*') => {
                    let (start, line, col) = (self.pos, self.line, self.col);
                    self.bump();
                    self.bump();
                    loop {
                        match self.bump() {
                            Some('*') if self.peek() == Some('/') => {
                                self.bump();
                                break;
                            }
                            Some(_) => {}
                            None => return Err(self.error_at(start, line, col)),
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn lex_number(&mut self) -> Tok {
        let start = self.pos;
        self.bump_while(|c| c.is_ascii_digit());
        if self.peek() == Some('.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
            self.bump_while(|c| c.is_ascii_digit());
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            let digit_at = match self.peek_at(1) {
                Some('+' | '-') => 2,
                _ => 1,
            };
            if self.peek_at(digit_at).is_some_and(|c| c.is_ascii_digit()) {
                for _ in 0..digit_at {
                    self.bump();
                }
                self.bump_while(|c| c.is_ascii_digit());
            }
        }
        Tok::Number(self.text_from(start))
    }

    fn lex_word(&mut self) -> Tok {
        let start = self.pos;
        self.bump();
        self.bump_while(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
        Tok::Word(self.text_from(start))
    }

    /// Lexes a backtick-quoted identifier; the cursor is on the opening backtick.
    fn lex_quoted_ident(&mut self) -> Result<Tok, ParseError> {
        let (start, line, col) = (self.pos, self.line, self.col);
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump() {
                Some('`') if self.peek() == Some('`') => {
                    self.bump();
                    out.push('`');
                }
                Some('`') => return Ok(Tok::QuotedIdent(out)),
                Some(c) => out.push(c),
                None => return Err(self.error_at(start, line, col)),
            }
        }
    }

    /// Lexes a string literal; the cursor is on the opening quote.
    fn lex_string(&mut self) -> Result<Tok, ParseError> {
        let (start, line, col) = (self.pos, self.line, self.col);
        let quote = self.bump().unwrap_or('\'');
        let mut out = String::new();
        loop {
            match self.bump() {
                Some(c) if c == quote => {
                    if self.peek() == Some(quote) {
                        self.bump();
                        out.push(quote);
                    } else {
                        return Ok(Tok::Str(out));
                    }
                }
                Some('\\') => match self.bump() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('0') => out.push('\0'),
                    // As in MySQL, `\%` and `\_` keep the backslash so LIKE
                    // still sees an escaped wildcard.
                    Some(c @ ('%' | '_')) => {
                        out.push('\\');
                        out.push(c);
                    }
                    Some(c) => out.push(c),
                    None => return Err(self.error_at(start, line, col)),
                },
                Some(c) => out.push(c),
                None => return Err(self.error_at(start, line, col)),
            }
        }
    }

    /// Lexes an operator or punctuation token, longest match first.
    fn lex_punct(&mut self) -> Option<Tok> {
        const MULTI: [&str; 7] = ["<=>", "<=", "<>", "!=", ">=", "||", "&&"];
        const SINGLE: [&str; 13] = [
            "(", ")", ",", ";", ".", "*", "+", "-", "/", "%", "=", "<", ">",
        ];
        let rest = self.sql.get(self.pos..)?;
        let p = MULTI
            .iter()
            .chain(SINGLE.iter())
            .find(|p| rest.starts_with(**p))?;
        for _ in 0..p.len() {
            self.bump();
        }
        Some(Tok::Punct(p))
    }

    fn next_token(&mut self) -> Result<Token, ParseError> {
        self.skip_trivia()?;
        let (offset, line, col) = (self.pos, self.line, self.col);
        let tok = match self.peek() {
            None => Tok::Eof,
            Some(c) if c.is_ascii_digit() => self.lex_number(),
            Some('.') if self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) => self.lex_number(),
            Some(c) if c.is_ascii_alphabetic() || c == '_' => self.lex_word(),
            Some('`') => self.lex_quoted_ident()?,
            Some('\'' | '"') => self.lex_string()?,
            Some(_) => match self.lex_punct() {
                Some(t) => t,
                None => return Err(self.error_at(offset, line, col)),
            },
        };
        Ok(Token {
            tok,
            offset,
            line,
            col,
        })
    }
}

/// Splits `sql` into tokens. The result always ends with `Tok::Eof`.
pub fn tokenize(sql: &str) -> Result<Vec<Token>, ParseError> {
    let mut lx = Lexer {
        sql,
        pos: 0,
        line: 1,
        col: 1,
    };
    let mut out = Vec::new();
    loop {
        let t = lx.next_token()?;
        let eof = t.tok == Tok::Eof;
        out.push(t);
        if eof {
            return Ok(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(sql: &str) -> Vec<Tok> {
        tokenize(sql).unwrap().into_iter().map(|t| t.tok).collect()
    }

    fn w(s: &str) -> Tok {
        Tok::Word(s.to_string())
    }

    fn n(s: &str) -> Tok {
        Tok::Number(s.to_string())
    }

    #[test]
    fn lexes_select() {
        assert_eq!(
            toks("SELECT a, `b c` FROM t;"),
            vec![
                w("SELECT"),
                w("a"),
                Tok::Punct(","),
                Tok::QuotedIdent("b c".into()),
                w("FROM"),
                w("t"),
                Tok::Punct(";"),
                Tok::Eof
            ]
        );
    }

    #[test]
    fn string_escapes() {
        assert_eq!(toks("'it''s'"), vec![Tok::Str("it's".into()), Tok::Eof]);
        assert_eq!(toks(r#""a\nb""#), vec![Tok::Str("a\nb".into()), Tok::Eof]);
        assert_eq!(toks(r"'\\'"), vec![Tok::Str("\\".into()), Tok::Eof]);
        // `\%` and `\_` keep their backslash; `\\%` is one backslash then `%`.
        assert_eq!(toks(r"'\%\_'"), vec![Tok::Str(r"\%\_".into()), Tok::Eof]);
        assert_eq!(toks(r"'\\%'"), vec![Tok::Str(r"\%".into()), Tok::Eof]);
        assert_eq!(toks(r"'\x'"), vec![Tok::Str("x".into()), Tok::Eof]);
    }

    #[test]
    fn numbers() {
        assert_eq!(
            toks("1 2.5 1.5e3 .5"),
            vec![n("1"), n("2.5"), n("1.5e3"), n(".5"), Tok::Eof]
        );
    }

    #[test]
    fn dot_after_identifier_is_punct() {
        assert_eq!(
            toks("t.col"),
            vec![w("t"), Tok::Punct("."), w("col"), Tok::Eof]
        );
    }

    #[test]
    fn comments_skipped() {
        assert_eq!(
            toks("1 -- x\n# y\n/* z */ 2"),
            vec![n("1"), n("2"), Tok::Eof]
        );
        assert_eq!(
            toks("1--2"),
            vec![n("1"), Tok::Punct("-"), Tok::Punct("-"), n("2"), Tok::Eof]
        );
    }

    #[test]
    fn multi_char_ops() {
        assert_eq!(
            toks("<=> <= <> != >= ||"),
            vec![
                Tok::Punct("<=>"),
                Tok::Punct("<="),
                Tok::Punct("<>"),
                Tok::Punct("!="),
                Tok::Punct(">="),
                Tok::Punct("||"),
                Tok::Eof
            ]
        );
    }

    #[test]
    fn positions() {
        let t = tokenize("SELECT 1\n  FROM").unwrap();
        let from = &t[2];
        assert_eq!(from.tok, w("FROM"));
        assert_eq!((from.line, from.col, from.offset), (2, 3, 11));
    }

    #[test]
    fn unterminated_string_errors() {
        let e = tokenize("'abc").unwrap_err();
        assert!(e.message.contains("near ''abc' at line 1"), "{e}");
    }

    #[test]
    fn near_text_is_empty_at_end_and_truncated() {
        let e = ParseError::near("abc", 3, 1, 4);
        assert!(e.message.contains("near '' at line 1"));
        let long = "é".repeat(100);
        let e = ParseError::near(&long, 0, 1, 1);
        assert!(e.message.contains(&format!("near '{}' at", "é".repeat(80))));
    }

    #[test]
    fn unexpected_char_errors() {
        let e = tokenize("select @x").unwrap_err();
        assert!(e.message.contains("near '@x' at line 1"), "{e}");
        assert_eq!((e.line, e.col), (1, 8));
    }
}
