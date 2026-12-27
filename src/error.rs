use std::fmt;

#[derive(Debug)]
pub enum Error {
    Config(String),
    Imap(String),
    Send(String),
    Cli(String),
    Io(String),
}

impl Error {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Cli(_) => 2,
            Self::Config(_) | Self::Imap(_) | Self::Send(_) | Self::Io(_) => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(message)
            | Self::Imap(message)
            | Self::Send(message)
            | Self::Cli(message)
            | Self::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
