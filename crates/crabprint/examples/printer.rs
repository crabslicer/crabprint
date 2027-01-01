//! Tries CrabPrint on a printer. An API key goes in CRABPRINT_KEY, and a login for PrusaLink in
//! CRABPRINT_USER and CRABPRINT_PASSWORD. Bambu Lab wants its access code in CRABPRINT_KEY, and its serial number in
//! CRABPRINT_SERIAL, and the feature `bambu` too.
//!
//!     cargo run --features blocking --example printer -- moonraker 192.168.1.50 info
//!     cargo run --features blocking --example printer -- moonraker 192.168.1.50 upload part.gcode
//!
//! `print` also starts the file, so look at the bed first.

use std::error::Error;
use std::path::Path;
use std::time::Duration;

use crabprint::blocking::Printer;
use crabprint::{Connection, Upload, Uploaded};

const USAGE: &str = "printer moonraker|octoprint|prusalink|bambu ADDRESS info | status | watch | upload FILE | print FILE | delete PATH | pause | resume | cancel";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let [system, address, command @ ..] = args.as_slice() else { return Err(USAGE.into()) };

    let mut connection = match *system {
        "moonraker" => Connection::moonraker(*address),
        "octoprint" => Connection::octoprint(*address),
        "prusalink" => Connection::prusalink(*address),
        #[cfg(feature = "bambu")]
        "bambu" => {
            let serial = std::env::var("CRABPRINT_SERIAL").map_err(|_| "the serial number goes in CRABPRINT_SERIAL")?;

            Connection::bambu(*address, serial)
        }
        _ => return Err(USAGE.into()),
    };

    if let Ok(key) = std::env::var("CRABPRINT_KEY") {
        connection = connection.key(key);
    }

    if let (Ok(user), Ok(password)) = (std::env::var("CRABPRINT_USER"), std::env::var("CRABPRINT_PASSWORD")) {
        connection = connection.login(user, password);
    }

    let printer = Printer::new(connection)?;

    match command {
        ["info"] => println!("{:#?}", printer.info()?),
        ["status"] => println!("{:#?}", printer.status()?),
        ["watch"] => {
            let mut watch = printer.watch(Duration::from_secs(2));

            loop {
                println!("{:?}", watch.next()?);
            }
        }

        [what @ ("upload" | "print"), file] => {
            let name = Path::new(file).file_name().and_then(|name| name.to_str()).ok_or("the file has no name")?;
            let sent = printer.upload(Upload::file(name, file))?;
            println!("Sent as {}", sent.path());

            if *what == "print" {
                printer.start(&sent)?;
                println!("Started");
            }
        }

        ["delete", path] => printer.delete(&Uploaded::at(*path))?,
        ["pause"] => printer.pause()?,
        ["resume"] => printer.resume()?,
        ["cancel"] => printer.cancel()?,
        _ => return Err(USAGE.into()),
    }

    Ok(())
}
