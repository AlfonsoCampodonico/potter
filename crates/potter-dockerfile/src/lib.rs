//! potter's Dockerfile frontend. Pure: it reads no files and makes no requests.

mod error;
mod expand;
mod lower;
mod syntax;

pub use error::{LowerError, ParseError};
pub use lower::{BaseConfig, BaseConfigs, LowerOptions, Lowered, bases, lower};
pub use syntax::{Args, Dockerfile, Flag, Heredoc, Instruction, Keyword, parse};
