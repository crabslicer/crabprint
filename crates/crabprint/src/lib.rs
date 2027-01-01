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
//! Each printer's software has a feature of its own, and they are on by default, except `bambu`, which needs more
//! libraries. The feature `blocking` adds the same calls without async.

#[cfg(not(any(feature = "moonraker", feature = "octoprint", feature = "prusalink", feature = "bambu")))]
compile_error!("crabprint needs the feature of at least one kind of printer: moonraker, octoprint, prusalink or bambu");

#[cfg(feature = "bambu")]
mod bambu;
mod driver;
mod error;
#[cfg(any(feature = "moonraker", feature = "octoprint", feature = "prusalink"))]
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
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use driver::Checked;

/// For [`Driver`], which has to be implemented with it.
pub use async_trait::async_trait;
pub use driver::Driver;
pub use error::{Error, Result};
pub use status::{State, Status, Temperature};
pub use upload::{Pieces, Upload, Uploaded};
pub use watch::Watch;

/// The software that answers for a printer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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

    /// Bambu Lab's printers, on the local network.
    #[cfg(feature = "bambu")]
    Bambu,

    /// One that CrabPrint does not know, by the name that its [`Driver`] gives it.
    Other(String),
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

    #[cfg(feature = "bambu")]
    serial: Option<String>,

    /// For MQTT and for files.
    #[cfg(feature = "bambu")]
    ports: Option<(u16, u16)>,

    #[cfg(feature = "bambu")]
    trusted: Vec<Vec<u8>>,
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
            #[cfg(feature = "bambu")]
            serial: None,
            #[cfg(feature = "bambu")]
            ports: None,
            #[cfg(feature = "bambu")]
            trusted: vec![],
        }
    }

    /// A printer from Bambu Lab on the local network, by its host name or IP address and its serial number. Its
    /// [`key`](Connection::key) is the access code, in the printer's network settings.
    ///
    /// Following it needs LAN mode, and sending commands also Developer Mode: without that they give
    /// [`Error::Locked`]. Both are in the printer's settings. In LAN mode the printer does not use Bambu Lab's cloud.
    #[cfg(feature = "bambu")]
    pub fn bambu(address: impl Into<String>, serial: impl Into<String>) -> Self {
        let mut connection = Self::to(Kind::Bambu, address.into());
        connection.serial = Some(serial.into());

        connection
    }

    /// Where a Bambu Lab printer is reached when something in between passes it on: the ports for MQTT and for files,
    /// which are 8883 and 990 at the printer itself.
    #[cfg(feature = "bambu")]
    pub fn ports(mut self, mqtt: u16, files: u16) -> Self {
        self.ports = Some((mqtt, files));

        self
    }

    /// Also trusts Bambu Lab printers with a certificate that is signed by this one, as DER. It is for new models that
    /// CrabPrint does not know yet. Whoever has its key can pass for any printer, and gets the access code.
    #[cfg(feature = "bambu")]
    pub fn trust(mut self, certificate: impl Into<Vec<u8>>) -> Self {
        self.trusted.push(certificate.into());

        self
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

    /// The API key, if the printer asks for one. For Bambu Lab it is the access code.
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
    pub download: bool,
    pub delete: bool,
    pub start: bool,
    pub pause: bool,
    pub resume: bool,
    pub cancel: bool,
}

/// For a [`Driver`], which then changes what is different.
impl Abilities {
    pub fn all() -> Self {
        Self { upload: true, download: true, delete: true, start: true, pause: true, resume: true, cancel: true }
    }

