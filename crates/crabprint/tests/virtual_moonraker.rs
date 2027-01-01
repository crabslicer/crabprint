//! Against the real Moonraker and Klipper, with a simulated board. It is left out of the usual tests, for it needs them to
//! run. https://github.com/mainsail-crew/virtual-klipper-printer has both in a Docker image:
//!
//! ```text
//! docker run -d --name klipper --cap-add SYS_NICE --ulimit memlock=-1 --tmpfs /tmp:noexec \
//!     -p 127.0.0.1:7125:7125 ghcr.io/mainsail-crew/virtual-klipper-printer:latest
//! ```
//!
//! It lets everybody in. This makes it ask for a key, and shows the key some seconds later:
//!
//! ```text
//! docker exec klipper sh -c "sed -i 's#^    0.0.0.0/0#    127.0.0.1#' ~/printer_data/config/moonraker.conf"
//! docker exec klipper sudo supervisorctl -c /etc/supervisor/supervisord.conf restart moonraker
//! docker exec klipper curl -s http://127.0.0.1:7125/access/api_key
//! ```
//!
//! Then, here:
//!
//! ```text
//! CRABPRINT_MOONRAKER=127.0.0.1:7125 CRABPRINT_KEY=KEY cargo test --test virtual_moonraker -- --ignored
//! ```
//!
//! It starts prints and makes the printer fail, so it stops at once when the printer is not the simulated one.

use std::fmt::Write;
use std::time::{Duration, Instant};

use crabprint::{Connection, Error, Printer, State, Status, Upload, Uploaded};
use serde_json::{Value, json};

struct Moonraker {
    address: String,
    key: String,
}

impl Moonraker {
    async fn post(&self, path: &str, body: Value) -> Value {
        let request = reqwest::Client::new().post(format!("http://{}/{path}", self.address));
        let request = request.header("x-api-key", &self.key).header("content-type", "application/json");
        let answer = request.body(body.to_string()).send().await.unwrap();

        assert!(answer.status().is_success(), "{path}: {}", answer.status());

        serde_json::from_slice(&answer.bytes().await.unwrap()).unwrap()
    }

    /// Only the simulated printer has a computer for its main board and a thermometer with this name.
    async fn must_be_simulated(&self) {
        let answer = self.post("printer/objects/query", json!({ "objects": { "configfile": ["config"] } })).await;
        let config = &answer["result"]["status"]["configfile"]["config"];

        assert_eq!(config["mcu"]["serial"], "/tmp/klipper_host_mcu", "this is for a simulated printer only");
        assert_eq!(config["extruder"]["sensor_type"], "extruder_sensor", "this is for a simulated printer only");
    }

