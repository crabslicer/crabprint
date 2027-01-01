//! Against a stand-in for PrusaLink, which answers as Prusa's description of it says, and checks the login by itself.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State as Shared};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use crabprint::{Connection, Error, Printer, State, Upload, Uploaded};
use md5::{Digest, Md5};
use serde_json::{Value, json};
use tokio::net::TcpListener;

const USER: &str = "maker";
const PASSWORD: &str = "s3cret";
const NONCE: &str = "4d3c2b1a";

struct Fake {
    /// What it offers to sign in with, after the realm and the nonce. Printers differ here.
    offer: &'static str,

    state: &'static str,
    job: Option<u32>,
    storages: Value,
    text: &'static str,

    /// Answers every start and upload with a conflict.
    conflict: bool,

    /// What was changed on the printer: the method, the path, and the content.
    done: Vec<(String, String, Vec<u8>)>,
}

type Shelf = Arc<Mutex<Fake>>;

fn fake() -> Fake {
    Fake {
        offer: r#", stale="false""#,
        state: "IDLE",
        job: None,
        storages: json!([
            { "path": "/local", "type": "LOCAL", "available": true, "read_only": true },
            { "path": "/sdcard", "type": "SDCARD", "available": false, "read_only": false },
            { "path": "/usb/", "type": "USB", "available": true, "read_only": false },
        ]),
        text: "PrusaLink",
        conflict: false,
        done: vec![],
    }
}

