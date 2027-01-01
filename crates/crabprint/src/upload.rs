use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;

use crate::{Error, Result};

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

    /// A name is a file's alone: no folders, and nothing that a printer could read as more than a name.
    pub(crate) fn check_name(&self) -> Result<()> {
        let bad = |c: char| c.is_control() || matches!(c, '/' | '\\' | '"');

        if self.name.is_empty() || self.name.starts_with('.') || self.name.contains(bad) {
            return Err(Error::Setup(format!("{:?} can't be the name of a file on a printer", self.name)));
        }

        Ok(())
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
}

impl Uploaded {
    /// A file that was already on the printer, such as one sent before.
    pub fn at(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }

    /// Where the printer keeps it, in its own words.
    pub fn path(&self) -> &str {
        &self.path
    }
}
