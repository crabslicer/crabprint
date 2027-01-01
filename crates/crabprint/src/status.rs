use std::time::Duration;

use crate::{Error, Result};

/// What a printer is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum State {
    Idle,

    /// Its software is starting.
    Starting,

    /// Also while it is on its way to a pause or to the end.
    Printing,

    Paused,

    /// The last print is done, and may still be on the bed.
    Finished,
    Canceled,

    /// The last print stopped with an error.
    Failed,

    /// At something else than a print, such as loading filament.
    Occupied,

    /// It can't print until somebody looks at it.
    NeedsAttention,

    /// A state that CrabPrint does not know.
    Unknown,
}

impl State {
    /// Whether a print is under way, also when it is paused.
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Printing | Self::Paused)
    }
}

/// In degrees Celsius.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Temperature {
    pub now: f64,

    /// 0 when the heater is off.
    pub target: f64,
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Status {
    pub state: State,

    /// The file that is printing, or was printed last.
    pub file: Option<String>,

    /// How much is done, from 0 to 1.
    pub progress: Option<f64>,

    /// How many bytes of the file the printer has read, if it tells. It reads a little ahead of what it prints.
    pub position: Option<u64>,

    /// How long it has printed.
    pub printed: Option<Duration>,

    /// A guess at what is left. Early in a print there may be none.
    pub remaining: Option<Duration>,
    pub nozzle: Option<Temperature>,
    pub bed: Option<Temperature>,

    /// The printer's own words, mostly about what is wrong.
    pub message: Option<String>,
}

impl Status {
    /// For a [`Driver`](crate::Driver), which then sets what it knows of the rest.
    pub fn new(state: State) -> Self {
        Self {
            state,
            file: None,
            progress: None,
            position: None,
            printed: None,
            remaining: None,
            nozzle: None,
            bed: None,
            message: None,
        }
    }

    /// Whether this file is printing, or may be: a printer does not always tell which one it is.
    pub(crate) fn may_be_printing(&self, path: &str) -> bool {
        let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();

        self.state.is_busy() && self.file.as_deref().is_none_or(|file| name(file) == name(path))
    }

    pub(crate) fn check_can_start(self) -> Result<()> {
        match self.state {
            state if state.is_busy() => Err(Error::Busy),
            State::Starting => Err(Error::NotReady("it is starting".into())),
            State::Occupied => Err(Error::NotReady("it is at something else".into())),
            State::NeedsAttention => Err(Error::NotReady(self.message.unwrap_or_else(|| "it needs attention".into()))),
            _ => Ok(()),
        }
    }

    #[cfg(any(feature = "moonraker", feature = "octoprint"))]
    pub(crate) fn only(state: State, message: Option<String>) -> Self {
        Self { message, ..Self::new(state) }
    }
}
