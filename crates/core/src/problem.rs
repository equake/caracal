use nvr_device::{Error, Fault};

/// Why something does not work, for the interface to put into words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Auth,
    Timeout,
    Unsupported,
    /// The device closed the connection.
    Ended,
    Connection(String),
    /// To this user.
    Forbidden,
    NoCamera,
    /// The recorder cannot reach it.
    CameraOffline,
    /// The device of the channel was removed.
    Vacant,
    /// The cloud does not know the device, or it is not connected to it.
    NotInCloud,
    /// Someone else changed it in the meantime.
    Outdated,
    /// The device did not apply a change.
    Ignored,
    /// There is no copy of the old settings, so nothing was changed.
    NotKept(String),
    BadText(Fault),
    /// Damaged, or of another kind of device.
    WrongCopy,
    /// Another recording of the camera is not over.
    Busy,
    /// It sent nothing to show for a recording.
    NoRecording,
    Other(String),
}

impl From<&Error> for Problem {
    fn from(e: &Error) -> Self {
        match e {
            Error::Auth => Self::Auth,
            Error::Timeout(_) => Self::Timeout,
            Error::Unsupported => Self::Unsupported,
            Error::Io(e) => Self::Connection(e.to_string()),
            Error::Forbidden => Self::Forbidden,
            Error::NoCamera => Self::NoCamera,
            Error::CameraOffline => Self::CameraOffline,
            Error::Vacant => Self::Vacant,
            Error::Busy => Self::Busy,
            Error::NotInCloud => Self::NotInCloud,
            Error::Outdated => Self::Outdated,
            Error::Ignored => Self::Ignored,
            Error::NotKept(e) => Self::NotKept(e.to_string()),
            Error::BadText(f) => Self::BadText(f.clone()),
            Error::WrongCopy => Self::WrongCopy,
            Error::Protocol(e) => Self::Other(e.clone()),
        }
    }
}
