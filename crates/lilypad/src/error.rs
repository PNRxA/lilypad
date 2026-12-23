use std::fmt;

/// Why something did not work. `Display` is a plain sentence to show to players.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The configured server address makes no sense.
    BadServerAddress,
    /// The lilypad server does not answer.
    ServerUnreachable,
    /// Something answers, but it is not the server whose key is in the address.
    ServerNotTrusted,
    /// The server has all the games it can take.
    ServerFull,
    /// Asked too often.
    TooManyAttempts,
    /// Not a code at all, before asking anyone.
    BadCode,
    CodeNotFound,
    WrongGame,
    VersionMismatch {
        /// The version of the host.
        host: String,
    },
    HostFull,
    /// The host closed the game, or was lost.
    HostGone,
    /// The host exists but could not be reached in time.
    TimedOut,
    /// Something on this computer: a port, a file. The text is technical.
    Local(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Error::BadServerAddress => "The online server address in the settings is not valid.",
            Error::ServerUnreachable => {
                "The online server can't be reached. Check your internet connection and try again."
            }
            Error::ServerNotTrusted => {
                "The online server is not the one this game expects. Update the game or check the server address."
            }
            Error::ServerFull => "The online server is full right now. Try again later.",
            Error::TooManyAttempts => "Too many attempts. Wait a minute and try again.",
            Error::BadCode => "That is not a valid code. Codes look like 7K3M-QX9D.",
            Error::CodeNotFound => {
                "No game with that code is online. Check the code, and that your friend's game is still open."
            }
            Error::WrongGame => "That code belongs to a different game.",
            Error::VersionMismatch { host } => {
                return write!(
                    f,
                    "Your friend's game has a different version ({host}). Both of you need the same one."
                );
            }
            Error::HostFull => "That game is full.",
            Error::HostGone => "The host has closed the game or lost their connection.",
            Error::TimedOut => "The host could not be reached. Try again in a moment.",
            Error::Local(why) => return write!(f, "Something went wrong on this computer: {why}"),
        })
    }
}

impl std::error::Error for Error {}
