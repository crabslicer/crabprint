//! Talks to 3D printers: sends files, starts prints and follows them.
//!
//! ```no_run
//! # #[cfg(feature = "moonraker")]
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
//!
//! Each printer's software has a feature of its own, and all of them are on by default. The feature `blocking` adds the
//! same calls without async.

#[cfg(not(any(feature = "moonraker", feature = "octoprint")))]
compile_error!("crabprint needs the feature of at least one printer's software: moonraker or octoprint");

mod error;
mod http;
#[cfg(feature = "moonraker")]
mod moonraker;
#[cfg(feature = "octoprint")]
mod octoprint;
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

/// The software that answers for a printer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Kind {
    /// Moonraker, in front of Klipper.
    #[cfg(feature = "moonraker")]
    Moonraker,
    #[cfg(feature = "octoprint")]
    OctoPrint,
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
    #[cfg(feature = "moonraker")]
    pub fn moonraker(address: impl Into<String>) -> Self {
        Self::to(Kind::Moonraker, address.into())
    }

    /// A printer with OctoPrint, which always wants a key. The address is as for [`Connection::moonraker`]. OctoPrint
    /// itself listens on port 5000; on OctoPi it is at port 80.
    #[cfg(feature = "octoprint")]
    pub fn octoprint(address: impl Into<String>) -> Self {
        Self::to(Kind::OctoPrint, address.into())
    }

    fn to(kind: Kind, address: String) -> Self {
        Self { kind, address, key: None, patience: Duration::from_secs(10) }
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
    system: System,
}

#[derive(Debug, Clone)]
enum System {
    #[cfg(feature = "moonraker")]
    Moonraker(moonraker::Moonraker),
    #[cfg(feature = "octoprint")]
    OctoPrint(octoprint::OctoPrint),
}

impl Printer {
    /// Checks the connection's settings, but does not contact the printer: see [`Printer::info`].
    pub fn new(connection: Connection) -> Result<Self> {
        let kind = connection.kind;

        let system = match kind {
            #[cfg(feature = "moonraker")]
            Kind::Moonraker => System::Moonraker(moonraker::Moonraker::new(connection)?),
            #[cfg(feature = "octoprint")]
            Kind::OctoPrint => System::OctoPrint(octoprint::OctoPrint::new(connection)?),
        };

        Ok(Self { kind, system })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn abilities(&self) -> Abilities {
        match self.kind {
            #[cfg(feature = "moonraker")]
            Kind::Moonraker => Abilities { upload: true, start: true, pause: true, resume: true, cancel: true },
            #[cfg(feature = "octoprint")]
            Kind::OctoPrint => Abilities { upload: true, start: true, pause: true, resume: true, cancel: true },
        }
    }

    /// Asks the printer who it is, which also tests the address and the key.
    pub async fn info(&self) -> Result<Info> {
        match &self.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker(printer) => printer.info().await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint(printer) => printer.info().await,
        }
    }

    pub async fn status(&self) -> Result<Status> {
        match &self.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker(printer) => printer.status().await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint(printer) => printer.status().await,
        }
    }

    /// Sends a file to the printer, and does not start it. A file there with the same name is replaced.
    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        match &self.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker(printer) => printer.upload(upload).await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint(printer) => printer.upload(upload).await,
        }
    }

    /// Starts a file that is on the printer, unless it is busy.
    ///
    /// This is never tried twice. After [`Error::NoAnswer`] the print may have started: look at [`Printer::status`]
    /// before you start it again.
    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        match &self.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker(printer) => printer.start(file).await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint(printer) => printer.start(file).await,
        }
    }

    pub async fn pause(&self) -> Result<()> {
        match &self.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker(printer) => printer.pause().await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint(printer) => printer.pause().await,
        }
    }

    /// Goes on after a pause. Right after [`Printer::pause`] the printer may still be on its way there, which can give
    /// [`Error::NotReady`]: wait until the status is [`State::Paused`].
    pub async fn resume(&self) -> Result<()> {
        match &self.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker(printer) => printer.resume().await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint(printer) => printer.resume().await,
        }
    }

    pub async fn cancel(&self) -> Result<()> {
        match &self.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker(printer) => printer.cancel().await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint(printer) => printer.cancel().await,
        }
    }

    /// Follows the printer, looking this often.
    pub fn watch(&self, every: Duration) -> Watch {
        Watch::new(self.clone(), every)
    }
}
