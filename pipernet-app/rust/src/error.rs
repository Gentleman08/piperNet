//! One error type for the whole program.
//!
//! Each variant maps to an HTTP status in `server.rs`.  Functions return
//! `Result<T>` and use `?` to pass errors up, which is Rust's replacement for
//! exceptions: the possibility of failure is visible in every signature.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    NotFound(String),
    Forbidden(String),
    Bad(String),
    Unreachable(String),
    Crypto(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::NotFound(m) | Error::Forbidden(m) | Error::Bad(m) | Error::Crypto(m) => write!(f, "{m}"),
            Error::Unreachable(m) => write!(f, "network unreachable: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<crate::middleout::Corrupt> for Error {
    fn from(_: crate::middleout::Corrupt) -> Self {
        Error::Bad("corrupt middle-out data".into())
    }
}
