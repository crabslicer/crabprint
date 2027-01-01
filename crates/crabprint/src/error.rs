use std::{fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The address, the key or the file's name can't be used. Nothing was sent.
    Setup(String),

    /// No connection to the printer. Nothing was sent.
    Unreachable(String),

    /// The connection was lost or the answer took too long. What was asked for may still have happened.
    NoAnswer(String),

    /// The printer wants a key or a password, or another one: also when it may not do this.
    Key,

    /// The printer is already printing, or is printing the file that would be replaced.
    Busy,

    /// The file to start is not on the printer.
    Missing,

    /// The printer can't print now, with its own words for why.
    NotReady(String),

    /// The printer said no.
    Refused { status: u16, message: String },

    /// The answer is not what this kind of printer gives: something else may be at the address.
    Unexpected(String),

    /// The file to send can't be read.
    File(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Setup(why) => f.write_str(why),
            Self::Unreachable(why) => write!(f, "the printer can't be reached: {why}"),
            Self::NoAnswer(why) => write!(f, "the printer did not answer, and may have done it anyway: {why}"),
            Self::Key => f.write_str("the printer wants a key or a password, or another one"),
            Self::Busy => f.write_str("the printer is already printing"),
            Self::Missing => f.write_str("the file is not on the printer"),
            Self::NotReady(why) => write!(f, "the printer is not ready: {why}"),
            Self::Refused { status, message } => write!(f, "the printer said no ({status}): {message}"),
            Self::Unexpected(why) => write!(f, "this does not answer like the printer it should be: {why}"),
            Self::File(error) => write!(f, "the file can't be read: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            _ => None,
        }
    }
}
