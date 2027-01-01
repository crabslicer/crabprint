<div align="center">
  <img src="docs/logo.svg" alt="" width="180">
  <h1>CrabPrint</h1>
  <p><strong>Talks to 3D printers from Rust: sends files, starts prints and follows them.</strong></p>
</div>

<br>

CrabPrint is a library for apps and servers that use 3D printers on their own network. It knows nothing about slicing:
it takes a finished file, gives it to the printer, and tells how the print is going.

> [!IMPORTANT]
> CrabPrint is new. It is tested with OctoPrint 2.0.3 and its virtual printer, and against stand-ins for Moonraker
> and PrusaLink, but not yet with a real printer. Nothing is published to crates.io yet.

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

It is async, on Tokio. With the feature `blocking`, `crabprint::blocking` has the same calls for programs without async.

To try it on a printer:

```bash
cargo run --features blocking --example printer -- moonraker 192.168.1.50 info
```

It takes `octoprint` and `prusalink` too, and also does `status`, `watch`, `upload FILE`, `print FILE`, `pause`, `resume`
and `cancel`. An API key goes in the environment variable `CRABPRINT_KEY`, and a login in `CRABPRINT_USER` and
`CRABPRINT_PASSWORD`.

## What to expect

- **A print is never started twice.** Starting is not tried again by itself. When the answer is lost, the error is
  `NoAnswer`: the print may have started, so look at the status first.
- **Uploading starts nothing.** Starting is a call of its own, and a busy printer refuses it.
- **Errors say what to do.** A wrong key, a printer that is off, one that is busy and one that needs attention are
  different errors.
- **Nothing is saved.** The address and the key come from you, and are not written to files or logs. The key is not sent
  on to another address. Use `https://` if others share the network, for over `http://` it can be read.
- **Large files need little memory.** They are read while they are sent.

The printer has to be within reach: a server in the cloud needs a VPN, or a program near the printer.

## Printers

- [x] Klipper, through [Moonraker](https://moonraker.readthedocs.io)
- [x] [OctoPrint](https://octoprint.org)
- [x] Prusa, through [PrusaLink](https://github.com/prusa3d/Prusa-Link-Web/tree/master/spec) on the local network
- [ ] Bambu Lab, on the local network ([#4](https://github.com/crabslicer/crabprint/issues/4))

What else is left is in the [issues](https://github.com/crabslicer/crabprint/issues). Have a printer? [Trying it out](https://github.com/crabslicer/crabprint/issues/1) helps the most.

Each has a Cargo feature, `moonraker`, `octoprint` and `prusalink`, and all are on by default. Turn the default off to take only
what you need.

Each is written from public documentation of how the printer is spoken to. Please don't bring in code from OrcaSlicer or
other slicers: their license is another one.

## Development

`cargo test --all-features` runs the tests, which need no printer.
[virtual_octoprint.rs](crates/crabprint/tests/virtual_octoprint.rs) tests with the real OctoPrint and its virtual printer,
and tells how to set that up.

Give code vertical space. A blank line goes between the steps of a function: around `if`, `match`, loops and other
statements of several lines, before the last expression, and between what a test sets up and what it asserts. Short lines
that belong together stay together, and so do a comment and what it is about. Fields and variants with a comment of their
own get a blank line before them.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), as you like. CrabPrint is a sibling of
[CrabSlicer](https://github.com/crabslicer/crabslicer) and [CrabMesh](https://github.com/crabslicer/crabmesh), and is
not made or endorsed by any maker of printers.