fn hash(text: String) -> String {
    Md5::digest(text).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Works out the signature as RFC 2617 says, without the library that made it.
fn knows(headers: &HeaderMap, method: &Method, path: &str) -> bool {
    if headers.get("x-api-key").is_some_and(|key| key == PASSWORD) {
        return true;
    }

    let Some(signature) = headers.get("authorization") else { return false };
    let signature = signature.to_str().unwrap().strip_prefix("Digest ").unwrap();

    let part = |name: &str| {
        let parts = signature.split(", ").filter_map(|part| part.split_once('='));

        parts.into_iter().find(|(key, _)| *key == name).map(|(_, value)| value.trim_matches('"').to_owned())
    };

    assert_eq!(part("uri").unwrap(), path);

    let who = hash(format!("{USER}:Printer API:{PASSWORD}"));
    let what = hash(format!("{method}:{path}"));

    let right = match part("qop") {
        Some(qop) => hash(format!("{who}:{NONCE}:{}:{}:{qop}:{what}", part("nc").unwrap(), part("cnonce").unwrap())),
        None => hash(format!("{who}:{NONCE}:{what}")),
    };

    part("username").unwrap() == USER && part("response").unwrap() == right
}

fn no(status: StatusCode) -> Response {
    (status, json!({ "title": "NO", "text": "no, says PrusaLink" }).to_string()).into_response()
}

async fn answer(Shared(shelf): Shared<Shelf>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let body: Bytes = axum::body::to_bytes(axum::body::Body::new(body), usize::MAX).await.unwrap();
    let path = head.uri.path().to_owned();
    let mut fake = shelf.lock().unwrap();

    if !knows(&head.headers, &head.method, &path) {
        let digest = format!(r#"Digest realm="Printer API", nonce="{NONCE}"{}"#, fake.offer);

        return (StatusCode::UNAUTHORIZED, [("www-authenticate", digest)], "401: Unauthorized").into_response();
    }

    assert_eq!(head.headers["accept"], "application/json");

    if head.method == Method::GET {
        let job = fake.job;

        let about = match path.as_str() {
            "/api/version" => json!({ "api": "2.0.0", "version": "2.1.2", "printer": "1.3.1", "text": fake.text }),
            "/api/v1/info" => json!({ "name": "", "hostname": "prusa-mk4", "serial": "1" }),
            "/api/v1/storage" => json!({ "storage_list": fake.storages }),
            "/api/v1/job" if job.is_none() => return StatusCode::NO_CONTENT.into_response(),
            "/api/v1/job" => json!({
                "id": job, "state": fake.state, "progress": 25.0, "time_printing": 276,
                "file": { "name": "PART~1.GCO", "display_name": "part.gcode", "path": "/usb" },
            }),
            "/api/v1/status" => {
                let mut status = json!({ "printer": {
                    "state": fake.state, "temp_nozzle": 209.8, "target_nozzle": 210.0, "temp_bed": 24.5,
                    "target_bed": 0.0, "status_printer": { "ok": fake.state != "ATTENTION", "message": "Some words" },
                } });

                if let Some(id) = job {
                    status["job"] = json!({ "id": id, "progress": 25.0, "time_remaining": 912, "time_printing": 276 });
                }

                status
            }
            "/api/v1/files/usb" | "/api/v1/files/usb/folder" => json!({ "name": "folder", "type": "FOLDER" }),
            path if path.starts_with("/api/v1/files/usb/") && !path.ends_with("gone.gcode") => {
                json!({ "name": "part.gcode", "type": "PRINT_FILE" })
            }
            _ => return no(StatusCode::NOT_FOUND),
        };

        return about.to_string().into_response();
    }

    if path.ends_with("gone.gcode") {
        return no(StatusCode::NOT_FOUND);
    }

    if fake.conflict {
        return no(StatusCode::CONFLICT);
    }

    let is_upload = path.starts_with("/api/v1/files/") && head.method == Method::PUT;

    if is_upload {
        assert_eq!(head.headers["content-length"], body.len().to_string());
        assert_eq!(head.headers["overwrite"], "?1");
        assert_eq!(head.headers["print-after-upload"], "?0");
    }

    fake.done.push((head.method.to_string(), path, body.to_vec()));

    if is_upload { StatusCode::CREATED.into_response() } else { StatusCode::NO_CONTENT.into_response() }
}

async fn start(fake: Fake) -> (Shelf, String) {
    let shelf = Arc::new(Mutex::new(fake));
    let router = Router::new().fallback(answer).with_state(shelf.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    (shelf, address)
}

fn printer(address: &str) -> Printer {
    Printer::new(Connection::prusalink(address).login(USER, PASSWORD)).unwrap()
}

/// The methods and paths of what was done, without the content.
fn done(shelf: &Shelf) -> Vec<String> {
    shelf.lock().unwrap().done.iter().map(|(method, path, _)| format!("{method} {path}")).collect()
}

#[tokio::test]
async fn says_who_it_is() {
    let (shelf, address) = start(fake()).await;
    let info = printer(&address).info().await.unwrap();

    assert_eq!((info.name.as_deref(), info.version.as_deref()), (Some("prusa-mk4"), Some("2.1.2")));
    assert!(info.ready);

    shelf.lock().unwrap().state = "ATTENTION";

    assert!(!printer(&address).info().await.unwrap().ready);

    shelf.lock().unwrap().text = "OctoPrint 1.11.2";

    assert!(matches!(printer(&address).info().await, Err(Error::Unexpected(_))));
}

#[tokio::test]
async fn signs_in_the_ways_that_printers_offer() {
    for offer in ["", r#", stale="false""#, r#", stale=false, algorithm=MD5"#, r#", qop="auth", opaque="x""#] {
        let (_, address) = start(Fake { offer, ..fake() }).await;
        let status = printer(&address).status().await;

        assert!(status.is_ok(), "{offer}: {status:?}");
    }

    let (_, address) = start(fake()).await;
    let with_key = Printer::new(Connection::prusalink(&address).key(PASSWORD)).unwrap();

    assert!(with_key.status().await.is_ok());
}

#[tokio::test]
async fn wants_a_login() {
    let (shelf, address) = start(fake()).await;
    let to = || Connection::prusalink(&address);

    for connection in [to(), to().key("wrong"), to().login(USER, "wrong"), to().login("other", PASSWORD)] {
        let printer = Printer::new(connection).unwrap();

        assert!(matches!(printer.info().await, Err(Error::Key)));
        assert!(matches!(printer.status().await, Err(Error::Key)));
        assert!(matches!(printer.upload(Upload::bytes("part.gcode", "G28")).await, Err(Error::Key)));
        assert!(matches!(printer.start(&Uploaded::at("usb/part.gcode")).await, Err(Error::Key)));
    }

    assert!(done(&shelf).is_empty());
}

#[test]
fn hides_the_password_and_takes_one_way_in() {
    let connection = Connection::prusalink("printer").login(USER, PASSWORD);

    assert!(!format!("{connection:?}").contains(PASSWORD));
    assert!(!format!("{:?}", Printer::new(connection.clone()).unwrap()).contains(PASSWORD));
    assert!(matches!(Printer::new(connection.key("key")), Err(Error::Setup(_))));
}

#[tokio::test]
async fn sends_and_starts() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);
    let content = b"GCDE\x01\x00\xff".to_vec();
    let sent = printer.upload(Upload::bytes("my part é 50% #1?.bgcode", content.clone())).await.unwrap();

    assert_eq!(sent.path(), "usb/my part é 50% #1?.bgcode", "the first storage that takes files");

    let path = "/api/v1/files/usb/my%20part%20%C3%A9%2050%25%20%231%3F.bgcode";

    assert_eq!(shelf.lock().unwrap().done, [("PUT".to_owned(), path.to_owned(), content)]);

    printer.start(&sent).await.unwrap();

    assert_eq!(done(&shelf), [format!("PUT {path}"), format!("POST {path}")]);
}

#[tokio::test]
async fn deletes_a_file_but_no_folder_and_not_the_one_that_is_printing() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);

    printer.delete(&Uploaded::at("usb/my part.gcode")).await.unwrap();

    assert!(matches!(printer.delete(&Uploaded::at("usb/folder")).await, Err(Error::Missing)));
    assert!(matches!(printer.delete(&Uploaded::at("usb")).await, Err(Error::Missing)));
    assert!(matches!(printer.delete(&Uploaded::at("usb/gone.gcode")).await, Err(Error::Missing)));

    {
        let mut fake = shelf.lock().unwrap();
        (fake.conflict, fake.state, fake.job) = (true, "PRINTING", Some(7));
    }

    assert!(matches!(printer.delete(&Uploaded::at("usb/part.gcode")).await, Err(Error::Busy)));
    assert_eq!(done(&shelf), ["DELETE /api/v1/files/usb/my%20part.gcode"]);
}