    /// Starts Klipper again. Moonraker needs a moment more than Klipper itself to notice that it is ready.
    async fn restart(&self) {
        self.post("printer/firmware_restart", json!({})).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        until(&self.printer(), 30, |status| status.state == State::Idle).await;

        for _ in 0..50 {
            if self.printer().info().await.unwrap().ready {
                return;
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        panic!("Moonraker does not notice that Klipper is ready");
    }

    fn printer(&self) -> Printer {
        Printer::new(Connection::moonraker(&self.address).key(&self.key)).unwrap()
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
    let mut gcode = String::from("M109 S60\nG28\nM83\n");

    for n in 0..moves {
        writeln!(gcode, "G1 X{} Y{} E0.02 F6000", 20 + n % 100, 20 + n % 90).unwrap();
    }

    gcode + "M104 S0\n"
}

#[tokio::test]
#[ignore = "needs Moonraker with a simulated printer"]
async fn a_day_with_moonraker() {
    let moonraker = Moonraker {
        address: std::env::var("CRABPRINT_MOONRAKER").expect("CRABPRINT_MOONRAKER is the address"),
        key: std::env::var("CRABPRINT_KEY").expect("CRABPRINT_KEY is the API key"),
    };
    let printer = moonraker.printer();

    moonraker.must_be_simulated().await;

    // Also puts right what an earlier test left behind.
    moonraker.restart().await;
    let info = printer.info().await.unwrap();

    assert!(info.ready && info.name.is_some());
    assert_ne!(info.version.as_deref(), Some("?"));

    for connection in [Connection::moonraker(&moonraker.address), Connection::moonraker(&moonraker.address).key("no")] {
        assert!(matches!(Printer::new(connection).unwrap().info().await, Err(Error::Key)));
    }

    // Nothing to do yet. Klipper itself says yes to all of these.
    assert!(matches!(printer.pause().await, Err(Error::NotReady(_))));
    assert!(matches!(printer.resume().await, Err(Error::NotReady(_))));
    assert!(matches!(printer.cancel().await, Err(Error::NotReady(_))));
    assert!(matches!(printer.start(&Uploaded::at("no such.gcode")).await, Err(Error::Missing)));

    // An odd name.
    let odd = "ünï 模型 a&b (1) #2 50%.gcode";
    let sent = printer.upload(Upload::bytes(odd, gcode(200))).await.unwrap();

    assert_eq!(sent.path(), odd);
    assert_eq!(printer.download(&sent, 1 << 20).await.unwrap(), gcode(200));
    assert!(matches!(printer.download(&Uploaded::at("no such.gcode"), 1 << 20).await, Err(Error::Missing)));

    printer.start(&sent).await.unwrap();

    assert_eq!(printer.status().await.unwrap().file.as_deref(), Some(odd));

    printer.cancel().await.unwrap();
    until(&printer, 15, |status| status.state == State::Canceled).await;

    printer.delete(&sent).await.unwrap();

    assert!(matches!(printer.download(&sent, 1 << 20).await, Err(Error::Missing)));
    assert!(matches!(printer.delete(&sent).await, Err(Error::Missing)));

    // A long print, paused, resumed and canceled.
    let long = printer.upload(Upload::bytes("long.gcode", gcode(3000))).await.unwrap();
    let other = printer.upload(Upload::bytes("short.gcode", gcode(40))).await.unwrap();

    printer.start(&long).await.unwrap();

    assert!(matches!(printer.start(&other).await, Err(Error::Busy)));
    assert!(matches!(printer.upload(Upload::bytes("long.gcode", "G28")).await, Err(Error::Busy)));
    assert!(matches!(printer.delete(&long).await, Err(Error::Busy)));
    assert!(matches!(printer.resume().await, Err(Error::NotReady(_))));

    let printing = until(&printer, 30, |status| status.printed.is_some_and(|time| !time.is_zero())).await;

    assert_eq!((printing.state, printing.nozzle.unwrap().target), (State::Printing, 60.0));

    printer.pause().await.unwrap();

    assert_eq!(printer.status().await.unwrap().state, State::Paused);
    assert!(matches!(printer.start(&other).await, Err(Error::Busy)), "Klipper would let go of the paused print");

    printer.resume().await.unwrap();
    until(&printer, 15, |status| status.state == State::Printing).await;
    printer.cancel().await.unwrap();
    until(&printer, 15, |status| status.state == State::Canceled).await;

    // A short print to its end, and one that goes wrong.
    printer.start(&other).await.unwrap();
    let finished = until(&printer, 40, |status| !status.state.is_busy()).await;

    assert_eq!((finished.state, finished.progress), (State::Finished, Some(1.0)));

    let wrong = printer.upload(Upload::bytes("wrong.gcode", "G28\nG1 X9999 F3000\n")).await.unwrap();
    printer.start(&wrong).await.unwrap();
    let failed = until(&printer, 30, |status| !status.state.is_busy()).await;

    assert_eq!(failed.state, State::Failed);
    assert!(failed.message.unwrap().contains("Move out of range"));

    // An emergency stop in the middle of a print.
    printer.start(&long).await.unwrap();
    moonraker.post("printer/emergency_stop", json!({})).await;
    let stopped = until(&printer, 15, |status| status.state == State::NeedsAttention).await;

    assert!(stopped.message.unwrap().contains("FIRMWARE_RESTART"));
    assert!(!printer.info().await.unwrap().ready);
    assert!(matches!(printer.start(&other).await, Err(Error::NotReady(why)) if why.contains("FIRMWARE_RESTART")));
    assert!(matches!(printer.cancel().await, Err(Error::NotReady(why)) if why.contains("FIRMWARE_RESTART")));

    moonraker.restart().await;
}
