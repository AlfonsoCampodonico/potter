//! potter's Dockerfile frontend. Pure: it reads no files and makes no requests.

mod error;
// Consumed by lowering (next task); unused until then.
#[allow(dead_code)]
mod expand;
mod syntax;

pub use error::ParseError;
pub use syntax::{Args, Dockerfile, Flag, Heredoc, Instruction, Keyword, parse};