#[tokio::test]
async fn sends_a_file_from_disk_and_tells_how_far_it_is() {
    let (shelf, address) = start(fake()).await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("part.gcode");
    let content = vec![b'G'; 300_000];
    std::fs::write(&path, &content).unwrap();

    let last = Arc::new(Mutex::new((0, 0)));
    let seen = last.clone();
    let upload = Upload::file("part.gcode", &path).on_progress(move |sent, all| *seen.lock().unwrap() = (sent, all));
    printer(&address).upload(upload).await.unwrap();

    assert_eq!(*last.lock().unwrap(), (300_000, 300_000));
    assert!(shelf.lock().unwrap().done[0].2 == content);
}

#[tokio::test]
async fn puts_files_where_it_is_told() {
    let (shelf, address) = start(fake()).await;
    let connection = Connection::prusalink(&address).login(USER, PASSWORD).storage("/local/");
    Printer::new(connection).unwrap().upload(Upload::bytes("part.gcode", "G28")).await.unwrap();

    assert_eq!(done(&shelf), ["PUT /api/v1/files/local/part.gcode"]);

    shelf.lock().unwrap().storages = json!([]);
    let error = printer(&address).upload(Upload::bytes("part.gcode", "G28")).await;

    assert!(matches!(error, Err(Error::NotReady(_))));
}

#[tokio::test]
async fn tells_why_a_file_does_not_start() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);
    let part = Uploaded::at("usb/part.gcode");

    assert!(matches!(printer.start(&Uploaded::at("usb/gone.gcode")).await, Err(Error::Missing)));

    shelf.lock().unwrap().conflict = true;
    let error = printer.start(&part).await.unwrap_err();

    assert!(matches!(&error, Error::Refused { status: 409, message } if message == "no, says PrusaLink"), "{error:?}");

    (shelf.lock().unwrap().state, shelf.lock().unwrap().job) = ("PRINTING", Some(42));

    assert!(matches!(printer.start(&part).await, Err(Error::Busy)));
    assert!(matches!(printer.upload(Upload::bytes("part.gcode", "G28")).await, Err(Error::Busy)));

    (shelf.lock().unwrap().state, shelf.lock().unwrap().job) = ("BUSY", None);

    assert!(matches!(printer.start(&part).await, Err(Error::NotReady(_))));
    assert!(done(&shelf).is_empty());
}

#[tokio::test]
async fn pauses_resumes_and_cancels_the_job_that_is_there() {
    let (shelf, address) = start(Fake { state: "PRINTING", job: Some(42), ..fake() }).await;
    let printer = printer(&address);
    printer.pause().await.unwrap();
    printer.resume().await.unwrap();
    printer.cancel().await.unwrap();

    assert_eq!(done(&shelf), ["PUT /api/v1/job/42/pause", "PUT /api/v1/job/42/resume", "DELETE /api/v1/job/42"]);

    shelf.lock().unwrap().job = None;

    assert!(matches!(printer.cancel().await, Err(Error::NotReady(_))));
}

#[tokio::test]
async fn status() {
    let (shelf, address) = start(fake()).await;
    let printer = printer(&address);

    let cases = [
        ("IDLE", None, State::Idle),
        ("READY", None, State::Idle),
        ("BUSY", None, State::Occupied),
        ("BUSY", Some(42), State::Printing),
        ("PRINTING", Some(42), State::Printing),
        ("PAUSED", Some(42), State::Paused),
        ("FINISHED", Some(42), State::Finished),
        ("STOPPED", Some(42), State::Canceled),
        ("ATTENTION", Some(42), State::NeedsAttention),
        ("ERROR", None, State::NeedsAttention),
        ("DANCING", None, State::Unknown),
    ];

    for (state, job, expected) in cases {
        {
            let mut fake = shelf.lock().unwrap();
            (fake.state, fake.job) = (state, job);
        }

        let status = printer.status().await.unwrap();

        assert_eq!(status.state, expected, "{state}");
        assert_eq!(status.message.as_deref(), (state == "ATTENTION").then_some("Some words"));
        assert_eq!(status.file.as_deref(), job.map(|_| "part.gcode"));
        assert_eq!(status.progress, job.map(|_| 0.25));
        assert_eq!(status.printed, job.map(|_| Duration::from_secs(276)));
        assert_eq!(status.remaining, expected.is_busy().then_some(Duration::from_secs(912)));
        assert_eq!(status.nozzle.unwrap().target, 210.0);
        assert_eq!(status.bed.unwrap().now, 24.5);
    }
}
