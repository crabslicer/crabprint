//! Against the real OctoPrint with its virtual printer. It is left out of the usual tests, for it needs OctoPrint to run.
//!
//! In a folder of its own:
//!
//! ```text
//! python3 -m venv venv && venv/bin/pip install OctoPrint
//! venv/bin/octoprint --basedir base serve --host 127.0.0.1 --port 5055
//! ```
//!
//! with this in `base/config.yaml` before it starts, and a key of your own:
//!
//! ```yaml
//! api: { key: KEY }
//! server: { firstRun: false }
//! plugins: { virtual_printer: { enabled: true } }
//! ```
//!
//! Then, here:
//!
//! ```text
//! CRABPRINT_OCTOPRINT=127.0.0.1:5055 CRABPRINT_KEY=KEY cargo test --test virtual_octoprint -- --ignored
//! ```
//!
//! It starts prints and makes the printer fail, so it stops at once when the printer is not the virtual one.

use std::fmt::Write;
use std::time::{Duration, Instant};

use crabprint::{Connection, Error, Printer, State, Status, Upload, Uploaded};
use serde_json::{Value, json};

struct OctoPrint {
    address: String,
    key: String,
}

impl OctoPrint {
    async fn post(&self, path: &str, body: Value) {
        let request = reqwest::Client::new().post(format!("http://{}/api/{path}", self.address));
        let request = request.header("x-api-key", &self.key).header("content-type", "application/json");
        let answer = request.body(body.to_string()).send().await.unwrap();

        assert!(answer.status().is_success(), "{path}: {}", answer.status());
    }

    /// Connects to the virtual printer, and makes sure that it is this one.
    async fn connect(&self) {
        self.post("connection", json!({ "command": "connect", "port": "VIRTUAL", "baudrate": 115200 })).await;
        until(&self.printer(), 20, |status| status.state == State::Idle).await;

        let request = reqwest::Client::new().get(format!("http://{}/api/connection", self.address));
        let answer = request.header("x-api-key", &self.key).send().await.unwrap().bytes().await.unwrap();
        let connection: Value = serde_json::from_slice(&answer).unwrap();

        assert_eq!(connection["current"]["port"], "VIRTUAL", "this is for a virtual printer only");
    }

    fn printer(&self) -> Printer {
        Printer::new(Connection::octoprint(&self.address).key(&self.key)).unwrap()
    }
}

async fn until(printer: &Printer, seconds: u64, reached: impl Fn(&Status) -> bool) -> Status {
    let start = Instant::now();

    loop {
        let status = printer.status().await.unwrap();

        if reached(&status) {
            return status;
        }

        assert!(start.elapsed() < Duration::from_secs(seconds), "still {status:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn gcode(moves: usize) -> String {
    let mut gcode = String::from("M104 S60\nG28\n");

    for n in 0..moves {
        writeln!(gcode, "G1 X{} Y{} F3000", n % 100, n % 90).unwrap();
    }

    gcode + "M104 S0\n"
}

#[tokio::test]
#[ignore = "needs OctoPrint with a virtual printer"]
async fn a_day_with_octoprint() {
    let octoprint = OctoPrint {
        address: std::env::var("CRABPRINT_OCTOPRINT").expect("CRABPRINT_OCTOPRINT is the address"),
        key: std::env::var("CRABPRINT_KEY").expect("CRABPRINT_KEY is the API key"),
    };
    let printer = octoprint.printer();

    octoprint.connect().await;
    assert!(printer.info().await.unwrap().ready);

    let stranger = Printer::new(Connection::octoprint(&octoprint.address).key("wrong")).unwrap();
    assert!(matches!(stranger.info().await, Err(Error::Key)));

    // Nothing to do yet.
    assert!(matches!(printer.cancel().await, Err(Error::Refused { status: 409, .. })));
    assert!(matches!(printer.start(&Uploaded::at("no such.gcode")).await, Err(Error::Missing)));

    let wrong = printer.upload(Upload::bytes("part.txt", "G28")).await;
    assert!(matches!(wrong, Err(Error::Refused { status: 415, .. })));

    // Odd names, one of which OctoPrint changes.
    for (name, expected) in [("a&b (1) #2 50%.gcode", "ab (1) #2 50%.gcode"), ("ünï 模型.gcode", "ünï 模型.gcode")]
    {
        let sent = printer.upload(Upload::bytes(name, gcode(200))).await.unwrap();
        assert_eq!(sent.path(), expected);
        assert_eq!(printer.download(&sent, 1 << 20).await.unwrap(), gcode(200));
        assert!(matches!(stranger.download(&sent, 1 << 20).await, Err(Error::Key)));

        printer.start(&sent).await.unwrap();
        assert_eq!(printer.status().await.unwrap().file.as_deref(), Some(expected));

        printer.cancel().await.unwrap();
        until(&printer, 15, |status| status.state == State::Idle).await;

        printer.delete(&sent).await.unwrap();
        assert!(matches!(printer.download(&sent, 1 << 20).await, Err(Error::Missing)));
        assert!(matches!(printer.delete(&sent).await, Err(Error::Missing)));
    }

    // A long print, paused, resumed and canceled.
    let long = printer.upload(Upload::bytes("long.gcode", gcode(3000))).await.unwrap();
    let other = printer.upload(Upload::bytes("short.gcode", gcode(40))).await.unwrap();

    printer.start(&long).await.unwrap();
    assert!(matches!(printer.start(&other).await, Err(Error::Busy)));
    assert!(matches!(printer.upload(Upload::bytes("long.gcode", "G28")).await, Err(Error::Busy)));
    assert!(matches!(printer.delete(&long).await, Err(Error::Busy)));

    let printing = until(&printer, 15, |status| status.nozzle.is_some_and(|nozzle| nozzle.target == 60.0)).await;
    assert_eq!(printing.state, State::Printing);

    printer.pause().await.unwrap();
    until(&printer, 15, |status| status.state == State::Paused).await;

    // Pausing again must not resume it.
    printer.pause().await.unwrap();
    assert_eq!(printer.status().await.unwrap().state, State::Paused);
    assert!(matches!(printer.start(&other).await, Err(Error::Busy)));

    printer.resume().await.unwrap();
    until(&printer, 15, |status| status.state == State::Printing).await;

    printer.cancel().await.unwrap();
    until(&printer, 15, |status| status.state == State::Idle).await;

    // A short print to its end.
    printer.start(&other).await.unwrap();

    let finished = until(&printer, 40, |status| !status.state.is_busy()).await;
    assert_eq!((finished.state, finished.progress), (State::Finished, Some(1.0)));

    // A printer that fails while it prints.
    printer.start(&long).await.unwrap();
    octoprint.post("printer/command", json!({ "command": "!!DEBUG:trigger_fatal_error_marlin" })).await;

    let failed = until(&printer, 15, |status| status.state == State::NeedsAttention).await;
    assert!(failed.message.unwrap().contains("Thermal Runaway"));
    assert!(matches!(printer.start(&other).await, Err(Error::NotReady(_))));
}
