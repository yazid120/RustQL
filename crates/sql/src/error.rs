use std::fmt;

/// Maximum number of characters of the remaining input quoted in an error message.
const NEAR_MAX_CHARS: usize = 80;

/// A lexer or parser error, worded after MySQL's syntax error (error 1064).
#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    pub message: String,
    /// 1-based line of the offending token.
    pub line: u32,
    /// 1-based column (in chars) of the offending token.
    pub col: u32,
}

impl ParseError {
    /// Builds the standard syntax error for the input starting at byte `offset`.
    /// At (or past) the end of input the quoted text is empty.
    pub fn near(sql: &str, offset: usize, line: u32, col: u32) -> ParseError {
        let rest = sql.get(offset..).unwrap_or("");
        let end = rest
            .char_indices()
            .nth(NEAR_MAX_CHARS)
            .map_or(rest.len(), |(i, _)| i);
        ParseError {
            message: format!(
                "You have an error in your SQL syntax; check the manual that corresponds to \
                 your RustQL server version for the right syntax to use near '{}' at line {line}",
                rest.get(..end).unwrap_or("")
            ),
            line,
            col,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}
