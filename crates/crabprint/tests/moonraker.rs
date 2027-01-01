//! Against a stand-in for Moonraker, which answers as its documentation says, and as the real one did
//! in virtual_moonraker.rs.

use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State as Shared};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use crabprint::{Connection, Error, Printer, State, Upload, Uploaded};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct Fake {
    key: Option<&'static str>,
    klipper: &'static str,
    version: &'static str,
    state: &'static str,

    /// Answers without the "result" around them, as the documentation shows them.
    bare: bool,

    /// In seconds, and without the time before the first filament.
    printed: f64,
    rename: Option<&'static str>,
    slow_start: bool,
    files: Vec<(String, Vec<u8>)>,
    root: String,
    commands: Vec<String>,
}

type Shelf = Arc<Mutex<Fake>>;

fn fake() -> Fake {
    Fake {
        key: None,
        klipper: "ready",
        version: "v0.9.3",
        state: "standby",
        bare: false,
        printed: 600.0,
        rename: None,
        slow_start: false,
        files: vec![],
        root: String::new(),
        commands: vec![],
    }
}

fn no(status: u16, message: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap();
    let traceback =
        format!("Traceback\n\n  File \"x.py\", line 1\n\nmoonraker.utils.exceptions.ServerError: {message}\n");
    let body = json!({
        "error": { "code": status.as_u16(), "message": status.canonical_reason(), "traceback": traceback },
    });

    (status, body.to_string()).into_response()
}

fn yes(fake: &Fake, result: Value) -> Response {
    if fake.bare { result.to_string() } else { json!({ "result": result }).to_string() }.into_response()
}

/// What is wrong before anything else is looked at.
fn guard(fake: &Fake, headers: &HeaderMap, klipper: bool) -> Option<Response> {
    if fake.key.is_some_and(|key| headers.get("x-api-key").is_none_or(|given| given != key)) {
        return Some(no(401, "Unauthorized"));
    }

    (klipper && fake.klipper == "disconnected").then(|| no(503, "Klippy Host not connected"))
}

async fn server_info(Shared(shelf): Shared<Shelf>, headers: HeaderMap) -> Response {
    let fake = shelf.lock().unwrap();

    guard(&fake, &headers, false)
        .unwrap_or_else(|| yes(&fake, json!({ "klippy_state": fake.klipper, "moonraker_version": fake.version })))
}

async fn printer_info(Shared(shelf): Shared<Shelf>, headers: HeaderMap) -> Response {
    let fake = shelf.lock().unwrap();

    guard(&fake, &headers, true).unwrap_or_else(|| yes(&fake, json!({ "state": "ready", "hostname": "voron" })))
}

async fn query(Shared(shelf): Shared<Shelf>, headers: HeaderMap, body: Bytes) -> Response {
    let fake = shelf.lock().unwrap();

    if let Some(answer) = guard(&fake, &headers, true) {
        return answer;
    }

    let asked: Value = serde_json::from_slice(&body).unwrap();

    assert!(asked["objects"].as_object().unwrap().contains_key("print_stats"));

    yes(
        &fake,
        json!({ "eventtime": 1.5, "status": {
            "webhooks": { "state": fake.klipper, "state_message": "MCU 'mcu' shutdown" },
            "print_stats": {
                "state": fake.state, "filename": if fake.state == "standby" { "" } else { "part.gcode" },
                "print_duration": fake.printed, "message": "",
            },
            "virtual_sdcard": { "progress": 0.25, "file_position": 2500 },
            "extruder": { "temperature": 209.8, "target": 210.0 },
            "heater_bed": { "temperature": 60.1, "target": 60.0 },
        }}),
    )
}

async fn upload(Shared(shelf): Shared<Shelf>, headers: HeaderMap, mut form: Multipart) -> Response {
    let refused = guard(&shelf.lock().unwrap(), &headers, false);

    if let Some(answer) = refused {
        return answer;
    }

    let (mut root, mut file) = (String::new(), None);

    while let Some(field) = form.next_field().await.unwrap() {
        match field.name().unwrap() {
            "root" => root = field.text().await.unwrap(),
            "file" => {
                // Moonraker reads the plain file name alone, so it has to be there.
                let disposition = field.headers()["content-disposition"].as_bytes().to_vec();

                assert!(String::from_utf8(disposition).unwrap().contains("; filename=\""));

                let name = field.file_name().unwrap().to_owned();
                file = Some((name, field.bytes().await.unwrap().to_vec()));
            }

            other => panic!("unknown field {other}"),
        }
    }

    let mut fake = shelf.lock().unwrap();
    let (name, content) = file.unwrap();
    let name = fake.rename.map_or(name, str::to_owned);

    if name == "part.gcode" && ["printing", "paused"].contains(&fake.state) {
        return no(403, "File is loaded, upload not permitted");
    }

    if name == "forbidden.gcode" {
        return no(403, "Not in this folder");
    }

    fake.files.push((name.clone(), content));
    fake.root = root;

    let item = json!({ "item": { "path": name, "root": "gcodes" }, "print_started": false });

    (StatusCode::CREATED, yes(&fake, item)).into_response()
}

