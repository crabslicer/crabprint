//! Against a stand-in for a Bambu Lab printer, which answers as public notes about the protocol say.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabprint::{Connection, Error, Printer, State, Upload, Uploaded};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

const SERIAL: &str = "01P00A000000001";
const CODE: &str = "12345678";

const CA: &[u8] = include_bytes!("bambu/ca.der");
const MODEL: &[u8] = include_bytes!("bambu/model.der");
const PRINTER: &[u8] = include_bytes!("bambu/printer.der");
const NEWER: &[u8] = include_bytes!("bambu/newer.der");
const FORGED: &[u8] = include_bytes!("bambu/forged.der");
const STRANGER: &[u8] = include_bytes!("bambu/stranger.der");
const OLD: &[u8] = include_bytes!("bambu/old.der");
const KEY: &[u8] = include_bytes!("bambu/printer.key.der");
const OTHER_KEY: &[u8] = include_bytes!("bambu/other.key.der");

struct Fake {
    certificates: &'static [&'static [u8]],
    key: &'static [u8],

    /// All that the printer tells about itself.
    report: Value,

    /// Told before the answer to the next ping.
    changes: Vec<Value>,

    /// What it says to a command, or nothing when it stays silent.
    answer: Option<Value>,

    /// What it tells after it said yes to a start.
    after_start: Value,
    product: &'static str,

    /// How it ends an upload, and how much of the file it keeps.
    end_of_upload: &'static str,
    keeps: usize,

    /// Lets go of the next connection that asks for something.
    hangs_up: bool,

    files: Vec<(String, Vec<u8>)>,
    commands: Vec<Value>,
    sign_ins: usize,
    whole_reports: usize,
}

type Shelf = Arc<Mutex<Fake>>;

fn fake() -> Fake {
    Fake {
        certificates: &[PRINTER],
        key: KEY,
        report: json!({
            "command": "push_status", "msg": 0, "gcode_state": "IDLE", "print_error": 0, "fun": "3EC18FFF9CFF",
            "nozzle_temper": 25.5, "nozzle_target_temper": 0.0, "bed_temper": 24.0, "bed_target_temper": 60,
            "mc_percent": 0, "mc_remaining_time": 0, "subtask_name": "", "gcode_file": "",
        }),
        changes: vec![],
        answer: Some(json!({ "result": "success", "reason": "success" })),
        after_start: json!({ "msg": 1, "gcode_state": "PREPARE", "subtask_name": "part" }),
        product: "Bambu Lab P1S",
        end_of_upload: "226 Transfer complete",
        keeps: usize::MAX,
        hangs_up: false,
        files: vec![],
        commands: vec![],
        sign_ins: 0,
        whole_reports: 0,
    }
}

/// Gives the printer's certificate as it is, for the usual way refuses ones of the first version here too.
#[derive(Debug)]
struct Own(Arc<CertifiedKey>);

impl ResolvesServerCert for Own {
    fn resolve(&self, hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        assert!(hello.server_name().is_some_and(|name| name.to_ascii_uppercase().starts_with("01P00A")));

        Some(self.0.clone())
    }
}

