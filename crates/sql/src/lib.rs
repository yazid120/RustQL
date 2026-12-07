//! SQL front end for RustQL: lexer (and, later, AST and parser). No dependencies.

pub mod error;
pub mod lexer;

pub use error::ParseError;
pub use lexer::{Tok, Token, tokenize};