async fn download(Shared(shelf): Shared<Shelf>, Path(path): Path<String>, headers: HeaderMap) -> Response {
    let fake = shelf.lock().unwrap();

    if let Some(answer) = guard(&fake, &headers, false) {
        return answer;
    }

    match fake.files.iter().find(|(name, _)| *name == path) {
        Some((_, content)) => content.clone().into_response(),
        None => no(404, "File does not exist"),
    }
}

async fn delete(Shared(shelf): Shared<Shelf>, Path(path): Path<String>, headers: HeaderMap) -> Response {
    let mut fake = shelf.lock().unwrap();

    if let Some(answer) = guard(&fake, &headers, false) {
        return answer;
    }

    if path == "part.gcode" && ["printing", "paused"].contains(&fake.state) {
        return no(403, "File is loaded, DELETE not permitted");
    }

    let before = fake.files.len();
    fake.files.retain(|(name, _)| *name != path);

    if fake.files.len() == before {
        return no(400, &format!("Invalid file path: gcodes/{path}"));
    }

    yes(&fake, json!({ "item": { "path": path, "root": "gcodes" }, "action": "delete_file" }))
}

async fn command(
    Shared(shelf): Shared<Shelf>,
    Path(command): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let slow = {
        let mut fake = shelf.lock().unwrap();

        if let Some(answer) = guard(&fake, &headers, true) {
            return answer;
        }

        let file =
            serde_json::from_slice::<Value>(&body).ok().and_then(|body| Some(body["filename"].as_str()?.to_owned()));

        if file.as_deref() == Some("gone.gcode") {
            return no(400, "Unable to open file");
        }

        if file.as_deref() == Some("odd.gcode") {
            return no(400, "Something else");
        }

        fake.commands.push([Some(command), file].into_iter().flatten().collect::<Vec<_>>().join(" "));

        fake.slow_start
    };

    if slow {
        // Goes away in the middle of the work, as a printer that loses its network does.
        panic!("gone, as the test wants");
    }

    yes(&shelf.lock().unwrap(), json!("ok"))
}

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    address
}

async fn start(fake: Fake) -> (Shelf, String) {
    let shelf = Arc::new(Mutex::new(fake));

    let router = Router::new()
        .route("/server/info", get(server_info))
        .route("/printer/info", get(printer_info))
        .route("/printer/objects/query", post(query))
        .route("/server/files/upload", post(upload))
        .route("/server/files/gcodes/{*path}", get(download).delete(delete))
        .route("/printer/print/{command}", post(command))
        .layer(DefaultBodyLimit::disable())
        .with_state(shelf.clone());

    (shelf, serve(router).await)
}

fn printer(address: &str) -> Printer {
    Printer::new(Connection::moonraker(address)).unwrap()
}

#[tokio::test]
async fn says_who_it_is() {
    for bare in [false, true] {
        let (_, address) = start(Fake { bare, ..fake() }).await;
        let info = printer(&address).info().await.unwrap();

        assert_eq!((info.name.as_deref(), info.version.as_deref(), info.ready), (Some("voron"), Some("v0.9.3"), true));
    }

    let (_, address) = start(Fake { klipper: "disconnected", ..fake() }).await;
    let info = printer(&address).info().await.unwrap();

    assert_eq!((info.name, info.ready), (None, false));

    let (_, address) = start(Fake { version: "?", ..fake() }).await;

    assert_eq!(printer(&address).info().await.unwrap().version, None);
}

#[tokio::test]
async fn wants_the_right_key() {
    let (_, address) = start(Fake { key: Some("s3cret"), ..fake() }).await;

    assert!(matches!(printer(&address).info().await, Err(Error::Key)));

    let with = |key: &str| Printer::new(Connection::moonraker(&address).key(key));

    assert!(matches!(with("wrong").unwrap().status().await, Err(Error::Key)));

    let right = with("s3cret").unwrap();

    assert!(right.info().await.unwrap().ready);
    assert!(!format!("{right:?} {:?}", Connection::moonraker(&address).key("s3cret")).contains("s3cret"));
    assert!(matches!(with("line\nbreak"), Err(Error::Setup(_))));
}

