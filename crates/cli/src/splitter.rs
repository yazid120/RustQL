//! Splits a stream of input lines into SQL statements.
//!
//! The splitter keeps its lexical state between lines, so a newline inside a
//! quoted string stays part of the string and a `/* */` comment may span lines.
//! Comments are dropped from the buffered text; the engine never needs them.

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    /// Inside a quoted string or identifier, with its quote character.
    Quoted(char),
    LineComment,
    BlockComment,
}

pub struct StatementSplitter {
    buf: String,
    state: State,
}

impl StatementSplitter {
    pub fn new() -> Self {
        StatementSplitter {
            buf: String::new(),
            state: State::Normal,
        }
    }

    /// Feeds one input line (without its line terminator) and returns every
    /// statement completed by it, trimmed and without the `;`.
    pub fn push_line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let chars: Vec<char> = line.chars().chain(std::iter::once('\n')).collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let next = chars.get(i + 1).copied();
            match self.state {
                State::Normal => match c {
                    ';' => {
                        let stmt = self.buf.trim();
                        if !stmt.is_empty() {
                            out.push(stmt.to_string());
                        }
                        self.buf.clear();
                    }
                    '\'' | '"' | '`' => {
                        self.buf.push(c);
                        self.state = State::Quoted(c);
                    }
                    '#' => self.state = State::LineComment,
                    '-' if next == Some('-')
                        && matches!(chars.get(i + 2), Some(' ' | '\t' | '\n')) =>
                    {
                        self.state = State::LineComment;
                        i += 1;
                    }
                    '/' if next == Some('*') => {
                        self.state = State::BlockComment;
                        i += 1;
                    }
                    _ => self.buf.push(c),
                },
                State::Quoted(q) => {
                    self.buf.push(c);
                    if c == '\\' && q != '`' {
                        if let Some(n) = next {
                            self.buf.push(n);
                            i += 1;
                        }
                    } else if c == q {
                        // A doubled quote closes and immediately reopens.
                        self.state = State::Normal;
                    }
                }
                State::LineComment => {
                    if c == '\n' {
                        self.buf.push('\n');
                        self.state = State::Normal;
                    }
                }
                State::BlockComment => {
                    if c == '*' && next == Some('/') {
                        self.buf.push(' ');
                        self.state = State::Normal;
                        i += 1;
                    }
                }
            }
            i += 1;
        }
        out
    }

    /// True when nothing but whitespace is pending outside any string.
    pub fn is_empty(&self) -> bool {
        self.state == State::Normal && self.buf.trim().is_empty()
    }

    /// Returns the unterminated rest of the input (at end of input), if any.
    pub fn finish(&mut self) -> Option<String> {
        let stmt = self.buf.trim().to_string();
        self.buf.clear();
        self.state = State::Normal;
        if stmt.is_empty() { None } else { Some(stmt) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(s: &mut StatementSplitter, input: &str) -> Vec<String> {
        input.split('\n').flat_map(|l| s.push_line(l)).collect()
    }

    #[test]
    fn splitter_ignores_semicolons_in_strings_and_comments() {
        let mut s = StatementSplitter::new();
        let input = "SELECT 'a;b', \"c;d\", `e;f`, 'it''s;'; -- x; y\nSELECT 2 /* ; */; # z;\nSELECT 'a\\';b';";
        assert_eq!(
            feed(&mut s, input),
            vec![
                "SELECT 'a;b', \"c;d\", `e;f`, 'it''s;'",
                "SELECT 2",
                "SELECT 'a\\';b'",
            ]
        );
        assert!(s.is_empty());
    }

    #[test]
    fn splitter_dashes_without_space_are_not_a_comment() {
        let mut s = StatementSplitter::new();
        assert_eq!(s.push_line("SELECT 1--1;"), vec!["SELECT 1--1"]);
    }

    #[test]
    fn splitter_multi_line() {
        let mut s = StatementSplitter::new();
        assert!(s.push_line("SELECT").is_empty());
        assert!(!s.is_empty());
        assert_eq!(s.push_line("1;"), vec!["SELECT\n1"]);
        assert!(s.is_empty());
    }

    #[test]
    fn splitter_newline_inside_string_is_kept() {
        let mut s = StatementSplitter::new();
        assert!(s.push_line("SELECT 'a").is_empty());
        assert!(!s.is_empty());
        assert_eq!(s.push_line("b';"), vec!["SELECT 'a\nb'"]);
    }

    #[test]
    fn splitter_two_per_line() {
        let mut s = StatementSplitter::new();
        assert_eq!(
            s.push_line("SELECT 1; SELECT 2;;  SELECT 3"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert_eq!(s.finish(), Some("SELECT 3".to_string()));
        assert_eq!(s.finish(), None);
    }

    #[test]
    fn splitter_comment_only_is_empty() {
        let mut s = StatementSplitter::new();
        assert!(s.push_line("-- hello").is_empty());
        assert!(s.is_empty());
    }
}
