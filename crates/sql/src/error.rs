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
    /// Set when the input is valid MySQL that RustQL does not support yet
    /// (e.g. `RIGHT JOIN`): the name of the feature, reported by the engine
    /// as error 1235 instead of a syntax error.
    pub unsupported: Option<&'static str>,
    /// Set when the statement parsed but is refused with a specific MySQL
    /// error instead of a syntax error (e.g. 1193 for `SET` of an unknown
    /// variable); `message` is then that error's text without its code.
    pub code: Option<u16>,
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
            unsupported: None,
            code: None,
        }
    }

    /// An error reported as MySQL error `code` with `message`.
    pub fn coded(code: u16, message: String, line: u32, col: u32) -> ParseError {
        ParseError {
            message,
            line,
            col,
            unsupported: None,
            code: Some(code),
        }
    }

    /// An error for valid but unsupported syntax: `feature` names it (e.g.
    /// `RIGHT JOIN`). The message is the 1235 text without its code.
    pub fn unsupported(feature: &'static str, line: u32, col: u32) -> ParseError {
        ParseError {
            message: format!("This version of RustQL doesn't yet support '{feature}'"),
            line,
            col,
            unsupported: Some(feature),
            code: None,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}