#[tokio::test]
async fn sends_bytes_and_starts_them() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);
    let sent = printer.upload(Upload::bytes("my part é.gcode", "G28\n")).await.unwrap();

    assert_eq!(sent.path(), "my part é.gcode");
    assert!(shelf.lock().unwrap().commands.is_empty(), "an upload alone starts nothing");

    printer.start(&sent).await.unwrap();

    let fake = shelf.lock().unwrap();

    assert_eq!(fake.files, [("my part é.gcode".to_owned(), b"G28\n".to_vec())]);
    assert_eq!((fake.root.as_str(), fake.commands.as_slice()), ("gcodes", &["start my part é.gcode".to_owned()][..]));
}

#[tokio::test]
async fn sends_a_large_file_and_tells_how_far_it_is() {
    let (shelf, address) = start(fake()).await;
    let content: Vec<u8> = (0..5_000_000u32).map(|n| (n % 251) as u8).collect();
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(&content).unwrap();

    let told = Arc::new(Mutex::new(vec![]));
    let tell = told.clone();

    let upload =
        Upload::file("big.gcode", file.path()).on_progress(move |now, all| tell.lock().unwrap().push((now, all)));

    printer(&address).upload(upload).await.unwrap();

    assert!(shelf.lock().unwrap().files[0].1 == content);

    let told = told.lock().unwrap();

    assert!(told.len() > 10 && told.is_sorted());
    assert_eq!(told.last(), Some(&(5_000_000, 5_000_000)));
}

#[tokio::test]
async fn gets_a_file_back() {
    let (shelf, address) = start(Fake { key: Some("s3cret"), ..fake() }).await;
    let content: Vec<u8> = (0..3_000_000).map(|n| n as u8).collect();
    let odd = "folder/ünï a&b #2 50%.gcode";
    shelf.lock().unwrap().files.push((odd.into(), content.clone()));
    let with_key = Printer::new(Connection::moonraker(&address).key("s3cret")).unwrap();

    assert!(with_key.abilities().download);
    assert_eq!(with_key.download(&Uploaded::at(odd), content.len()).await.unwrap(), content);
    assert!(matches!(with_key.download(&Uploaded::at(odd), content.len() - 1).await, Err(Error::TooLarge)));
    assert!(matches!(with_key.download(&Uploaded::at("gone.gcode"), 9).await, Err(Error::Missing)));
    assert!(matches!(printer(&address).download(&Uploaded::at(odd), 9).await, Err(Error::Key)));
}

#[tokio::test]
async fn deletes_a_file_but_not_the_one_that_is_printing() {
    let (shelf, address) = start(Fake { key: Some("s3cret"), state: "printing", ..fake() }).await;
    let odd = "folder/ünï a&b #2 50%.gcode";
    let named = |name: &str| (name.to_owned(), b"G28".to_vec());
    shelf.lock().unwrap().files = vec![named("part.gcode"), named(odd), named("other.gcode")];
    let with_key = Printer::new(Connection::moonraker(&address).key("s3cret")).unwrap();

    with_key.delete(&Uploaded::at(odd)).await.unwrap();
    with_key.delete(&Uploaded::at("/other.gcode")).await.unwrap();

    assert!(with_key.abilities().delete);
    assert!(matches!(with_key.delete(&Uploaded::at("part.gcode")).await, Err(Error::Busy)));
    assert!(matches!(with_key.delete(&Uploaded::at(odd)).await, Err(Error::Missing)));
    assert!(matches!(printer(&address).delete(&Uploaded::at("part.gcode")).await, Err(Error::Key)));
    assert_eq!(shelf.lock().unwrap().files, [named("part.gcode")]);
}

#[tokio::test]
async fn deletes_nothing_that_is_not_the_path_of_a_file() {
    let (shelf, address) = start(fake()).await;
    shelf.lock().unwrap().files.push(("part.gcode".into(), vec![]));

    for path in ["", "/", ".", "..", "folder/", "folder//part.gcode", "../part.gcode", "folder/../part.gcode", "a\nb"] {
        let deleted = printer(&address).delete(&Uploaded::at(path)).await;

        assert!(matches!(deleted, Err(Error::Setup(_))), "{path:?}: {deleted:?}");
    }

    assert_eq!(shelf.lock().unwrap().files.len(), 1);
}

