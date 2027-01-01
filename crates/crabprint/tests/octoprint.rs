//! Against a stand-in for OctoPrint, which answers as its documentation says.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Multipart, Path, State as Shared};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use crabprint::{Connection, Error, Printer, State, Upload, Uploaded};
use serde_json::{Value, json};
use tokio::net::TcpListener;

const KEY: &str = "s3cret";

struct Fake {
    text: &'static str,

    /// Nothing when OctoPrint is not connected to its printer.
    flags: Option<&'static [&'static str]>,

    /// How much of the file's 1000 bytes is printed.
    place: Option<u32>,

    /// Answers in the shapes of version 2.
    second: bool,
    printing_file: Option<&'static str>,
    files: Vec<(String, Vec<u8>)>,
    commands: Vec<(String, Value)>,
}

type Shelf = Arc<Mutex<Fake>>;

fn fake() -> Fake {
    Fake {
        text: "OctoPrint 1.11.2",
        flags: Some(&["operational", "ready"]),
        place: None,
        second: false,
        printing_file: None,
        files: vec![],
        commands: vec![],
    }
}

fn no(status: StatusCode) -> Response {
    (status, json!({ "error": "no, says OctoPrint" }).to_string()).into_response()
}

fn stranger(headers: &HeaderMap) -> bool {
    headers.get("x-api-key").is_none_or(|key| key != KEY)
}

async fn version(Shared(shelf): Shared<Shelf>, headers: HeaderMap) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    let text = shelf.lock().unwrap().text;

    json!({ "api": "0.1", "server": "1.11.2", "text": text }).to_string().into_response()
}

async fn printer_now(Shared(shelf): Shared<Shelf>, headers: HeaderMap) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    let Some(on) = shelf.lock().unwrap().flags else { return no(StatusCode::CONFLICT) };
    let mut flags = json!({});

    for flag in ["operational", "paused", "printing", "pausing", "cancelling", "error", "ready", "closedOrError"] {
        flags[flag] = on.contains(&flag).into();
    }

    json!({
        "temperature": {
            "tool0": { "actual": 209.8, "target": 210.0, "offset": 0 },
            "bed": { "actual": 24.5, "target": null, "offset": 0 },
        },
        "state": { "text": "Some words", "flags": flags },
    })
    .to_string()
    .into_response()
}

async fn job(Shared(shelf): Shared<Shelf>, headers: HeaderMap) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    let fake = shelf.lock().unwrap();

    json!({
        "job": { "file": { "name": "part.gcode", "path": "folder/part.gcode", "origin": "local", "size": 1000 } },
        "progress": {
            "completion": fake.place.map(|place| f64::from(place) / 10.0), "filepos": fake.place,
            "printTime": fake.place.map(|_| 276), "printTimeLeft": fake.place.map(|_| 912),
        },
        "state": if fake.flags.is_some() { "Operational" } else { "Offline" },
    })
    .to_string()
    .into_response()
}

async fn upload(Shared(shelf): Shared<Shelf>, headers: HeaderMap, mut form: Multipart) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    let mut file = None;

    while let Some(field) = form.next_field().await.unwrap() {
        match field.name().unwrap() {
            "select" | "print" => assert_eq!(field.text().await.unwrap(), "false"),
            "file" => file = Some((field.file_name().unwrap().to_owned(), field.bytes().await.unwrap().to_vec())),
            other => panic!("unknown field {other}"),
        }
    }

    let (name, content) = file.unwrap();

    if !name.ends_with(".gcode") {
        return no(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    // It likes no spaces.
    let name = name.replace(' ', "_");
    let mut fake = shelf.lock().unwrap();

    if fake.printing_file == Some(&name) {
        return no(StatusCode::CONFLICT);
    }

    let about = json!({ "name": name, "path": name, "origin": "local" });
    fake.files.push((name, content));

    let answer = if fake.second {
        json!({ "file": about, "done": true, "effectiveSelect": false, "effectivePrint": false })
    } else {
        json!({ "files": { "local": about }, "done": true })
    };

    (StatusCode::CREATED, answer.to_string()).into_response()
}

async fn download(Shared(shelf): Shared<Shelf>, Path(path): Path<String>, headers: HeaderMap) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    match shelf.lock().unwrap().files.iter().find(|(name, _)| *name == path) {
        Some((_, content)) => content.clone().into_response(),
        None => no(StatusCode::NOT_FOUND),
    }
}

