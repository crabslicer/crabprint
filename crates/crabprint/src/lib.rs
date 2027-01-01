//! Talks to 3D printers: sends files, starts prints and follows them.
//!
//! ```no_run
//! # async fn example() -> crabprint::Result<()> {
//! use crabprint::{Connection, Printer, Upload};
//!
//! let printer = Printer::new(Connection::moonraker("192.168.1.50").key("the API key"))?;
//! let sent = printer.upload(Upload::file("bracket.gcode", "out/bracket.gcode")).await?;
//! printer.start(&sent).await?;
//! println!("{:?}", printer.status().await?);
//! # Ok(())
//! # }
//! ```
//!
//! Nothing is saved: the address and the key come from the caller, and are never written to a file or a log. To stop a
//! call, drop its future.

mod error;
mod http;
mod moonraker;
mod status;
mod upload;
mod watch;

#[cfg(feature = "blocking")]
pub mod blocking;

use std::fmt;
use std::time::Duration;

pub use error::{Error, Result};
pub use status::{State, Status, Temperature};
pub use upload::{Upload, Uploaded};
pub use watch::Watch;

use moonraker::Moonraker;

/// The software that answers for a printer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Kind {
    /// Moonraker, in front of Klipper.
    Moonraker,
}

/// Where a printer is, and how to get in.
#[derive(Clone)]
pub struct Connection {
    kind: Kind,
    address: String,
    key: Option<String>,
    patience: Duration,
}

impl Connection {
    /// A printer with Moonraker. The address is a host name or an IP address, with a port if it needs one, or a whole
    /// `http://` or `https://` address. Moonraker itself listens on port 7125; Mainsail and Fluidd pass it on at port 80.
    pub fn moonraker(address: impl Into<String>) -> Self {
        Self { kind: Kind::Moonraker, address: address.into(), key: None, patience: Duration::from_secs(10) }
    }

    /// The API key, if the printer asks for one.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// How long to wait for a connection or an answer: 10 seconds, if not set. Starting, pausing, resuming and canceling
    /// get at least a minute, for the printer may first finish a move. An upload may take as long as it moves forward.
    pub fn patience(mut self, patience: Duration) -> Self {
        self.patience = patience;
        self
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Connection")
            .field("kind", &self.kind)
            .field("address", &self.address)
            .field("key", &self.key.as_ref().map(|_| "(hidden)"))
            .field("patience", &self.patience)
            .finish()
    }
}

/// What a printer can be asked to do. What it can't do gives an error when asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Abilities {
    pub upload: bool,
    pub start: bool,
    pub pause: bool,
    pub resume: bool,
    pub cancel: bool,
}

/// What a printer says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Info {
    pub kind: Kind,
    /// Its name on the network.
    pub name: Option<String>,
    /// The version of the software that answers.
    pub version: Option<String>,
    /// Whether it can print now, as far as its software knows.
    pub ready: bool,
}

/// One printer. Cloning it is cheap, and the clones share their connections.
#[derive(Debug, Clone)]
pub struct Printer {
    kind: Kind,
    moonraker: Moonraker,
}

impl Printer {
    /// Checks the connection's settings, but does not contact the printer: see [`Printer::info`].
    pub fn new(connection: Connection) -> Result<Self> {
        Ok(Self { kind: connection.kind, moonraker: Moonraker::new(connection)? })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn abilities(&self) -> Abilities {
        match self.kind {
            Kind::Moonraker => Abilities { upload: true, start: true, pause: true, resume: true, cancel: true },
        }
    }

    /// Asks the printer who it is, which also tests the address and the key.
    pub async fn info(&self) -> Result<Info> {
        self.moonraker.info().await
    }

    pub async fn status(&self) -> Result<Status> {
        self.moonraker.status().await
    }

    /// Sends a file to the printer, and does not start it. A file there with the same name is replaced.
    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        self.moonraker.upload(upload).await
    }

    /// Starts a file that is on the printer, unless it is busy.
    ///
    /// This is never tried twice. After [`Error::NoAnswer`] the print may have started: look at [`Printer::status`]
    /// before you start it again.
    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        self.moonraker.start(file).await
    }

    pub async fn pause(&self) -> Result<()> {
        self.moonraker.command("pause").await
    }

    pub async fn resume(&self) -> Result<()> {
        self.moonraker.command("resume").await
    }

    pub async fn cancel(&self) -> Result<()> {
        self.moonraker.command("cancel").await
    }

    /// Follows the printer, looking this often.
    pub fn watch(&self, every: Duration) -> Watch {
        Watch::new(self.clone(), every)
    }
}
