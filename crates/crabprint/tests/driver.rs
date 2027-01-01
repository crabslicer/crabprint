//! A made-up printer, with a driver as another project would write it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use crabprint::{Abilities, Driver, Error, Info, Kind, Printer, Result, State, Status, Upload, Uploaded, async_trait};

/// What the printer has, and which calls have reached it.
struct Inside {
    state: State,
    abilities: Abilities,
    file: Option<(String, Vec<u8>)>,
    calls: Vec<&'static str>,
}

#[derive(Clone)]
struct MadeUp(Arc<Mutex<Inside>>);

impl MadeUp {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Inside {
            state: State::Idle,
            abilities: Abilities::all(),
            file: None,
            calls: vec![],
        })))
    }

    fn in_state(self, state: State) -> Self {
        self.0.lock().unwrap().state = state;

        self
    }

    fn able(self, abilities: Abilities) -> Self {
        self.0.lock().unwrap().abilities = abilities;

        self
    }

    fn call(&self, name: &'static str, then: State) -> Result<()> {
        let mut inside = self.0.lock().unwrap();
        inside.calls.push(name);
        inside.state = then;

        Ok(())
    }

    fn calls(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().calls.clone()
    }
}

#[async_trait]
impl Driver for MadeUp {
    fn kind(&self) -> Kind {
        Kind::Other("made-up".into())
    }

    fn abilities(&self) -> Abilities {
        self.0.lock().unwrap().abilities
    }

    async fn info(&self) -> Result<Info> {
        let mut info = Info::new(self.kind());
        info.name = Some("workshop".into());
        info.ready = true;

        Ok(info)
    }

    async fn status(&self) -> Result<Status> {
        let inside = self.0.lock().unwrap();

        let mut status = Status::new(inside.state);
        status.file = inside.file.as_ref().map(|(name, _)| name.clone());

        Ok(status)
    }

    async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        let name = upload.name().to_owned();
        let mut pieces = upload.open().await?;
        let mut content = vec![];

        while let Some(piece) = pieces.next().await.map_err(Error::File)? {
            content.extend_from_slice(&piece);
        }

        assert_eq!(content.len() as u64, pieces.size());

        let mut inside = self.0.lock().unwrap();
        inside.calls.push("upload");
        inside.file = Some((name.clone(), content));

        Ok(Uploaded::at(name))
    }

    /// Does not care about the largest size, which a driver should.
    async fn download(&self, _file: &Uploaded, _largest: usize) -> Result<Bytes> {
        let inside = self.0.lock().unwrap();

        inside.file.as_ref().map(|(_, content)| content.clone().into()).ok_or(Error::Missing)
    }

    async fn delete(&self, _file: &Uploaded) -> Result<()> {
        let mut inside = self.0.lock().unwrap();
        inside.calls.push("delete");
        inside.file = None;

        Ok(())
    }

    async fn start(&self, _file: &Uploaded) -> Result<()> {
        self.call("start", State::Printing)
    }

    async fn pause(&self) -> Result<()> {
        self.call("pause", State::Paused)
    }

    async fn resume(&self) -> Result<()> {
        self.call("resume", State::Printing)
    }

    async fn cancel(&self) -> Result<()> {
        self.call("cancel", State::Canceled)
    }
}

/// Can only be looked at.
struct OnlyWatched;

#[async_trait]
impl Driver for OnlyWatched {
    fn kind(&self) -> Kind {
        Kind::Other("only watched".into())
    }

    /// Says too much.
    fn abilities(&self) -> Abilities {
        Abilities::all()
    }

    async fn info(&self) -> Result<Info> {
        Ok(Info::new(self.kind()))
    }

    async fn status(&self) -> Result<Status> {
        Ok(Status::new(State::Idle))
    }
}

#[tokio::test]
async fn a_printer_with_its_own_driver_prints_like_any_other() {
    let made_up = MadeUp::new();
    let printer = Printer::custom(made_up.clone());
    let content = vec![7; 150_000];

    let sent = printer.upload(Upload::bytes("bracket.gcode", content.clone())).await.unwrap();
    printer.start(&sent).await.unwrap();
    printer.pause().await.unwrap();
    printer.resume().await.unwrap();
    printer.cancel().await.unwrap();

    assert_eq!(printer.kind(), Kind::Other("made-up".into()));
    assert_eq!(printer.info().await.unwrap().name.as_deref(), Some("workshop"));
    assert_eq!(printer.status().await.unwrap().file.as_deref(), Some("bracket.gcode"));
    assert_eq!(printer.download(&sent, 150_000).await.unwrap(), content);
    assert_eq!(made_up.calls(), ["upload", "start", "pause", "resume", "cancel"]);
}