#[tokio::test]
async fn sends_an_empty_file() {
    let (shelf, address) = start(fake()).await;
    printer(&address).upload(Upload::bytes("empty.gcode", "")).await.unwrap();

    assert_eq!(shelf.lock().unwrap().files[0].1, b"");
}

#[tokio::test]
async fn starts_what_the_printer_called_it() {
    let (shelf, address) = start(Fake { rename: Some("part_1.gcode"), ..fake() }).await;
    let printer = printer(&address);
    let sent = printer.upload(Upload::bytes("part.gcode", "G28\n")).await.unwrap();
    printer.start(&sent).await.unwrap();

    assert_eq!(shelf.lock().unwrap().commands, ["start part_1.gcode"]);
}

#[tokio::test]
async fn starts_nothing_on_a_printer_that_can_not() {
    let file = Uploaded::at("part.gcode");

    for state in ["printing", "paused"] {
        let (shelf, address) = start(Fake { state, ..fake() }).await;

        assert!(matches!(printer(&address).start(&file).await, Err(Error::Busy)));
        assert!(shelf.lock().unwrap().commands.is_empty());
    }

    for klipper in ["startup", "shutdown", "error", "disconnected"] {
        let (shelf, address) = start(Fake { klipper, ..fake() }).await;

        assert!(matches!(printer(&address).start(&file).await, Err(Error::NotReady(_))), "{klipper}");
        assert!(shelf.lock().unwrap().commands.is_empty());
    }
}

#[tokio::test]
async fn a_start_without_an_answer_is_not_tried_again() {
    let (shelf, address) = start(Fake { slow_start: true, ..fake() }).await;
    let error = printer(&address).start(&Uploaded::at("part.gcode")).await.unwrap_err();

    assert!(matches!(error, Error::NoAnswer(_)), "{error:?}");
    assert_eq!(shelf.lock().unwrap().commands.len(), 1);
}

#[tokio::test]
async fn pauses_resumes_and_cancels() {
    let (shelf, address) = start(Fake { state: "printing", ..fake() }).await;
    let printer = printer(&address);
    printer.pause().await.unwrap();

    assert!(matches!(printer.resume().await, Err(Error::NotReady(_))), "it still prints");

    shelf.lock().unwrap().state = "paused";
    printer.resume().await.unwrap();
    printer.cancel().await.unwrap();

    assert_eq!(shelf.lock().unwrap().commands, ["pause", "resume", "cancel"]);
}

#[tokio::test]
async fn controls_nothing_when_nothing_prints() {
    for (klipper, state, why) in [("ready", "complete", "nothing is printing"), ("shutdown", "paused", "MCU")] {
        let (shelf, address) = start(Fake { klipper, state, ..fake() }).await;
        let printer = printer(&address);

        for answer in [printer.pause().await, printer.resume().await, printer.cancel().await] {
            assert!(matches!(&answer, Err(Error::NotReady(words)) if words.contains(why)), "{answer:?}");
        }

        assert!(shelf.lock().unwrap().commands.is_empty());
    }
}

#[tokio::test]
async fn tells_why_not() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);

    assert!(matches!(printer.start(&Uploaded::at("gone.gcode")).await, Err(Error::Missing)));

    let odd = printer.start(&Uploaded::at("odd.gcode")).await;

    assert!(matches!(&odd, Err(Error::Refused { status: 400, message }) if message == "Something else"), "{odd:?}");

    let forbidden = printer.upload(Upload::bytes("forbidden.gcode", "G28")).await;

    assert!(matches!(forbidden, Err(Error::Refused { status: 403, message }) if message == "Not in this folder"));

    shelf.lock().unwrap().state = "printing";

    assert!(matches!(printer.upload(Upload::bytes("part.gcode", "G28")).await, Err(Error::Busy)));
    assert!(printer.upload(Upload::bytes("other.gcode", "G28")).await.is_ok());
}

