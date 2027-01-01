use std::time::Duration;

use tokio::time::{Instant, sleep_until};

use crate::{Printer, Result, Status};

/// Follows a printer: see [`Printer::watch`].
#[derive(Debug)]
pub struct Watch {
    printer: Printer,
    every: Duration,
    next: Option<Instant>,
    last: Option<Status>,
}

impl Watch {
    pub(crate) fn new(printer: Printer, every: Duration) -> Self {
        // A pause between two looks is never nothing, or a mistake would keep the printer busy with answering.
        Self { printer, every: every.max(Duration::from_millis(100)), next: None, last: None }
    }

    /// Waits until the status is another than last time, and gives it. The first is given at once.
    ///
    /// An error does not end it: ask again, and it looks after the usual pause.
    pub async fn next(&mut self) -> Result<Status> {
        loop {
            if let Some(next) = self.next {
                sleep_until(next).await;
            }

            self.next = Some(Instant::now() + self.every);

            match self.printer.status().await {
                Ok(status) if self.last.as_ref() == Some(&status) => {}
                Ok(status) => {
                    self.last = Some(status.clone());
                    return Ok(status);
                }

                Err(error) => {
                    // What comes after an error is news, even if it is the same as before.
                    self.last = None;
                    return Err(error);
                }
            }
        }
    }
}