    pub fn none() -> Self {
        Self { upload: false, download: false, delete: false, start: false, pause: false, resume: false, cancel: false }
    }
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

impl Info {
    /// For a [`Driver`], which then sets what it knows. It starts as not ready, and without a name or a version.
    pub fn new(kind: Kind) -> Self {
        Self { kind, name: None, version: None, ready: false }
    }
}

/// One printer. Cloning it is cheap, and the clones share their connections.
#[derive(Debug, Clone)]
pub struct Printer {
    kind: Kind,
    software: Software,
}

#[derive(Debug, Clone)]
enum Software {
    #[cfg(feature = "moonraker")]
    Moonraker(moonraker::Moonraker),
    #[cfg(feature = "octoprint")]
    OctoPrint(octoprint::OctoPrint),
    #[cfg(feature = "prusalink")]
    PrusaLink(prusalink::PrusaLink),
    #[cfg(feature = "bambu")]
    Bambu(bambu::Bambu),
    Other(Arc<dyn Driver>),
}

/// Asks the software that the printer has. All of them have the same calls.
macro_rules! ask {
    ($printer:expr, $software:ident => $call:expr) => {
        match &$printer.software {
            #[cfg(feature = "moonraker")]
            Software::Moonraker($software) => $call.await,
            #[cfg(feature = "octoprint")]
            Software::OctoPrint($software) => $call.await,
            #[cfg(feature = "prusalink")]
            Software::PrusaLink($software) => $call.await,
            #[cfg(feature = "bambu")]
            Software::Bambu($software) => $call.await,
            Software::Other(driver) => {
                let $software = Checked(&**driver);

                $call.await
            }
        }
    };
}

impl Printer {
    /// Checks the connection's settings, but does not contact the printer: see [`Printer::info`].
    pub fn new(connection: Connection) -> Result<Self> {
        let kind = connection.kind.clone();

        #[cfg(feature = "prusalink")]
        if kind != Kind::PrusaLink && (connection.login.is_some() || connection.storage.is_some()) {
            return Err(Error::Setup("a login and a storage are only for PrusaLink".into()));
        }

        #[cfg(feature = "bambu")]
        if kind != Kind::Bambu && (connection.ports.is_some() || !connection.trusted.is_empty()) {
            return Err(Error::Setup("ports and trusted certificates are only for Bambu Lab".into()));
        }

        let software = match kind {
            #[cfg(feature = "moonraker")]
            Kind::Moonraker => Software::Moonraker(moonraker::Moonraker::new(connection)?),
            #[cfg(feature = "octoprint")]
            Kind::OctoPrint => Software::OctoPrint(octoprint::OctoPrint::new(connection)?),
            #[cfg(feature = "prusalink")]
            Kind::PrusaLink => Software::PrusaLink(prusalink::PrusaLink::new(connection)?),
            #[cfg(feature = "bambu")]
            Kind::Bambu => Software::Bambu(bambu::Bambu::new(connection)?),
            Kind::Other(_) => return Err(Error::Setup("a printer of another kind needs its driver".into())),
        };

        Ok(Self { kind, software })
    }

    /// A printer that CrabPrint does not know, with a [`Driver`] for it. It gets the same calls as all others, and the
    /// same checks: a file's name is one, and a print is only started while the printer is free.
    pub fn custom(driver: impl Driver + 'static) -> Self {
        Self { kind: driver.kind(), software: Software::Other(Arc::new(driver)) }
    }

    pub fn kind(&self) -> Kind {
        self.kind.clone()
    }

    pub fn abilities(&self) -> Abilities {
        if let Software::Other(driver) = &self.software {
            return driver.abilities();
        }

        let download = match self.kind {
            #[cfg(feature = "moonraker")]
            Kind::Moonraker => true,
            #[cfg(feature = "octoprint")]
            Kind::OctoPrint => true,
            #[allow(unreachable_patterns)]
            _ => false,
        };

        // So far, the software of all others can do all of the rest.
        Abilities { download, ..Abilities::all() }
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

    /// Gets a file that is on the printer, such as the one in [`Status::file`]. One with more bytes than `largest` gives
    /// [`Error::TooLarge`]. Of those that CrabPrint knows, only Moonraker and OctoPrint can do this so far: see [`Printer::abilities`].
    pub async fn download(&self, file: &Uploaded, largest: usize) -> Result<Bytes> {
        match &self.software {
            #[cfg(feature = "moonraker")]
            Software::Moonraker(printer) => printer.download(file, largest).await,
            #[cfg(feature = "octoprint")]
            Software::OctoPrint(printer) => printer.download(file, largest).await,
            Software::Other(driver) => Checked(&**driver).download(file, largest).await,
            #[allow(unreachable_patterns)]
            _ => {
                let _ = (file, largest);

                Err(Error::Setup("files can't be fetched from this kind of printer yet".into()))
            }
        }
    }

    /// Deletes a file from the printer, for good. It deletes no folders, and not the file that is printing, which gives
    /// [`Error::Busy`].
    pub async fn delete(&self, file: &Uploaded) -> Result<()> {
        file.check_is_file()?;

        ask!(self, printer => printer.delete(file))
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