#[tokio::test]
async fn status() {
    let (shelf, address) = start(Fake { state: "printing", ..fake() }).await;
    let printer = printer(&address);
    let status = printer.status().await.unwrap();

    assert_eq!((status.state, status.file.as_deref()), (State::Printing, Some("part.gcode")));
    assert_eq!((status.progress, status.position), (Some(0.25), Some(2500)));
    assert_eq!(status.printed, Some(Duration::from_secs(600)));
    assert_eq!(status.remaining, Some(Duration::from_secs(1800)));
    assert_eq!(status.nozzle.unwrap().target, 210.0);
    assert_eq!(status.bed.unwrap().now, 60.1);

    shelf.lock().unwrap().printed = 0.0;

    assert_eq!(printer.status().await.unwrap().remaining, None, "it still heats, and is not nearly done");

    shelf.lock().unwrap().printed = 600.0;

    for (state, expected) in [
        ("standby", State::Idle),
        ("paused", State::Paused),
        ("complete", State::Finished),
        ("cancelled", State::Canceled),
        ("error", State::Failed),
        ("dancing", State::Unknown),
    ] {
        shelf.lock().unwrap().state = state;

        let status = printer.status().await.unwrap();

        assert_eq!(status.state, expected);
        assert_eq!(status.remaining.is_some(), state == "paused");
        assert_eq!(status.position.is_some(), state == "paused");
    }

    for (klipper, expected) in
        [("startup", State::Starting), ("shutdown", State::NeedsAttention), ("disconnected", State::NeedsAttention)]
    {
        shelf.lock().unwrap().klipper = klipper;

        let status = printer.status().await.unwrap();

        assert_eq!(status.state, expected);
        assert!(status.message.is_some());
    }
}

#[tokio::test]
async fn watching_tells_only_what_is_new() {
    let (shelf, address) = start(fake()).await;
    let mut watch = printer(&address).watch(Duration::from_millis(100));

    assert_eq!(watch.next().await.unwrap().state, State::Idle);
    assert!(tokio::time::timeout(Duration::from_millis(400), watch.next()).await.is_err());

    shelf.lock().unwrap().state = "printing";

    assert_eq!(watch.next().await.unwrap().state, State::Printing);
}

#[tokio::test]
async fn refuses_names_that_are_more_than_a_name() {
    let (shelf, address) = start(fake()).await;

    for name in ["", "../config/printer.cfg", "a\\b.gcode", ".hidden", "a\nb.gcode", "a\" B=\"1.gcode"] {
        let error = printer(&address).upload(Upload::bytes(name, "G28")).await.unwrap_err();

        assert!(matches!(error, Error::Setup(_)), "{name:?}");
    }

    assert!(shelf.lock().unwrap().files.is_empty());
}

#[tokio::test]
async fn a_file_that_is_not_there() {
    let (_, address) = start(fake()).await;

    for path in ["/no/such/file", "/"] {
        let error = printer(&address).upload(Upload::file("part.gcode", path)).await.unwrap_err();

        assert!(matches!(error, Error::File(_)), "{error:?}");
    }
}

#[tokio::test]
async fn something_else_at_the_address() {
    let nobody = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        listener.local_addr().unwrap().to_string()
    };

    assert!(matches!(printer(&nobody).info().await, Err(Error::Unreachable(_))));

    let page = serve(Router::new().fallback(|| async { "<html>A router</html>" })).await;

    assert!(matches!(printer(&page).info().await, Err(Error::Unexpected(_))));

    let endless = serve(Router::new().fallback(|| async { vec![b' '; 5 << 20] })).await;

    assert!(matches!(printer(&endless).info().await, Err(Error::Unexpected(_))));

    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let connection = Connection::moonraker(silent.local_addr().unwrap().to_string());
    let quick = Printer::new(connection.patience(Duration::from_millis(200))).unwrap();

    assert!(matches!(quick.info().await, Err(Error::NoAnswer(_))));
}

#[tokio::test]
async fn the_key_does_not_follow_a_redirect() {
    let (_, other) = start(fake()).await;
    let target = format!("http://{other}/server/info");
    let first = serve(Router::new().fallback(move || async move { Redirect::temporary(&target) })).await;
    let error = Printer::new(Connection::moonraker(first).key("s3cret")).unwrap().info().await.unwrap_err();

    assert!(matches!(error, Error::Unexpected(_)), "{error:?}");
}

#[cfg(feature = "blocking")]
#[test]
fn without_async() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (shelf, address) = runtime.block_on(start(fake()));
    let printer = crabprint::blocking::Printer::new(Connection::moonraker(address)).unwrap();

    assert!(printer.info().unwrap().ready);

    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"G28\n").unwrap();

    let sent = printer.upload(Upload::file("part.gcode", file.path())).unwrap();
    printer.start(&sent).unwrap();

    assert_eq!(printer.watch(Duration::from_millis(100)).next().unwrap().state, State::Idle);
    assert_eq!(shelf.lock().unwrap().commands, ["start part.gcode"]);
}
