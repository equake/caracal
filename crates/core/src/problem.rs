use nvr_device::Error;

/// Why something does not work, for the interface to put into words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Auth,
    Timeout,
    Unsupported,
    /// The device closed the connection.
    Ended,
    Connection(String),
    Other(String),
}

impl From<&Error> for Problem {
    fn from(e: &Error) -> Self {
        match e {
            Error::Auth => Self::Auth,
            Error::Timeout(_) => Self::Timeout,
            Error::Unsupported => Self::Unsupported,
            Error::Io(e) => Self::Connection(e.to_string()),
            Error::Protocol(e) => Self::Other(e.clone()),
        }
    }
}
