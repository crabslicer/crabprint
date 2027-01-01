<div align="center">
  <img src="docs/logo.svg" alt="" width="180">
  <h1>CrabPrint</h1>
  <p><strong>Talks to 3D printers from Rust: sends files, starts prints and follows them.</strong></p>
</div>

<br>

CrabPrint is a library for apps and servers that use 3D printers on their own network. It knows nothing about slicing:
it takes a finished file, gives it to the printer, and tells how the print is going.

> [!IMPORTANT]
> CrabPrint is new. It is tested with OctoPrint 2.0.3 and its virtual printer, with Moonraker and a simulated Klipper, and
> against stand-ins for PrusaLink and Bambu Lab, but not yet with a real printer. Nothing is published to crates.io yet.

## Use it

```toml
[dependencies]
crabprint = { git = "https://github.com/crabslicer/crabprint" }
```

```rust
use crabprint::{Connection, Printer, Upload};

let printer = Printer::new(Connection::moonraker("192.168.1.50").key("the API key"))?;
let sent = printer.upload(Upload::file("bracket.gcode", "out/bracket.gcode")).await?;
printer.start(&sent).await?;

let mut watch = printer.watch(Duration::from_secs(2));
loop {
    let status = watch.next().await?;
    println!("{:?}, {:?} done", status.state, status.progress);
}
```

Other printers differ only in the connection:

```rust
Connection::octoprint("192.168.1.50").key("the API key")
Connection::prusalink("192.168.1.50").login("maker", "the password")
```

PrusaLink's user name and password are in the printer's network settings. Files go to the first storage that takes them,
or to the one in `.storage("usb")`.

### Bambu Lab

This needs the feature `bambu`:

```toml
crabprint = { git = "https://github.com/crabslicer/crabprint", features = ["bambu"] }
```

```rust
let printer = Printer::new(Connection::bambu("192.168.1.50", "the serial number").key("the access code"))?;
let sent = printer.upload(Upload::file("bracket.gcode.3mf", "out/bracket.gcode.3mf")).await?;
printer.start(&sent.from_slots([Some(0)])).await?;
```

- **The printer's settings decide what works.** Following it needs LAN mode. Start, pause, resume and cancel also
  need Developer Mode, and give the error `Locked` without it. In LAN mode the printer does not
  use Bambu Lab's cloud, nor the phone app.
- **It takes sliced `.gcode.3mf` files**, and not plain G-code.
- **Filament** comes from the spool outside, or with `from_slots` from the AMS, with one slot for each filament in the
  file. Look at your first print: this is from notes that don't agree with each other.
- **The printer has to prove who it is** before it gets the access code, with a certificate from Bambu Lab for its serial
  number. A new model may have one that CrabPrint does not know yet. Please open an issue then.
- **It is asked for its status over one connection**, which stays open while the `Printer` is there.

CrabPrint uses only the local network, and only what the printer's own settings allow. It has nothing of Bambu Lab's
network plugin.

It is async, on Tokio. With the feature `blocking`, `crabprint::blocking` has the same calls for programs without async.

To try it on a printer:

```bash
cargo run --features blocking --example printer -- moonraker 192.168.1.50 info
```

It takes `octoprint`, `prusalink` and `bambu` too, and also does `status`, `watch`, `upload FILE`, `print FILE`,
`delete PATH`, `pause`, `resume` and `cancel`. An API key goes in the environment variable `CRABPRINT_KEY`, and a login in `CRABPRINT_USER` and
`CRABPRINT_PASSWORD`. For Bambu Lab, the key is the access code, the serial number goes in `CRABPRINT_SERIAL`,
and the features are `blocking,bambu`.

## What to expect

- **A print is never started twice.** Starting is not tried again by itself. When the answer is lost, the error is
  `NoAnswer`: the print may have started, so look at the status first.
- **Uploading starts nothing.** Starting is a call of its own, and a busy printer refuses it.
- **Errors say what to do.** A wrong key, a printer that is off, one that is busy and one that needs attention are
  different errors.
- **Nothing is saved.** The address and the key come from you, and are not written to files or logs. The key is not sent
  on to another address. Use `https://` if others share the network, for over `http://` it can be read.
- **Large files need little memory.** They are read while they are sent.
- **A print can be fetched back.** With Moonraker and OctoPrint, `download` gets its file, and `position` in the status
  tells how many bytes of it the printer has read.
- **Deleting is for good,** and only for files: `delete` refuses folders, and the file that is printing.

The printer has to be within reach: a server in the cloud needs a VPN, or a program near the printer.

## Printers

- [x] Klipper, through [Moonraker](https://moonraker.readthedocs.io)
- [x] [OctoPrint](https://octoprint.org)
- [x] Prusa, through [PrusaLink](https://github.com/prusa3d/Prusa-Link-Web/tree/master/spec) on the local network
- [x] Bambu Lab, on the local network

What else is left is in the [issues](https://github.com/crabslicer/crabprint/issues). Have a printer? [Trying it out](https://github.com/crabslicer/crabprint/issues/1) helps the most.

Each has a Cargo feature: `moonraker`, `octoprint`, `prusalink` and `bambu`. All but `bambu`, which needs more libraries,
are on by default. Turn the default off to take only what you need.

Each is written from public documentation of how the printer is spoken to. Please don't bring in code from OrcaSlicer or
other slicers: their license is another one.

### Your own kind of printer

A printer that CrabPrint does not know needs a `Driver`, which can be in another project, open or closed:

```rust
use crabprint::{Abilities, Driver, Info, Kind, Printer, Result, State, Status, async_trait};

struct LabPrinter;

#[async_trait]
impl Driver for LabPrinter {
    fn kind(&self) -> Kind {
        Kind::Other("lab-printer".into())
    }

    fn abilities(&self) -> Abilities {
        Abilities::none()
    }

    async fn info(&self) -> Result<Info> {
        Ok(Info::new(self.kind()))
    }

    async fn status(&self) -> Result<Status> {
        Ok(Status::new(State::Idle)) // Ask the printer here.
    }
}

let printer = Printer::custom(LabPrinter);
```

It can then be used and followed like any other printer. `upload`, `download`, `delete`, `start`, `pause`, `resume` and
`cancel` are added in the same way, each with its ability. CrabPrint checks files' names, and that the printer is free before a start.
The rest is up to the driver, and the documentation of `Driver` tells what it has to keep to.
[driver.rs](crates/crabprint/tests/driver.rs) has a whole one.

## Development

`cargo test --all-features` runs the tests, which need no printer.
[virtual_octoprint.rs](crates/crabprint/tests/virtual_octoprint.rs) and
[virtual_moonraker.rs](crates/crabprint/tests/virtual_moonraker.rs) test with the real OctoPrint and Moonraker and a printer
that is only simulated, and tell how to set that up.

Give code vertical space. A blank line goes between the steps of a function: around `if`, `match`, loops and other
statements of several lines, before the last expression, and between what a test sets up and what it asserts. Short lines
that belong together stay together, and so do a comment and what it is about. Fields and variants with a comment of their
own get a blank line before them.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), as you like. CrabPrint is a sibling of
[CrabSlicer](https://github.com/crabslicer/crabslicer) and [CrabMesh](https://github.com/crabslicer/crabmesh), and is
not made or endorsed by any maker of printers.