/// A path is a folder when a file is in it.
fn is_folder(fake: &Fake, path: &str) -> bool {
    fake.files.iter().any(|(name, _)| name.starts_with(&format!("{path}/")))
}

async fn about(Shared(shelf): Shared<Shelf>, Path(path): Path<String>, headers: HeaderMap) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    let fake = shelf.lock().unwrap();

    let kind = match fake.files.iter().any(|(name, _)| *name == path) {
        true => "machinecode",
        false if is_folder(&fake, &path) => "folder",
        false => return no(StatusCode::NOT_FOUND),
    };

    json!({ "name": path, "path": path, "type": kind, "origin": "local" }).to_string().into_response()
}

/// As the real one, this takes folders too, with all that is in them.
async fn delete(Shared(shelf): Shared<Shelf>, Path(path): Path<String>, headers: HeaderMap) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    let mut fake = shelf.lock().unwrap();

    if fake.printing_file == Some(&path) {
        return no(StatusCode::CONFLICT);
    }

    fake.files.retain(|(name, _)| *name != path && !name.starts_with(&format!("{path}/")));

    StatusCode::NO_CONTENT.into_response()
}

async fn command(shelf: Shelf, to: String, headers: HeaderMap, body: Bytes) -> Response {
    if stranger(&headers) {
        return no(StatusCode::FORBIDDEN);
    }

    assert_eq!(headers["content-type"], "application/json");

    if to == "gone.gcode" {
        return no(StatusCode::NOT_FOUND);
    }

    shelf.lock().unwrap().commands.push((to, serde_json::from_slice(&body).unwrap()));

    StatusCode::NO_CONTENT.into_response()
}

