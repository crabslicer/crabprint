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

#[cfg(not(any(feature = "moonraker", feature = "octoprint", feature = "prusalink")))]
compile_error!("crabprint needs the feature of at least one printer's software: moonraker, octoprint or prusalink");

mod error;
mod http;
#[cfg(feature = "moonraker")]
mod moonraker;
#[cfg(feature = "octoprint")]
mod octoprint;
#[cfg(feature = "prusalink")]
mod prusalink;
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

    /// PrusaLink, in Prusa's printers.
    #[cfg(feature = "prusalink")]
    PrusaLink,
}

/// Where a printer is, and how to get in.
#[derive(Clone)]
pub struct Connection {
    kind: Kind,
    address: String,
    key: Option<String>,
    patience: Duration,

    #[cfg(feature = "prusalink")]
    login: Option<Login>,

    #[cfg(feature = "prusalink")]
    storage: Option<String>,
}

#[cfg(feature = "prusalink")]
#[derive(Clone)]
struct Login {
    user: String,
    password: String,
}

#[cfg(feature = "prusalink")]
impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("(hidden)")
    }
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

    /// A Prusa printer on the local network, with PrusaLink switched on in its settings. It wants a
    /// [`login`](Connection::login) or a [`key`](Connection::key), which are in the same place. The address is as for
    /// [`Connection::moonraker`].
    #[cfg(feature = "prusalink")]
    pub fn prusalink(address: impl Into<String>) -> Self {
        Self::to(Kind::PrusaLink, address.into())
    }

    fn to(kind: Kind, address: String) -> Self {
        Self {
            kind,
            address,
            key: None,
            patience: Duration::from_secs(10),
            #[cfg(feature = "prusalink")]
            login: None,
            #[cfg(feature = "prusalink")]
            storage: None,
        }
    }

    /// The user name and the password, for PrusaLink. The password itself is never sent, also not over `http://`.
    #[cfg(feature = "prusalink")]
    pub fn login(mut self, user: impl Into<String>, password: impl Into<String>) -> Self {
        self.login = Some(Login { user: user.into(), password: password.into() });

        self
    }

    /// Where PrusaLink puts files, such as `usb`. If not set, it is the first storage that takes them.
    #[cfg(feature = "prusalink")]
    pub fn storage(mut self, storage: impl Into<String>) -> Self {
        self.storage = Some(storage.into());

        self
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
            .finish_non_exhaustive()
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
    #[cfg(feature = "prusalink")]
    PrusaLink(prusalink::PrusaLink),
}

/// Asks the system that the printer has. All of them have the same calls.
macro_rules! ask {
    ($printer:expr, $system:ident => $call:expr) => {
        match &$printer.system {
            #[cfg(feature = "moonraker")]
            System::Moonraker($system) => $call.await,
            #[cfg(feature = "octoprint")]
            System::OctoPrint($system) => $call.await,
            #[cfg(feature = "prusalink")]
            System::PrusaLink($system) => $call.await,
        }
    };
}

impl Printer {
    /// Checks the connection's settings, but does not contact the printer: see [`Printer::info`].
    pub fn new(connection: Connection) -> Result<Self> {
        let kind = connection.kind;

        #[cfg(feature = "prusalink")]
        if kind != Kind::PrusaLink && (connection.login.is_some() || connection.storage.is_some()) {
            return Err(Error::Setup("a login and a storage are only for PrusaLink".into()));
        }

        let system = match kind {
            #[cfg(feature = "moonraker")]
            Kind::Moonraker => System::Moonraker(moonraker::Moonraker::new(connection)?),
            #[cfg(feature = "octoprint")]
            Kind::OctoPrint => System::OctoPrint(octoprint::OctoPrint::new(connection)?),
            #[cfg(feature = "prusalink")]
            Kind::PrusaLink => System::PrusaLink(prusalink::PrusaLink::new(connection)?),
        };

        Ok(Self { kind, system })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn abilities(&self) -> Abilities {
        // So far, all systems can do all of it.
        Abilities { upload: true, start: true, pause: true, resume: true, cancel: true }
    }

    /// Asks the printer who it is, which also tests the address and the key.
    pub async fn info(&self) -> Result<Info> {
        ask!(self, printer => printer.info())
    }

    pub async fn status(&self) -> Result<Status> {
        ask!(self, printer => printer.status())
    }

    /// Sends a file to the printer, and does not start it. A file there with the same name is replaced.
    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        ask!(self, printer => printer.upload(upload))
    }

    /// Starts a file that is on the printer, unless it is busy.
    ///
    /// This is never tried twice. After [`Error::NoAnswer`] the print may have started: look at [`Printer::status`]
    /// before you start it again.
    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        ask!(self, printer => printer.start(file))
    }

    pub async fn pause(&self) -> Result<()> {
        ask!(self, printer => printer.pause())
    }

    /// Goes on after a pause. Right after [`Printer::pause`] the printer may still be on its way there, which can give
    /// [`Error::NotReady`]: wait until the status is [`State::Paused`].
    pub async fn resume(&self) -> Result<()> {
        ask!(self, printer => printer.resume())
    }

    pub async fn cancel(&self) -> Result<()> {
        ask!(self, printer => printer.cancel())
    }

    /// Follows the printer, looking this often.
    pub fn watch(&self, every: Duration) -> Watch {
        Watch::new(self.clone(), every)
    }
}