#[tokio::test]
async fn a_print_is_not_started_while_the_printer_is_not_free() {
    for state in [State::Printing, State::Paused, State::Starting, State::Occupied, State::NeedsAttention] {
        let made_up = MadeUp::new().in_state(state);

        let error = Printer::custom(made_up.clone()).start(&Uploaded::at("bracket.gcode")).await.unwrap_err();

        assert_eq!(matches!(error, Error::Busy), state.is_busy(), "{state:?}: {error}");
        assert!(matches!(error, Error::Busy | Error::NotReady(_)), "{state:?}: {error}");
        assert!(made_up.calls().is_empty(), "{state:?}");
    }
}

#[tokio::test]
async fn a_driver_gets_no_name_with_a_folder_in_it() {
    let made_up = MadeUp::new();

    let sent = Printer::custom(made_up.clone()).upload(Upload::bytes("../bracket.gcode", "G28")).await;

    assert!(matches!(sent, Err(Error::Setup(_))));
    assert!(made_up.calls().is_empty());
}

#[tokio::test]
async fn a_file_that_is_too_large_is_not_given_even_if_the_driver_does() {
    let printer = Printer::custom(MadeUp::new());
    let sent = printer.upload(Upload::bytes("bracket.gcode", "G28")).await.unwrap();

    assert!(matches!(printer.download(&sent, 2).await, Err(Error::TooLarge)));
    assert_eq!(printer.download(&sent, 3).await.unwrap(), "G28");
}

#[tokio::test]
async fn a_file_is_deleted_unless_it_is_printing() {
    let made_up = MadeUp::new();
    let printer = Printer::custom(made_up.clone());
    let sent = printer.upload(Upload::bytes("bracket.gcode", "G28")).await.unwrap();
    printer.start(&sent).await.unwrap();

    assert!(matches!(printer.delete(&sent).await, Err(Error::Busy)));
    assert!(matches!(printer.delete(&Uploaded::at("..")).await, Err(Error::Setup(_))));

    printer.cancel().await.unwrap();
    printer.delete(&sent).await.unwrap();

    assert!(matches!(printer.download(&sent, 3).await, Err(Error::Missing)));
    assert_eq!(made_up.calls(), ["upload", "start", "cancel", "delete"]);
}

#[tokio::test]
async fn what_a_printer_is_not_able_to_do_never_reaches_its_driver() {
    let mut abilities = Abilities::all();
    abilities.start = false;
    abilities.pause = false;

    let made_up = MadeUp::new().able(abilities);
    let printer = Printer::custom(made_up.clone());

    assert_eq!(printer.abilities(), abilities);
    assert!(matches!(printer.start(&Uploaded::at("bracket.gcode")).await, Err(Error::Setup(_))));
    assert!(matches!(printer.pause().await, Err(Error::Setup(_))));
    assert!(made_up.calls().is_empty());
}

#[tokio::test]
async fn calls_that_a_driver_leaves_out_give_an_error() {
    let printer = Printer::custom(OnlyWatched);
    let file = Uploaded::at("bracket.gcode");

    assert!(matches!(printer.upload(Upload::bytes("bracket.gcode", "G28")).await, Err(Error::Setup(_))));
    assert!(matches!(printer.download(&file, 100).await, Err(Error::Setup(_))));
    assert!(matches!(printer.delete(&file).await, Err(Error::Setup(_))));
    assert!(matches!(printer.start(&file).await, Err(Error::Setup(_))));
    assert!(matches!(printer.pause().await, Err(Error::Setup(_))));
    assert!(matches!(printer.resume().await, Err(Error::Setup(_))));
    assert_eq!(printer.cancel().await.unwrap_err().to_string(), "this kind of printer can't cancel");
}

#[tokio::test]
async fn a_printer_with_its_own_driver_can_be_followed() {
    let made_up = MadeUp::new();
    let printer = Printer::custom(made_up.clone());
    let mut watch = printer.watch(Duration::from_millis(100));

    let first = watch.next().await.unwrap();
    printer.start(&Uploaded::at("bracket.gcode")).await.unwrap();
    let second = watch.next().await.unwrap();

    assert_eq!((first.state, second.state), (State::Idle, State::Printing));
}

#[test]
fn only_the_kind_is_shown_for_debugging() {
    let shown = format!("{:?}", Printer::custom(OnlyWatched));

    assert!(shown.contains("only watched"), "{shown}");
}

#[cfg(feature = "blocking")]
#[test]
fn it_also_works_without_async() {
    let printer = crabprint::blocking::Printer::custom(MadeUp::new()).unwrap();

    let sent = printer.upload(Upload::bytes("bracket.gcode", "G28")).unwrap();
    printer.start(&sent).unwrap();

    assert_eq!(printer.status().unwrap().state, State::Printing);
}
