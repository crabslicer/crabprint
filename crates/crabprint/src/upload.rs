use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::{fmt, io};

use bytes::Bytes;
use tokio::io::AsyncReadExt;

use crate::{Error, Result};

const PIECE: usize = 64 << 10;

/// An upload that does not move for this long is lost. At its end the printer also reads through the file.
pub(crate) const STALLED: Duration = Duration::from_secs(120);

pub(crate) type Progress = Arc<dyn Fn(u64, u64) + Send + Sync>;

pub(crate) enum Content {
    Bytes(Bytes),
    File(PathBuf),
}

/// A file to send to a printer.
pub struct Upload {
    pub(crate) name: String,
    pub(crate) content: Content,
    pub(crate) progress: Option<Progress>,
}

impl Upload {
    /// Sends what is in memory, under this name on the printer.
    pub fn bytes(name: impl Into<String>, content: impl Into<Bytes>) -> Self {
        Self { name: name.into(), content: Content::Bytes(content.into()), progress: None }
    }

    /// Sends a file under this name on the printer. It is read while it is sent, so a large one needs little memory.
    pub fn file(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self { name: name.into(), content: Content::File(path.into()), progress: None }
    }

    /// Is told how many bytes of all are on their way.
    pub fn on_progress(mut self, progress: impl Fn(u64, u64) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(progress));

        self
    }

    /// What the file is to be called on the printer.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A name is a file's alone: no folders, and nothing that a printer could read as more than a name.
    pub(crate) fn check_name(&self) -> Result<()> {
        let bad = |c: char| c.is_control() || matches!(c, '/' | '\\' | '"');

        if self.name.is_empty() || self.name.starts_with('.') || self.name.contains(bad) {
            return Err(Error::Setup(format!("{:?} can't be the name of a file on a printer", self.name)));
        }

        Ok(())
    }

    /// Opens it to be sent, for a [`Driver`](crate::Driver).
    pub async fn open(self) -> Result<Pieces> {
        let (source, size) = match self.content {
            Content::Bytes(bytes) => {
                let size = bytes.len() as u64;

                (Source::Bytes(bytes), size)
            }

            Content::File(path) => {
                let file = tokio::fs::File::open(path).await.map_err(Error::File)?;
                let about = file.metadata().await.map_err(Error::File)?;

                if !about.is_file() {
                    return Err(Error::File(io::Error::new(io::ErrorKind::InvalidInput, "it is not a file")));
                }

                // No more than the size that was announced, should the file grow meanwhile.
                (Source::File(file.take(about.len())), about.len())
            }
        };

        Ok(Pieces { source, size, sent: Arc::default(), progress: self.progress })
    }
}

/// What is uploaded, piece by piece: see [`Upload::open`].
pub struct Pieces {
    source: Source,
    progress: Option<Progress>,
    pub(crate) size: u64,

    /// How much is on its way.
    pub(crate) sent: Arc<AtomicU64>,
}

enum Source {
    Bytes(Bytes),
    File(tokio::io::Take<tokio::fs::File>),
}

impl Pieces {
    /// How many bytes there are in all.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The next piece, which has 64 KiB at most, or nothing at the end. Who uploads is then told that it is on its way.
    /// An error is for [`Error::File`]. A file that got shorter meanwhile ends before its size, which is not an error
    /// here: compare the two before the printer may use it.
    pub async fn next(&mut self) -> io::Result<Option<Bytes>> {
        let piece = match &mut self.source {
            Source::Bytes(rest) => rest.split_to(rest.len().min(PIECE)),
            Source::File(file) => {
                let mut piece = Vec::with_capacity(PIECE);
                file.take(PIECE as u64).read_to_end(&mut piece).await?;

                piece.into()
            }
        };

        if piece.is_empty() {
            return Ok(None);
        }

        let now = self.sent.fetch_add(piece.len() as u64, Ordering::Relaxed) + piece.len() as u64;

        if let Some(progress) = &self.progress {
            progress(now, self.size);
        }

        Ok(Some(piece))
    }
}

impl fmt::Debug for Pieces {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Pieces").field("size", &self.size).finish_non_exhaustive()
    }
}

impl fmt::Debug for Upload {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Upload").field("name", &self.name).finish_non_exhaustive()
    }
}

/// A file that is on the printer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Uploaded {
    pub(crate) path: String,

    #[cfg(feature = "bambu")]
    pub(crate) plate: u32,

    #[cfg(feature = "bambu")]
    pub(crate) slots: Vec<Option<u8>>,
}

impl Uploaded {
    /// A file that was already on the printer, such as one sent before.
    pub fn at(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            #[cfg(feature = "bambu")]
            plate: 1,
            #[cfg(feature = "bambu")]
            slots: vec![],
        }
    }

    /// Which plate to print from a Bambu Lab project: the first, if not set. A file that was made for one plate alone
    /// still has that plate's number.
    #[cfg(feature = "bambu")]
    pub fn plate(mut self, plate: u32) -> Self {
        self.plate = plate;

        self
    }

    /// Prints with filaments from a Bambu Lab AMS. There is one for each filament in the project, in the same order,
    /// with its slot counted from 0 through all units, or nothing for one that this plate does not use. If not set, the
    /// filament comes from the spool outside.
    #[cfg(feature = "bambu")]
    pub fn from_slots(mut self, slots: impl IntoIterator<Item = Option<u8>>) -> Self {
        self.slots = slots.into_iter().collect();

        self
    }

    /// Some printers would take the path of a folder, and delete all that is in it.
    pub(crate) fn check_is_file(&self) -> Result<()> {
        let bad =
            |part: &str| part.is_empty() || part == "." || part == ".." || part.contains(|c: char| c.is_control());

        if self.path.strip_prefix('/').unwrap_or(&self.path).split('/').any(bad) {
            return Err(Error::Setup(format!("{:?} can't be the path of a file on a printer", self.path)));
        }

        Ok(())
    }

    /// Where the printer keeps it, in its own words.
    pub fn path(&self) -> &str {
        &self.path
    }
}