async fn start(fake: Fake) -> (Shelf, String) {
    let shelf = Arc::new(Mutex::new(fake));

    let to_job =
        |Shared(shelf): Shared<Shelf>, headers: HeaderMap, body: Bytes| command(shelf, "job".into(), headers, body);

    let to_file = |Shared(shelf): Shared<Shelf>, Path(path): Path<String>, headers: HeaderMap, body: Bytes| {
        command(shelf, path, headers, body)
    };

    let router = Router::new()
        .route("/api/version", get(version))
        .route("/api/printer", get(printer_now))
        .route("/api/job", get(job).post(to_job))
        .route("/api/files/local", post(upload))
        .route("/api/files/local/{*path}", post(to_file).get(about).delete(delete))
        .route("/downloads/files/local/{*path}", get(download))
        .with_state(shelf.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    (shelf, address)
}

fn printer(address: &str) -> Printer {
    Printer::new(Connection::octoprint(address).key(KEY)).unwrap()
}

#[tokio::test]
async fn says_who_it_is() {
    let (shelf, address) = start(fake()).await;
    let info = printer(&address).info().await.unwrap();

    assert_eq!((info.version.as_deref(), info.ready), (Some("1.11.2"), true));

    shelf.lock().unwrap().flags = None;

    assert!(!printer(&address).info().await.unwrap().ready);

    shelf.lock().unwrap().text = "PrusaLink 0.8.1";

    assert!(matches!(printer(&address).info().await, Err(Error::Unexpected(_))));
}

#[tokio::test]
async fn wants_a_key() {
    let (shelf, address) = start(fake()).await;

    for connection in [Connection::octoprint(&address), Connection::octoprint(&address).key("wrong")] {
        let printer = Printer::new(connection).unwrap();

        assert!(matches!(printer.info().await, Err(Error::Key)));
        assert!(matches!(printer.status().await, Err(Error::Key)));
        assert!(matches!(printer.upload(Upload::bytes("part.gcode", "G28")).await, Err(Error::Key)));
        assert!(matches!(printer.cancel().await, Err(Error::Key)));
    }

    assert!(shelf.lock().unwrap().files.is_empty());
}

#[tokio::test]
async fn sends_and_starts_under_the_name_it_was_given() {
    for second in [false, true] {
        let (shelf, address) = start(Fake { second, ..fake() }).await;
        let printer = printer(&address);
        let sent = printer.upload(Upload::bytes("my part é.gcode", "G28\n")).await.unwrap();

        assert_eq!(sent.path(), "my_part_é.gcode");
        assert!(shelf.lock().unwrap().commands.is_empty(), "an upload alone starts nothing");

        printer.start(&sent).await.unwrap();

        let fake = shelf.lock().unwrap();

        assert_eq!(fake.files, [("my_part_é.gcode".to_owned(), b"G28\n".to_vec())]);

        let select = json!({ "command": "select", "print": true });

        assert_eq!(fake.commands, [("my_part_é.gcode".to_owned(), select)]);
    }
}

#[tokio::test]
async fn gets_a_file_back() {
    let (shelf, address) = start(fake()).await;
    let file = Uploaded::at("folder/a b.gcode");
    shelf.lock().unwrap().files.push((file.path().into(), b"G28\n".to_vec()));
    let stranger = Printer::new(Connection::octoprint(&address).key("wrong")).unwrap();

    assert_eq!(printer(&address).download(&file, 4).await.unwrap(), "G28\n");
    assert!(matches!(printer(&address).download(&file, 3).await, Err(Error::TooLarge)));
    assert!(matches!(printer(&address).download(&Uploaded::at("gone.gcode"), 4).await, Err(Error::Missing)));
    assert!(matches!(stranger.download(&file, 4).await, Err(Error::Key)));
}

#[tokio::test]
async fn deletes_a_file_but_no_folder_and_not_the_one_that_is_printing() {
    let (shelf, address) = start(Fake { printing_file: Some("part.gcode"), ..fake() }).await;
    let named = |name: &str| (name.to_owned(), b"G28".to_vec());
    shelf.lock().unwrap().files = vec![named("part.gcode"), named("folder/a b.gcode"), named("folder/other.gcode")];
    let stranger = Printer::new(Connection::octoprint(&address).key("wrong")).unwrap();
    let printer = printer(&address);

    printer.delete(&Uploaded::at("folder/a b.gcode")).await.unwrap();

    assert!(matches!(printer.delete(&Uploaded::at("folder")).await, Err(Error::Missing)));
    assert!(matches!(printer.delete(&Uploaded::at("gone.gcode")).await, Err(Error::Missing)));
    assert!(matches!(printer.delete(&Uploaded::at("part.gcode")).await, Err(Error::Busy)));
    assert!(matches!(stranger.delete(&Uploaded::at("folder/other.gcode")).await, Err(Error::Key)));
    assert_eq!(shelf.lock().unwrap().files, [named("part.gcode"), named("folder/other.gcode")]);
}

#[tokio::test]
async fn starts_a_file_in_a_folder_with_an_odd_name() {
    let (shelf, address) = start(fake()).await;
    printer(&address).start(&Uploaded::at("a folder/50% #1?.gcode")).await.unwrap();

    assert_eq!(shelf.lock().unwrap().commands[0].0, "a folder/50% #1?.gcode");
}

#[tokio::test]
async fn tells_when_the_file_is_not_there() {
    let (_, address) = start(fake()).await;

    assert!(matches!(printer(&address).start(&Uploaded::at("gone.gcode")).await, Err(Error::Missing)));
}

#[tokio::test]
async fn keeps_away_from_what_is_printing() {
    let flags: &[&str] = &["operational", "printing"];

    let (shelf, address) =
        start(Fake { flags: Some(flags), printing_file: Some("part.gcode"), place: Some(10), ..fake() }).await;

    let printer = printer(&address);

    assert!(matches!(printer.upload(Upload::bytes("part.gcode", "G28")).await, Err(Error::Busy)));

    let other = printer.upload(Upload::bytes("other.gcode", "G28")).await.unwrap();

    assert!(matches!(printer.start(&other).await, Err(Error::Busy)));
    assert!(shelf.lock().unwrap().commands.is_empty());
}

#[tokio::test]
async fn tells_why_a_file_is_refused() {
    let (_, address) = start(fake()).await;
    let error = printer(&address).upload(Upload::bytes("part.txt", "G28")).await.unwrap_err();

    assert!(matches!(&error, Error::Refused { status: 415, message } if message == "no, says OctoPrint"), "{error:?}");
}

#[tokio::test]
async fn pauses_resumes_and_cancels() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);
    printer.pause().await.unwrap();
    printer.resume().await.unwrap();
    printer.cancel().await.unwrap();

    let commands: Vec<Value> = shelf.lock().unwrap().commands.iter().map(|(_, body)| body.clone()).collect();
    let pause = |action| json!({ "command": "pause", "action": action });

    assert_eq!(commands, [pause("pause"), pause("resume"), json!({ "command": "cancel" })]);
}

