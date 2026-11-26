//! `wasite` for this target. The crate reads the user and host names through
//! WASI preview 2 (`wasi:cli/environment`), which a preview 1 module cannot
//! import. The same names are in the process environment, so they are read
//! from there. `whoami` calls this to find the default user name of a
//! database connection.

use std::num::NonZeroU16;

/// Type alias for [`Result`](core::result::Result)
pub type Result<T = (), E = Error> = core::result::Result<T, E>;

/// A Wasite Error
#[derive(Debug)]
pub struct Error(());

/// The language preferences of the [`User`]
#[derive(Debug)]
#[non_exhaustive]
pub struct Languages(String);

impl Languages {
    fn parse_all(&self) -> impl Iterator<Item = &str> {
        self.0.split(':')
    }

    /// Get language list for collation.
    pub fn collation(&self) -> impl Iterator<Item = &str> {
        self.parse_all().filter_map(|l| l.strip_prefix("Collation="))
    }

    /// Get language list for character classes.
    pub fn char_class(&self) -> impl Iterator<Item = &str> {
        self.parse_all().filter_map(|l| l.strip_prefix("CharClass="))
    }

    /// Get language list for monetary values.
    pub fn monetary(&self) -> impl Iterator<Item = &str> {
        self.parse_all().filter_map(|l| l.strip_prefix("Monetary="))
    }

    /// Get language list for messages.
    pub fn message(&self) -> impl Iterator<Item = &str> {
        self.parse_all().filter_map(|l| l.strip_prefix("Message="))
    }

    /// Get language list for numeric values.
    pub fn numeric(&self) -> impl Iterator<Item = &str> {
        self.parse_all().filter_map(|l| l.strip_prefix("Numeric="))
    }

    /// Get language list for time.
    pub fn time(&self) -> impl Iterator<Item = &str> {
        self.parse_all().filter_map(|l| l.strip_prefix("Time="))
    }

    /// Get language list for other.
    pub fn other(&self) -> impl Iterator<Item = &str> {
        self.parse_all().filter(|l| !l.is_empty() && !l.contains('='))
    }
}

/// The `User` part of the [`Environment`]
#[derive(Debug)]
#[non_exhaustive]
pub struct User {
    /// The username of the current user
    pub username: String,
    /// The user's preferred languages
    pub langs: Languages,
}

/// The `Host` part of the [`Environment`]
#[derive(Debug)]
#[non_exhaustive]
pub struct Host {
    /// The pretty name of the host device
    pub name: String,
    /// The hostname of the host device
    pub hostname: String,
    /// The IANA TZDB identifier for the timezone (ex: `America/New_York`)
    pub timezone: String,
}

/// Information from environment variables
#[derive(Debug)]
#[non_exhaustive]
pub struct Environment {
    /// Information about the user
    pub user: User,
    /// Information about the host device
    pub host: Host,
}

/// Dimensions of the terminal of [`State`]
#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub struct Dimensions {
    /// Width of the terminal
    pub width: NonZeroU16,
    /// Height of the terminal
    pub height: NonZeroU16,
}

/// Position of cursor of [`State`]
#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub struct Cursor {
    /// Column of the cursor
    pub column: NonZeroU16,
    /// Line of the cursor
    pub line: NonZeroU16,
}

/// Terminal state
#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub struct State {
    /// Dimensions of the terminal
    pub dimensions: Dimensions,
    /// Position of cursor
    pub cursor: Cursor,
}

/// Get environment variable information
pub fn environment() -> Environment {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    Environment {
        user: User {
            username: var("USER"),
            langs: Languages(var("LANGS")),
        },
        host: Host {
            name: var("NAME"),
            hostname: var("HOSTNAME"),
            timezone: var("TZ"),
        },
    }
}

/// Get terminal state. A server program has no terminal.
pub fn state() -> Result<State> {
    Err(Error(()))
}

/// Terminal commands
#[non_exhaustive]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[allow(variant_size_differences)]
pub enum Command<'a> {
    /// Clear the screen
    Clear,
    /// Flash the screen
    Alert,
    /// Turn raw mode on or off
    Raw(bool),
    /// Set the terminal title
    Title(&'a str),
    /// Turn alternate screen on or off (doesn't scroll)
    Screen(bool),
}

/// Execute terminal commands. There is no terminal to run them on.
pub fn execute(_commands: &[Command<'_>]) -> Result {
    Err(Error(()))
}
