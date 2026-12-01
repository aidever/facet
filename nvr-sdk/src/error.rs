/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::fmt;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The server refused or failed the request.
    Server(String),
    Timeout,
    /// The connection to the server is gone.
    Disconnected,
    /// The server is older than this library (no control connection).
    Unsupported(String),
    NotFound(String),
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Server(e) => write!(f, "server: {e}"),
            Error::Timeout => write!(f, "the server did not answer in time"),
            Error::Disconnected => write!(f, "the connection to the server was lost"),
            Error::Unsupported(e) | Error::NotFound(e) | Error::Invalid(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Invalid(e.to_string())
    }
}

impl Error {
    /// A short machine-readable kind, for APIs.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Io(_) => "io",
            Error::Server(_) => "server",
            Error::Timeout => "timeout",
            Error::Disconnected => "disconnected",
            Error::Unsupported(_) => "unsupported",
            Error::NotFound(_) => "not_found",
            Error::Invalid(_) => "invalid",
        }
    }
}