#[tokio::test]
async fn does_not_resume_what_is_still_pausing() {
    let flags: &[&str] = &["operational", "printing", "pausing"];
    let (shelf, address) = start(Fake { flags: Some(flags), ..fake() }).await;

    assert!(matches!(printer(&address).resume().await, Err(Error::NotReady(_))));
    assert!(shelf.lock().unwrap().commands.is_empty());
}

#[tokio::test]
async fn status() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);
    let idle = printer.status().await.unwrap();

    assert_eq!((idle.state, idle.file, idle.progress, idle.printed), (State::Idle, None, None, None));

    let cases: [(&'static [&'static str], u32, State); 8] = [
        (&["operational", "printing"], 250, State::Printing),
        (&["operational", "printing", "cancelling"], 250, State::Printing),
        (&["operational", "printing", "pausing"], 250, State::Printing),
        (&["operational", "paused"], 250, State::Paused),
        (&["operational", "ready"], 1000, State::Finished),
        (&["operational", "ready"], 0, State::Idle),
        (&["error", "closedOrError"], 250, State::NeedsAttention),
        (&[], 0, State::Unknown),
    ];

    for (flags, place, expected) in cases {
        {
            let mut fake = shelf.lock().unwrap();
            (fake.flags, fake.place) = (Some(flags), Some(place));
        }

        let status = printer.status().await.unwrap();

        assert_eq!(status.state, expected, "{flags:?}");
        assert_eq!(status.message.is_some(), expected == State::NeedsAttention);
        assert_eq!(status.remaining, expected.is_busy().then_some(Duration::from_secs(912)));

        if expected.is_busy() {
            assert_eq!((status.file.as_deref(), status.progress), (Some("folder/part.gcode"), Some(0.25)));
            assert_eq!(status.position, Some(250));
            assert_eq!(status.printed, Some(Duration::from_secs(276)));
        }

        assert_eq!(status.nozzle.unwrap().target, 210.0);
        assert_eq!(status.bed.unwrap().target, 0.0);
    }
}

#[tokio::test]
async fn octoprint_without_its_printer() {
    let (shelf, address) = start(Fake { flags: None, ..fake() }).await;
    let printer = printer(&address);
    let status = printer.status().await.unwrap();

    assert_eq!((status.state, status.message.as_deref()), (State::NeedsAttention, Some("Offline")));
    assert!(matches!(printer.start(&Uploaded::at("part.gcode")).await, Err(Error::NotReady(_))));
    assert!(shelf.lock().unwrap().commands.is_empty());
}
