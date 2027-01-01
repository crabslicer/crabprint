use std::fmt;

use async_trait::async_trait;
use bytes::Bytes;

use crate::{Abilities, Error, Info, Kind, Result, Status, Upload, Uploaded};

/// A kind of printer that CrabPrint does not know: implement this, and give it to [`Printer::custom`].
///
/// Only the first four calls have to be there. [`Printer`] never makes a call that is not in [`Driver::abilities`], so
/// the others can be left out together with their ability.
///
/// ```
/// use crabprint::{Abilities, Driver, Info, Kind, Printer, Result, State, Status, async_trait};
///
/// struct Lamp;
///
/// #[async_trait]
/// impl Driver for Lamp {
///     fn kind(&self) -> Kind {
///         Kind::Other("lamp".into())
///     }
///
///     fn abilities(&self) -> Abilities {
///         Abilities::none()
///     }
///
///     async fn info(&self) -> Result<Info> {
///         Ok(Info::new(self.kind()))
///     }
///
///     async fn status(&self) -> Result<Status> {
///         Ok(Status::new(State::Idle))
///     }
/// }
///
/// let printer = Printer::custom(Lamp);
/// ```
///
/// What it has to keep to:
///
/// - **Nothing is tried twice** that could start a print or stop one.
/// - **[`Error::NoAnswer`]** is for when it can't know whether something happened, and [`Error::Unreachable`] only for
///   when nothing was sent.
/// - **No call waits forever,** for nobody else ends it. A caller stops one by dropping its future.
/// - **Keys and passwords** stay out of errors and logs.
///
/// The calls run within Tokio.
///
/// [`Printer`]: crate::Printer
/// [`Printer::custom`]: crate::Printer::custom
#[async_trait]
pub trait Driver: Send + Sync {
    /// Mostly a [`Kind::Other`] with a name of its own. It is asked for once.
    fn kind(&self) -> Kind;

    fn abilities(&self) -> Abilities;

    /// Who the printer is. It fails if the address or the key is wrong.
    async fn info(&self) -> Result<Info>;

    async fn status(&self) -> Result<Status>;

    /// Puts a file on the printer, and does not start it. The name has been checked: it is a file's alone, without
    /// folders. What is in the file comes from [`Upload::open`].
    async fn upload(&self, _upload: Upload) -> Result<Uploaded> {
        Err(unable("take files"))
    }

    /// Gets a file from the printer. One with more bytes than `largest` gives [`Error::TooLarge`], if possible before all
    /// of it is fetched.
    async fn download(&self, _file: &Uploaded, _largest: usize) -> Result<Bytes> {
        Err(unable("give files back"))
    }

    /// Deletes a file from the printer. The path has been checked not to be empty and to have no `..` in it, and right
    /// before this, [`Driver::status`] did not say that this file is printing. What turns out to be a folder has to stay,
    /// with [`Error::Missing`].
    async fn delete(&self, _file: &Uploaded) -> Result<()> {
        Err(unable("delete files"))
    }

    /// Starts a file that is on the printer. Right before this, [`Driver::status`] said that the printer is free.
    async fn start(&self, _file: &Uploaded) -> Result<()> {
        Err(unable("start a print"))
    }

    async fn pause(&self) -> Result<()> {
        Err(unable("pause"))
    }

    async fn resume(&self) -> Result<()> {
        Err(unable("resume"))
    }

    async fn cancel(&self) -> Result<()> {
        Err(unable("cancel"))
    }
}

/// Only the kind, for the rest may hold a key.
impl fmt::Debug for dyn Driver {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Driver").field("kind", &self.kind()).finish_non_exhaustive()
    }
}

/// Makes the calls of a driver, and keeps what [`Printer`](crate::Printer) promises for all printers.
pub(crate) struct Checked<'a>(pub &'a dyn Driver);

impl Checked<'_> {
    pub async fn info(&self) -> Result<Info> {
        self.0.info().await
    }

    pub async fn status(&self) -> Result<Status> {
        self.0.status().await
    }

    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        can(self.0.abilities().upload, "take files")?;
        upload.check_name()?;

        self.0.upload(upload).await
    }

    pub async fn download(&self, file: &Uploaded, largest: usize) -> Result<Bytes> {
        can(self.0.abilities().download, "give files back")?;

        let content = self.0.download(file, largest).await?;

        if content.len() > largest {
            return Err(Error::TooLarge);
        }

        Ok(content)
    }

    pub async fn delete(&self, file: &Uploaded) -> Result<()> {
        can(self.0.abilities().delete, "delete files")?;

        if self.0.status().await?.may_be_printing(file.path()) {
            return Err(Error::Busy);
        }

        self.0.delete(file).await
    }

    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        can(self.0.abilities().start, "start a print")?;
        self.0.status().await?.check_can_start()?;

        self.0.start(file).await
    }

    pub async fn pause(&self) -> Result<()> {
        can(self.0.abilities().pause, "pause")?;

        self.0.pause().await
    }

    pub async fn resume(&self) -> Result<()> {
        can(self.0.abilities().resume, "resume")?;

        self.0.resume().await
    }

    pub async fn cancel(&self) -> Result<()> {
        can(self.0.abilities().cancel, "cancel")?;

        self.0.cancel().await
    }
}

fn can(able: bool, what: &str) -> Result<()> {
    if able { Ok(()) } else { Err(unable(what)) }
}

fn unable(what: &str) -> Error {
    Error::Setup(format!("this kind of printer can't {what}"))
}
