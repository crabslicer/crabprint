//! The same calls without async, for programs that have none. Each waits for its answer, so a program with a window
//! makes them on a thread of their own.
//!
//! They can't be used within async code, where they panic: use [`crate::Printer`] there.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::runtime::{Builder, Runtime};

use crate::{Abilities, Connection, Driver, Error, Info, Kind, Result, Status, Upload, Uploaded};

/// See [`crate::Printer`].
#[derive(Debug, Clone)]
pub struct Printer {
    printer: crate::Printer,
    runtime: Arc<Runtime>,
}

impl Printer {
    pub fn new(connection: Connection) -> Result<Self> {
        Self::with(crate::Printer::new(connection)?)
    }

    /// See [`crate::Printer::custom`].
    pub fn custom(driver: impl Driver + 'static) -> Result<Self> {
        Self::with(crate::Printer::custom(driver))
    }

    fn with(printer: crate::Printer) -> Result<Self> {
        let runtime = Builder::new_current_thread().enable_all().build();
        let runtime = runtime.map_err(|error| Error::Setup(format!("no runtime for the network: {error}")))?;

        Ok(Self { printer, runtime: Arc::new(runtime) })
    }

    pub fn kind(&self) -> Kind {
        self.printer.kind()
    }

    pub fn abilities(&self) -> Abilities {
        self.printer.abilities()
    }

    /// See [`crate::Printer::info`].
    pub fn info(&self) -> Result<Info> {
        self.runtime.block_on(self.printer.info())
    }

    pub fn status(&self) -> Result<Status> {
        self.runtime.block_on(self.printer.status())
    }

    /// See [`crate::Printer::upload`].
    pub fn upload(&self, upload: Upload) -> Result<Uploaded> {
        self.runtime.block_on(self.printer.upload(upload))
    }

    /// See [`crate::Printer::download`].
    pub fn download(&self, file: &Uploaded, largest: usize) -> Result<Bytes> {
        self.runtime.block_on(self.printer.download(file, largest))
    }

    /// See [`crate::Printer::delete`].
    pub fn delete(&self, file: &Uploaded) -> Result<()> {
        self.runtime.block_on(self.printer.delete(file))
    }

    /// See [`crate::Printer::start`], above all for what to do after [`Error::NoAnswer`].
    pub fn start(&self, file: &Uploaded) -> Result<()> {
        self.runtime.block_on(self.printer.start(file))
    }

    pub fn pause(&self) -> Result<()> {
        self.runtime.block_on(self.printer.pause())
    }

    pub fn resume(&self) -> Result<()> {
        self.runtime.block_on(self.printer.resume())
    }

    pub fn cancel(&self) -> Result<()> {
        self.runtime.block_on(self.printer.cancel())
    }

    /// See [`crate::Printer::watch`].
    pub fn watch(&self, every: Duration) -> Watch {
        Watch { watch: self.printer.watch(every), runtime: self.runtime.clone() }
    }
}

/// See [`crate::Watch`].
#[derive(Debug)]
pub struct Watch {
    watch: crate::Watch,
    runtime: Arc<Runtime>,
}

impl Watch {
    /// See [`crate::Watch::next`].
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Status> {
        self.runtime.block_on(self.watch.next())
    }
}