fn acceptor(certificates: &[&'static [u8]], key: &'static [u8]) -> TlsAcceptor {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let key = provider.key_provider.load_private_key(PrivateKeyDer::try_from(key).unwrap()).unwrap();
    let chain = certificates.iter().map(|one| CertificateDer::from(*one)).collect();
    let own = Own(Arc::new(CertifiedKey::new(chain, key)));
    let config = rustls::ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap();

    TlsAcceptor::from(Arc::new(config.with_no_client_auth().with_cert_resolver(Arc::new(own))))
}

async fn send(stream: &mut TlsStream<TcpStream>, kind: u8, body: &[u8]) {
    let mut packet = vec![kind];
    let mut size = body.len();

    while size >= 128 {
        packet.push((size % 128) as u8 | 0x80);
        size /= 128;
    }

    packet.push(size as u8);
    packet.extend(body);

    // The other side may be gone already, which is its right.
    let _ = stream.write_all(&packet).await;
    let _ = stream.flush().await;
}

async fn tell(stream: &mut TlsStream<TcpStream>, message: &Value) {
    let topic = format!("device/{SERIAL}/report");
    let mut body = (topic.len() as u16).to_be_bytes().to_vec();
    body.extend(topic.as_bytes());
    body.extend(message.to_string().as_bytes());

    send(stream, 0x30, &body).await;
}

/// The next text in a packet, which has its size before it.
fn text(body: &mut &[u8]) -> String {
    let (size, rest) = body.split_at(2);
    let (text, rest) = rest.split_at(u16::from_be_bytes([size[0], size[1]]) as usize);
    *body = rest;

    String::from_utf8(text.to_vec()).unwrap()
}

async fn mqtt(shelf: Shelf, mut stream: TlsStream<TcpStream>) {
    loop {
        let Ok(kind) = stream.read_u8().await else { return };
        let (mut size, mut place) = (0, 0);

        loop {
            let byte = stream.read_u8().await.unwrap();
            size |= usize::from(byte & 0x7f) << place;
            place += 7;

            if byte & 0x80 == 0 {
                break;
            }
        }

        let mut body = vec![0; size];
        stream.read_exact(&mut body).await.unwrap();
        let mut body = body.as_slice();

        match kind {
            0x10 => {
                assert_eq!(text(&mut body), "MQTT");
                assert_eq!(body[..2], [4, 0b1100_0010]);
                body = &body[4..];

                assert!(!text(&mut body).is_empty());

                let right = text(&mut body) == "bblp" && text(&mut body) == CODE;
                shelf.lock().unwrap().sign_ins += 1;
                send(&mut stream, 0x20, &[0, if right { 0 } else { 5 }]).await;

                if !right {
                    return;
                }
            }

            0x82 => {
                body = &body[2..];

                assert_eq!(text(&mut body), format!("device/{SERIAL}/report"));

                // Something may be told before the answer.
                tell(&mut stream, &json!({ "print": { "command": "push_status", "msg": 1, "wifi": "-45dBm" } })).await;
                send(&mut stream, 0x90, &[0, 1, 0]).await;
            }

            0x30 => {
                assert_eq!(text(&mut body), format!("device/{SERIAL}/request"));

                if std::mem::take(&mut shelf.lock().unwrap().hangs_up) {
                    return;
                }

                for message in answers(&shelf, serde_json::from_slice(body).unwrap()) {
                    tell(&mut stream, &message).await;
                }
            }

            0xc0 => {
                let changes = std::mem::take(&mut shelf.lock().unwrap().changes);

                for change in changes {
                    tell(&mut stream, &json!({ "print": change })).await;
                }

                send(&mut stream, 0xd0, &[]).await;
            }

            other => panic!("unknown packet {other:#x}"),
        }
    }
}

fn answers(shelf: &Shelf, message: Value) -> Vec<Value> {
    let mut fake = shelf.lock().unwrap();

    if message["pushing"]["command"] == "pushall" {
        fake.whole_reports += 1;

        return vec![json!({ "print": fake.report })];
    }

    if message["info"]["command"] == "get_version" {
        let printer = json!({ "name": "ota", "sw_ver": "01.08.00.00", "product_name": fake.product });

        return vec![json!({ "info": { "command": "get_version", "module": [{ "name": "esp32" }, printer] } })];
    }

    let command = message["print"].clone();
    fake.commands.push(command.clone());

    let Some(mut answer) = fake.answer.clone() else { return vec![] };
    answer["sequence_id"] = command["sequence_id"].clone();

    // Somebody else's command was refused meanwhile.
    let mut answers = vec![
        json!({ "print": { "sequence_id": "1", "result": "fail", "reason": "not yours" } }),
        json!({ "print": answer }),
    ];

    if command["command"] == "project_file" {
        answers.push(json!({ "print": fake.after_start }));
    }

    answers
}

async fn ftp(shelf: Shelf, acceptor: TlsAcceptor, stream: TlsStream<TcpStream>) {
    let mut stream = BufReader::new(stream);
    let mut passive = None;
    stream.write_all(b"220-Welcome\r\n220 to the printer\r\n").await.unwrap();

    loop {
        let mut line = String::new();

        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }

        let (command, rest) = line.trim_end().split_once(' ').unwrap_or((line.trim_end(), ""));

        let reply = match command {
            "USER" => "331 And the password?".into(),
            "PASS" if rest == CODE => "230 Come in".into(),
            "PASS" => "530 No".into(),
            "PBSZ" | "PROT" | "TYPE" => "200 Fine".into(),

            "SIZE" => match shelf.lock().unwrap().files.iter().rfind(|(name, _)| name == rest) {
                Some((_, content)) => format!("213 {}", content.len()),
                None => "550 No such file".into(),
            },

            "DELE" => {
                shelf.lock().unwrap().files.retain(|(name, _)| name != rest);

                "250 It is gone".into()
            }

            "PASV" => {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                passive = Some(listener);

                // An address that leads nowhere, which has to be ignored.
                format!("227 Entering Passive Mode (203,0,113,9,{},{})", port >> 8, port & 0xff)
            }

            "STOR" => {
                let (socket, _) = passive.take().unwrap().accept().await.unwrap();
                stream.write_all(b"150 Go on\r\n").await.unwrap();
                stream.flush().await.unwrap();

                let mut data = acceptor.accept(socket).await.unwrap();

                assert!(
                    data.get_ref().1.handshake_kind() == Some(rustls::HandshakeKind::Resumed),
                    "some printers want the same session as before"
                );

                let mut content = vec![];
                data.read_to_end(&mut content).await.unwrap();
                let mut fake = shelf.lock().unwrap();
                content.truncate(fake.keeps);
                fake.files.push((rest.into(), content));

                fake.end_of_upload.into()
            }

            other => panic!("unknown command {other}"),
        };

        stream.write_all(format!("{reply}\r\n").as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    }
}

async fn start(fake: Fake) -> (Shelf, (u16, u16)) {
    let acceptor = acceptor(fake.certificates, fake.key);
    let shelf = Arc::new(Mutex::new(fake));
    let (reports, files) = (TcpListener::bind("127.0.0.1:0").await.unwrap(), TcpListener::bind("127.0.0.1:0").await);
    let files = files.unwrap();
    let ports = (reports.local_addr().unwrap().port(), files.local_addr().unwrap().port());
    let for_answers = shelf.clone();

    tokio::spawn(async move {
        loop {
            let (is_file, socket) = tokio::select! {
                socket = reports.accept() => (false, socket.unwrap().0),
                socket = files.accept() => (true, socket.unwrap().0),
            };

            let (shelf, acceptor) = (for_answers.clone(), acceptor.clone());

            tokio::spawn(async move {
                // It fails when the other side does not trust this one.
                let Ok(stream) = acceptor.accept(socket).await else { return };

                if is_file { ftp(shelf, acceptor, stream).await } else { mqtt(shelf, stream).await }
            });
        }
    });

    (shelf, ports)
}

fn connection(ports: (u16, u16)) -> Connection {
    Connection::bambu("127.0.0.1", SERIAL).key(CODE).ports(ports.0, ports.1).trust(CA)
}

fn printer(ports: (u16, u16)) -> Printer {
    Printer::new(connection(ports)).unwrap()
}

#[tokio::test]
async fn says_who_it_is() {
    let (shelf, ports) = start(fake()).await;
    let info = printer(ports).info().await.unwrap();

    assert_eq!((info.name.as_deref(), info.version.as_deref()), (Some("Bambu Lab P1S"), Some("01.08.00.00")));
    assert!(info.ready);

    shelf.lock().unwrap().report["fun"] = "3EC1AFFF9CFF".into();

    assert!(!printer(ports).info().await.unwrap().ready, "without Developer Mode it can't be told to print");
}

#[tokio::test]
async fn trusts_only_the_printer_itself() {
    for certificates in [&[PRINTER] as &[_], &[NEWER, MODEL], &[PRINTER, CA]] {
        let (_, ports) = start(Fake { certificates, ..fake() }).await;

        printer(ports).status().await.unwrap();
    }

    for certificates in [&[NEWER] as &[_], &[STRANGER], &[STRANGER, CA], &[FORGED, PRINTER], &[OLD], &[CA]] {
        let (shelf, ports) = start(Fake { certificates, ..fake() }).await;
        let printer = printer(ports);

        assert!(matches!(printer.status().await, Err(Error::Unexpected(_))));
        assert!(matches!(printer.upload(Upload::bytes("part.gcode.3mf", "PK")).await, Err(Error::Unexpected(_))));
        assert_eq!(shelf.lock().unwrap().sign_ins, 0, "the access code was not given away");
    }

    let (_, ports) = start(fake()).await;
    let untrusted = Connection::bambu("127.0.0.1", SERIAL).key(CODE).ports(ports.0, ports.1);

    assert!(matches!(Printer::new(untrusted).unwrap().status().await, Err(Error::Unexpected(_))));
}

#[tokio::test]
async fn does_not_take_another_printer_for_this_one() {
    let (shelf, ports) = start(fake()).await;
    let neighbor = Connection::bambu("127.0.0.1", "01P00A000000002").key(CODE).ports(ports.0, ports.1).trust(CA);
    let error = Printer::new(neighbor).unwrap().status().await.unwrap_err();

    assert!(matches!(&error, Error::Unexpected(why) if why.contains("serial number")), "{error:?}");
    assert_eq!(shelf.lock().unwrap().sign_ins, 0);
}

/// A printer shows its certificate to everybody, so having it proves nothing.
#[tokio::test]
async fn does_not_fall_for_a_copied_certificate() {
    let (shelf, ports) = start(Fake { key: OTHER_KEY, ..fake() }).await;

    assert!(matches!(printer(ports).status().await, Err(Error::Unexpected(_))));
    assert_eq!(shelf.lock().unwrap().sign_ins, 0);
}

#[tokio::test]
async fn wants_the_access_code() {
    let (_, ports) = start(fake()).await;
    let printer = Printer::new(connection(ports).key("wrong")).unwrap();

    assert!(matches!(printer.info().await, Err(Error::Key)));
    assert!(matches!(printer.start(&Uploaded::at("part.gcode.3mf")).await, Err(Error::Key)));
}

#[test]
fn checks_what_it_is_given() {
    let wrong = [
        Connection::bambu("printer", SERIAL),
        Connection::bambu("printer", "").key(CODE),
        Connection::bambu("printer", "+/#").key(CODE),
        Connection::bambu("http://printer", SERIAL).key(CODE),
        Connection::bambu("", SERIAL).key(CODE),
        Connection::bambu("printer", SERIAL).key(CODE).trust(*b"nonsense"),
    ];

    for connection in wrong {
        assert!(matches!(Printer::new(connection), Err(Error::Setup(_))));
    }

    let right = Connection::bambu("printer", SERIAL).key(CODE);

    assert!(!format!("{right:?} {:?}", Printer::new(right.clone())).contains(CODE));
}

#[tokio::test]
async fn follows_changes_over_one_connection() {
    let (shelf, ports) = start(fake()).await;
    let printer = printer(ports);
    let idle = printer.status().await.unwrap();

    assert_eq!((idle.state, idle.file, idle.progress, idle.message), (State::Idle, None, None, None));
    assert_eq!((idle.nozzle.unwrap().now, idle.bed.unwrap().target), (25.5, 60.0));

    let steps = [
        (json!({ "gcode_state": "PREPARE", "subtask_name": "part" }), State::Printing),
        (json!({ "gcode_state": "RUNNING", "mc_percent": 25, "mc_remaining_time": 90 }), State::Printing),
        (json!({ "gcode_state": "PAUSE" }), State::Paused),
        (json!({ "gcode_state": "FAILED", "print_error": 0x0500_c010 }), State::Failed),
        (json!({ "gcode_state": "RUNNING", "print_error": 0 }), State::Printing),
        (json!({ "print_error": 0x0300_400c }), State::Printing),
        (json!({ "gcode_state": "FAILED" }), State::Canceled),
        (json!({ "print_error": 0 }), State::Canceled),
        (json!({ "gcode_state": "PREPARE" }), State::Printing),
        (json!({ "gcode_state": "FAILED" }), State::Failed),
        (json!({ "gcode_state": "FINISH", "mc_percent": 100 }), State::Finished),
        (json!({ "gcode_state": "IDLE", "print_error": 0x0500_c010 }), State::NeedsAttention),
        (json!({ "gcode_state": "DANCING" }), State::Unknown),
    ];

    for (change, expected) in steps {
        shelf.lock().unwrap().changes = vec![change.clone()];
        let status = printer.status().await.unwrap();

        assert_eq!(status.state, expected, "{change}");
        assert_eq!(status.file.as_deref(), Some("part"));
        assert_eq!(status.remaining.is_some(), expected.is_busy());

        if change["mc_percent"] == 25 {
            assert_eq!((status.progress, status.remaining), (Some(0.25), Some(Duration::from_secs(5400))));
        }

        if expected == State::NeedsAttention {
            assert!(status.message.unwrap().contains("0500-C010"));
        }
    }

    let fake = shelf.lock().unwrap();

    assert_eq!((fake.sign_ins, fake.whole_reports), (1, 1), "slow printers stutter when asked for all");
}

#[tokio::test]
async fn connects_again_after_the_printer_was_gone() {
    let (shelf, ports) = start(fake()).await;
    let printer = printer(ports);
    printer.status().await.unwrap();

    shelf.lock().unwrap().hangs_up = true;

    assert!(matches!(printer.info().await, Err(Error::NoAnswer(_))));
    assert_eq!(printer.status().await.unwrap().state, State::Idle);
    assert_eq!(shelf.lock().unwrap().sign_ins, 2);
}

#[tokio::test]
async fn sends_and_starts() {
    let (shelf, ports) = start(fake()).await;
    let printer = printer(ports);
    let content = vec![b'P'; 300_000];
    let last = Arc::new(Mutex::new((0, 0)));
    let seen = last.clone();
    let upload = Upload::bytes("my part é.gcode.3mf", content.clone());
    let upload = upload.on_progress(move |sent, all| *seen.lock().unwrap() = (sent, all));
    let sent = printer.upload(upload).await.unwrap();

    assert_eq!(sent.path(), "my part é.gcode.3mf");
    assert_eq!(*last.lock().unwrap(), (300_000, 300_000));
    assert!(shelf.lock().unwrap().files == [("my part é.gcode.3mf".to_owned(), content)]);
    assert!(shelf.lock().unwrap().commands.is_empty(), "an upload alone starts nothing");

    printer.start(&sent).await.unwrap();

    assert_eq!(printer.status().await.unwrap().state, State::Printing);

    let command = shelf.lock().unwrap().commands[0].clone();

    assert_eq!(command["command"], "project_file");
    assert_eq!(command["url"], "file:///sdcard/my part é.gcode.3mf");
    assert_eq!(command["param"], "Metadata/plate_1.gcode");
    assert_eq!(command["subtask_name"], "my part é");
    assert_eq!((&command["use_ams"], &command["ams_mapping"]), (&json!(false), &json!([])));
}

#[tokio::test]
async fn starts_another_plate_with_filaments_from_the_ams_on_a_later_model() {
    let (shelf, ports) = start(Fake { product: "Bambu Lab P2S", ..fake() }).await;
    let printer = printer(ports);
    let sent = printer.upload(Upload::bytes("part.gcode.3mf", "PK")).await.unwrap();
    printer.start(&sent.plate(2).from_slots([Some(3), None, Some(0)])).await.unwrap();

    let command = shelf.lock().unwrap().commands[0].clone();

    assert_eq!(
        (&command["url"], &command["param"]),
        (&json!("ftp:///part.gcode.3mf"), &json!("Metadata/plate_2.gcode"))
    );
    assert_eq!((&command["use_ams"], &command["ams_mapping"]), (&json!(true), &json!([3, -1, 0])));
}

#[tokio::test]
async fn tells_whether_a_file_arrived_whole() {
    let part = || Upload::bytes("part.gcode.3mf", "PK and more");
    let complains = "426 Failure reading network stream";

    let (_, ports) = start(Fake { end_of_upload: complains, ..fake() }).await;

    assert!(printer(ports).upload(part()).await.is_ok(), "it has the whole file all the same");

    for end_of_upload in [complains, "226 Transfer complete"] {
        let (_, ports) = start(Fake { end_of_upload, keeps: 2, ..fake() }).await;

        assert!(matches!(printer(ports).upload(part()).await, Err(Error::NoAnswer(_))));
    }

    let (_, ports) = start(Fake { end_of_upload: "552 The card is full", ..fake() }).await;

    assert!(matches!(printer(ports).upload(part()).await, Err(Error::Refused { status: 552, .. })));
}

#[tokio::test]
async fn refuses_what_the_printer_can_not_print() {
    let (shelf, ports) = start(fake()).await;
    let printer = printer(ports);

    assert!(matches!(printer.upload(Upload::bytes("part.gcode", "G28")).await, Err(Error::Setup(_))));
    assert!(matches!(printer.upload(Upload::bytes("a\r\nDELE b.3mf", "PK")).await, Err(Error::Setup(_))));
    assert!(matches!(printer.start(&Uploaded::at("a\r\nDELE b.3mf")).await, Err(Error::Setup(_))));
    assert!(matches!(printer.start(&Uploaded::at("gone.gcode.3mf")).await, Err(Error::Missing)));
    assert!(shelf.lock().unwrap().commands.is_empty());
}

#[tokio::test]
async fn keeps_away_from_what_is_printing() {
    let (shelf, ports) = start(fake()).await;
    shelf.lock().unwrap().report["gcode_state"] = "RUNNING".into();
    shelf.lock().unwrap().report["subtask_name"] = "part".into();
    let printer = printer(ports);

    assert!(matches!(printer.upload(Upload::bytes("part.gcode.3mf", "PK")).await, Err(Error::Busy)));

    let other = printer.upload(Upload::bytes("other.gcode.3mf", "PK")).await.unwrap();

    assert!(matches!(printer.start(&other).await, Err(Error::Busy)));
    assert!(shelf.lock().unwrap().commands.is_empty());
}

#[tokio::test]
async fn deletes_a_file_but_not_the_one_that_is_printing() {
    let (shelf, ports) = start(fake()).await;
    shelf.lock().unwrap().report["gcode_state"] = "RUNNING".into();
    shelf.lock().unwrap().report["subtask_name"] = "part".into();
    let named = |name: &str| (name.to_owned(), b"PK".to_vec());
    shelf.lock().unwrap().files = vec![named("part.gcode.3mf"), named("other.gcode.3mf")];
    let printer = printer(ports);

    printer.delete(&Uploaded::at("/other.gcode.3mf")).await.unwrap();

    assert!(matches!(printer.delete(&Uploaded::at("other.gcode.3mf")).await, Err(Error::Missing)));
    assert!(matches!(printer.delete(&Uploaded::at("part.gcode.3mf")).await, Err(Error::Busy)));
    assert_eq!(shelf.lock().unwrap().files, [named("part.gcode.3mf")]);
}

#[tokio::test]
async fn tells_when_a_start_did_not_lead_to_a_print() {
    let (shelf, ports) = start(fake()).await;
    let printer = printer(ports);
    let sent = printer.upload(Upload::bytes("part.gcode.3mf", "PK")).await.unwrap();
    shelf.lock().unwrap().after_start = json!({ "msg": 1, "print_error": 0x0500_c010 });
    let error = printer.start(&sent).await.unwrap_err();

    assert!(matches!(&error, Error::NotReady(why) if why.contains("0500-C010")), "{error:?}");
    assert_eq!(shelf.lock().unwrap().commands.len(), 1);
}

#[tokio::test]
async fn tells_when_commands_are_not_allowed() {
    let locks = [
        ("fun", json!("3EC1AFFF9CFF"), None),
        ("flag3", json!(0x10), None),
        ("other", json!(0), Some(json!({ "result": "failed", "reason": "mqtt message verify failed" }))),
    ];

    for (name, value, answer) in locks {
        let mut fake = fake();
        fake.report["fun"] = "".into();
        fake.report[name] = value;
        fake.report["gcode_state"] = "RUNNING".into();
        let is_told_first = answer.is_none();
        fake.answer = answer.or(fake.answer);
        let (shelf, ports) = start(fake).await;

        assert!(matches!(printer(ports).pause().await, Err(Error::Locked)), "{name}");
        assert_eq!(shelf.lock().unwrap().commands.is_empty(), is_told_first);
    }
}

#[tokio::test]
async fn pauses_resumes_and_cancels() {
    let (shelf, ports) = start(fake()).await;
    let printer = printer(ports);

    assert!(matches!(printer.cancel().await, Err(Error::NotReady(_))), "nothing is printing");

    shelf.lock().unwrap().changes = vec![json!({ "gcode_state": "RUNNING" })];
    printer.pause().await.unwrap();

    assert!(matches!(printer.resume().await, Err(Error::NotReady(_))), "it is still on its way to the pause");

    shelf.lock().unwrap().changes = vec![json!({ "gcode_state": "PAUSE" })];
    printer.resume().await.unwrap();
    printer.cancel().await.unwrap();

    let commands: Vec<Value> = shelf.lock().unwrap().commands.iter().map(|one| one["command"].clone()).collect();

    assert_eq!(commands, ["pause", "resume", "stop"]);

    shelf.lock().unwrap().answer = Some(json!({ "result": "fail", "reason": "not now" }));

    assert!(matches!(printer.cancel().await, Err(Error::Refused { status: 0, message }) if message == "not now"));
}
