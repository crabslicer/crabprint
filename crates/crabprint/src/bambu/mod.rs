//! Bambu Lab's printers on the local network: MQTT to follow and control them, and FTP for files, both over TLS. From
//! public notes: https://github.com/Doridian/OpenBambuAPI, https://github.com/sksat/bambu-rs/blob/main/docs/protocol.md
//! and what https://github.com/greghesp/ha-bambulab knows about the models.

mod ftp;
mod mqtt;
mod tls;

use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::{Connection, Error, Info, Kind, Result, State, Status, Temperature, Upload, Uploaded};
use ftp::Ftp;
use mqtt::{Mqtt, Packet};

type Stream = TlsStream<TcpStream>;

/// The same for all printers. The access code tells them apart.
const USER: &str = "bblp";

const PORTS: (u16, u16) = (8883, 990);

/// Asking for everything makes the slower printers stutter, so not more often than this.
const WHOLE_AGAIN: Duration = Duration::from_secs(300);

/// What the printer shows as its error for some seconds after somebody canceled a print.
const CANCELED: u64 = 0x0300_400c;

#[derive(Debug, Clone)]
pub struct Bambu(Arc<Inner>);

struct Inner {
    access: Access,

    /// Is kept between calls, for the printer mostly tells only what has changed. It is taken out while in use, so one
    /// that was left in the middle of something is never used again.
    session: Mutex<Option<Session>>,
}

/// Where the printer is, and how to get in.
struct Access {
    host: String,
    ports: (u16, u16),
    serial: String,
    name: ServerName<'static>,
    code: String,
    patience: Duration,
    reports: Arc<ClientConfig>,

    /// Apart from the other, as some printers want the connection for a file's content to go on from the one before it.
    files: Arc<ClientConfig>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Inner").field("host", &self.access.host).finish_non_exhaustive()
    }
}

impl Access {
    async fn connect(&self, port: u16, config: &Arc<ClientConfig>) -> Result<Stream> {
        self.secure(self.socket(port).await?, config).await
    }

    async fn socket(&self, port: u16) -> Result<TcpStream> {
        let socket = timeout(self.patience, TcpStream::connect((self.host.as_str(), port))).await;
        let socket = socket.map_err(|_| Error::Unreachable("it took too long".into()))?;

        socket.map_err(|error| Error::Unreachable(error.to_string()))
    }

    async fn secure(&self, socket: TcpStream, config: &Arc<ClientConfig>) -> Result<Stream> {
        let secured = TlsConnector::from(config.clone()).connect(self.name.clone(), socket);
        let secured = timeout(self.patience, secured).await;
        let secured = secured.map_err(|_| Error::Unreachable("it took too long".into()))?;

        secured.map_err(|error| match error.get_ref().and_then(|inner| inner.downcast_ref()) {
            Some(rustls::Error::General(why)) => Error::Unexpected(why.clone()),
            _ => Error::Unreachable(error.to_string()),
        })
    }
}

impl Bambu {
    pub fn new(connection: Connection) -> Result<Self> {
        let host = connection.address.trim().to_owned();
        let serial = connection.serial.unwrap_or_default();

        if host.is_empty() || host.contains(['/', '@']) {
            return Err(Error::Setup("the printer's address must be a host name or an IP address alone".into()));
        }

        // It becomes a part of the addresses of messages, where other characters have a meaning.
        if serial.is_empty() || !serial.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(Error::Setup("the serial number has only letters and digits".into()));
        }

        let Some(code) = connection.key.filter(|code| !code.is_empty()) else {
            return Err(Error::Setup("the printer's access code is missing".into()));
        };

        let name = ServerName::try_from(serial.clone());
        let name = name.map_err(|_| Error::Setup("the serial number can't be used".into()))?;
        let config = || tls::config(&serial, &connection.trusted).map(Arc::new).map_err(Error::Setup);

        let access = Access {
            host,
            ports: connection.ports.unwrap_or(PORTS),
            name,
            code,
            patience: connection.patience,
            reports: config()?,
            files: config()?,
            serial,
        };

        Ok(Self(Arc::new(Inner { access, session: Mutex::new(None) })))
    }

    pub async fn info(&self) -> Result<Info> {
        let mut slot = self.0.session.lock().await;
        let mut session = self.session(slot.take()).await?;
        let modules = session.modules(&self.0.access).await?;
        let state = session.status().state;
        let ready = !matches!(state, State::NeedsAttention | State::Unknown) && !session.is_locked();
        *slot = Some(session);

        let of = |module: &str, what: &str| {
            let module = modules.iter().find(|one| one["name"] == module)?;

            module[what].as_str().filter(|text| !text.is_empty()).map(str::to_owned)
        };

        Ok(Info { kind: Kind::Bambu, name: of("ota", "product_name"), version: of("ota", "sw_ver"), ready })
    }

    pub async fn status(&self) -> Result<Status> {
        let mut slot = self.0.session.lock().await;
        let session = self.session(slot.take()).await?;
        let status = session.status();
        *slot = Some(session);

        Ok(status)
    }

    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        upload.check_name()?;

        if !upload.name.to_ascii_lowercase().ends_with(".3mf") {
            return Err(Error::Setup("Bambu Lab's printers take sliced .gcode.3mf files, and not plain G-code".into()));
        }

        self.check_is_not_printing(&upload.name).await?;

        let path = upload.name.clone();
        let pieces = upload.open().await?;
        Ftp::sign_in(&self.0.access).await?.store(&path, pieces).await?;

        Ok(Uploaded::at(path))
    }

    /// Not all printers keep a file safe while they print it.
    async fn check_is_not_printing(&self, path: &str) -> Result<()> {
        let status = self.status().await?;
        let printing = status.file.as_deref().map(plain_name);

        if status.state.is_busy() && printing.is_none_or(|name| name == plain_name(path)) {
            return Err(Error::Busy);
        }

        Ok(())
    }

    pub async fn delete(&self, file: &Uploaded) -> Result<()> {
        self.check_is_not_printing(&file.path).await?;

        Ftp::sign_in(&self.0.access).await?.delete(file.path.trim_start_matches('/')).await
    }

    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        let path = file.path.trim_start_matches('/');
        let access = &self.0.access;

        // The printer itself would say yes, and then show an error.
        Ftp::sign_in(access).await?.size(path).await?;

        let mut slot = self.0.session.lock().await;
        let mut session = self.session(slot.take()).await?;
        let allowed = session.check_unlocked().and_then(|()| session.status().check_can_start());

        if let Err(error) = allowed {
            *slot = Some(session);

            return Err(error);
        }

        let modules = session.modules(access).await?;
        let error_before = session.error();
        session.command(access, project(path, file, &modules)).await?;
        session.wait_for_start(access, error_before).await?;
        *slot = Some(session);

        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        self.control("pause").await
    }

    pub async fn resume(&self) -> Result<()> {
        self.control("resume").await
    }

    pub async fn cancel(&self) -> Result<()> {
        self.control("stop").await
    }

    async fn control(&self, command: &str) -> Result<()> {
        let mut slot = self.0.session.lock().await;
        let mut session = self.session(slot.take()).await?;

        let allowed = session.check_unlocked().and_then(|()| match session.status().state {
            state if !state.is_busy() => Err(Error::NotReady("nothing is printing".into())),
            State::Printing if command == "resume" => Err(Error::NotReady("it is not paused".into())),
            _ => Ok(()),
        });

        if let Err(error) = allowed {
            *slot = Some(session);

            return Err(error);
        }

        session.command(&self.0.access, json!({ "command": command, "param": "" })).await?;
        *slot = Some(session);

        Ok(())
    }

    /// The session from before, with all that the printer has told since, or else a new one.
    async fn session(&self, before: Option<Session>) -> Result<Session> {
        let access = &self.0.access;

        if let Some(mut session) = before
            && let Ok(Ok(())) = timeout(access.patience, session.catch_up(access)).await
        {
            return Ok(session);
        }

        Session::start(access).await
    }
}

/// A connection with what the printer has told over it.
struct Session {
    mqtt: Mqtt,

    /// All that is known, from a whole status and the changes after it.
    report: Value,
    whole_at: Instant,

    /// The last print was canceled. The printer itself forgets that soon, and then only calls it failed.
    canceled: bool,
}

enum News {
    /// The printer told everything, and not only what has changed.
    Whole,
    Changes,
    Answer(Value),
    Modules(Vec<Value>),
    Pong,
    Nothing,
}

impl Session {
    async fn start(access: &Access) -> Result<Self> {
        let stream = access.connect(access.ports.0, &access.reports).await?;
        let client = format!("crabprint-{}", next_number());

        let begin = async {
            let mut mqtt = Mqtt::sign_in(stream, &client, USER, &access.code).await?;
            mqtt.subscribe(&format!("device/{}/report", access.serial)).await?;
            let mut session = Self { mqtt, report: json!({}), whole_at: Instant::now(), canceled: false };
            session.ask_for_all(access).await?;

            Ok(session)
        };

        timeout(access.patience, begin).await.map_err(too_long)?
    }

    async fn ask_for_all(&mut self, access: &Access) -> Result<()> {
        let ask = json!({ "pushing": { "sequence_id": next_number().to_string(), "command": "pushall" } });
        self.send(access, &ask).await?;

        while !matches!(self.next().await?, News::Whole) {}

        self.whole_at = Instant::now();

        Ok(())
    }

    /// Reads what has arrived since the last time. All of it comes before the answer to a ping, which also shows that
    /// the printer is still there.
    async fn catch_up(&mut self, access: &Access) -> Result<()> {
        if self.whole_at.elapsed() >= WHOLE_AGAIN {
            return self.ask_for_all(access).await;
        }

        self.mqtt.ping().await?;

        while !matches!(self.next().await?, News::Pong) {}

        Ok(())
    }

    async fn modules(&mut self, access: &Access) -> Result<Vec<Value>> {
        let ask = json!({ "info": { "sequence_id": next_number().to_string(), "command": "get_version" } });

        let asked = async {
            self.send(access, &ask).await?;

            loop {
                if let News::Modules(modules) = self.next().await? {
                    return Ok(modules);
                }
            }
        };

        timeout(access.patience, asked).await.map_err(too_long)?
    }

    /// Sends a command once, and waits until the printer says yes or no to it.
    async fn command(&mut self, access: &Access, mut command: Value) -> Result<()> {
        let number = next_number().to_string();
        command["sequence_id"] = number.as_str().into();

        let asked = async {
            self.send(access, &json!({ "print": command })).await?;

            loop {
                if let News::Answer(answer) = self.next().await?
                    && answer["sequence_id"] == number.as_str()
                {
                    return Ok(answer);
                }
            }
        };

        let answer = timeout(access.patience_to_act(), asked).await.map_err(too_long)??;

        if answer["result"].as_str().is_some_and(|result| result.eq_ignore_ascii_case("success")) {
            return Ok(());
        }

        let reason = answer["reason"].as_str().unwrap_or("no reason given");

        // Commands that are not signed by Bambu Lab's own programs fail to "verify" without Developer Mode.
        if reason.to_ascii_lowercase().contains("verify") {
            return Err(Error::Locked);
        }

        Err(Error::Refused { status: 0, message: reason.into() })
    }

    /// A yes means only that the printer will try. Until it has begun, its status is still that of the last print.
    async fn wait_for_start(&mut self, access: &Access, error_before: Option<u64>) -> Result<()> {
        let begun = async {
            loop {
                if self.status().state.is_busy() {
                    return Ok(());
                }

                if let Some(error) = self.error()
                    && Some(error) != error_before
                {
                    return Err(Error::NotReady(error_words(error)));
                }

                self.next().await?;
            }
        };

        let late = |_| Error::NoAnswer("it said yes, and has not begun yet".into());

        timeout(access.patience_to_act(), begun).await.map_err(late)?
    }

    async fn send(&mut self, access: &Access, message: &Value) -> Result<()> {
        let topic = format!("device/{}/request", access.serial);

        self.mqtt.publish(&topic, message.to_string().as_bytes()).await
    }

    async fn next(&mut self) -> Result<News> {
        let message = match self.mqtt.next().await? {
            Packet::Message(message) => message,
            Packet::Pong => return Ok(News::Pong),
            Packet::Other => return Ok(News::Nothing),
        };

        let Ok(mut message) = serde_json::from_slice::<Value>(&message) else { return Ok(News::Nothing) };

        if message["info"]["command"] == "get_version"
            && let Value::Array(modules) = message["info"]["module"].take()
        {
            return Ok(News::Modules(modules));
        }

        let print = message["print"].take();

        if print.get("result").is_some() {
            return Ok(News::Answer(print));
        }

        // Others can talk to the printer too, and what they ask for is no news about it.
        if !print.is_object() || print.get("command").is_some_and(|command| command != "push_status") {
            return Ok(News::Nothing);
        }

        // Older printers don't tell which it is, but only a whole one has both of these.
        let is_whole = match print.get("msg") {
            Some(kind) => *kind == 0,
            None => print.get("gcode_state").is_some() && print.get("nozzle_temper").is_some(),
        };

        merge(&mut self.report, print);

        if self.error() == Some(CANCELED) {
            self.canceled = true;
        } else if matches!(self.report["gcode_state"].as_str(), Some("PREPARE" | "IDLE" | "FINISH")) {
            self.canceled = false;
        }

        Ok(if is_whole { News::Whole } else { News::Changes })
    }

    fn error(&self) -> Option<u64> {
        self.report["print_error"].as_u64().filter(|error| *error != 0)
    }

    /// Whether commands need Bambu Lab's signature, as they do without Developer Mode.
    fn is_locked(&self) -> bool {
        let abilities = self.report["fun"].as_str().and_then(|flags| u64::from_str_radix(flags, 16).ok());

        match abilities {
            Some(flags) => flags & 0x2000_0000 != 0,
            None => self.report["flag3"].as_u64().is_some_and(|flags| flags & 0x10 != 0),
        }
    }

    fn check_unlocked(&self) -> Result<()> {
        if self.is_locked() { Err(Error::Locked) } else { Ok(()) }
    }

    fn status(&self) -> Status {
        let report = &self.report;
        let error = self.error().filter(|error| *error != CANCELED);

        let state = match report["gcode_state"].as_str() {
            Some("IDLE") if error.is_some() => State::NeedsAttention,
            Some("IDLE") => State::Idle,
            Some("INIT") => State::Starting,
            Some("PREPARE" | "SLICING" | "RUNNING") => State::Printing,
            Some("PAUSE") => State::Paused,
            Some("FINISH") => State::Finished,
            Some("FAILED") if self.canceled => State::Canceled,
            Some("FAILED") => State::Failed,
            _ => State::Unknown,
        };

        let text = |name: &str| report[name].as_str().filter(|text| !text.is_empty()).map(str::to_owned);

        let temperature = |now: &str, target: &str| {
            Some(Temperature { now: report[now].as_f64()?, target: report[target].as_f64().unwrap_or(0.0) })
        };

        let minutes = report["mc_remaining_time"].as_u64().filter(|_| state.is_busy());

        Status {
            state,
            file: text("subtask_name").or_else(|| text("gcode_file")),
            progress: report["mc_percent"]
                .as_f64()
                .filter(|_| state != State::Idle)
                .map(|percent| (percent / 100.0).clamp(0.0, 1.0)),
            position: None,
            printed: None,
            remaining: minutes.map(|minutes| Duration::from_secs(minutes.saturating_mul(60))),
            nozzle: temperature("nozzle_temper", "nozzle_target_temper"),
            bed: temperature("bed_temper", "bed_target_temper"),
            message: error.map(error_words),
        }
    }
}

impl Access {
    /// The printer may first have to finish a move.
    fn patience_to_act(&self) -> Duration {
        self.patience.max(Duration::from_secs(60))
    }
}

/// The order to print a file that is on the printer.
fn project(path: &str, file: &Uploaded, modules: &[Value]) -> Value {
    // The first models know their storage by another address than the later ones.
    let url = if is_early(modules) { format!("file:///sdcard/{path}") } else { format!("ftp:///{path}") };

    // One place for each filament in the file, with the slot that it comes from.
    let slots: Vec<i32> = file.slots.iter().map(|slot| slot.map_or(-1, i32::from)).collect();

    json!({
        "command": "project_file",
        "param": format!("Metadata/plate_{}.gcode", file.plate),
        "url": url,
        "subtask_name": plain_name(path),
        "md5": "",
        "use_ams": !slots.is_empty(),
        "ams_mapping": slots,
        "bed_type": "auto",
        "timelapse": false,
        "bed_leveling": true,
        "auto_bed_leveling": 1,
        "flow_cali": true,
        "extrude_cali_flag": 1,
        "vibration_cali": true,
        "layer_inspect": true,

        // These are for prints that come through the cloud.
        "project_id": "0",
        "profile_id": "0",
        "task_id": "0",
        "subtask_id": "0",
    })
}

/// The X1, P1 and A1 families.
fn is_early(modules: &[Value]) -> bool {
    let early = ["Bambu Lab X1", "Bambu Lab P1", "Bambu Lab A1"];

    modules.iter().any(|module| {
        let product = module["product_name"].as_str().unwrap_or_default();

        early.iter().any(|name| product.starts_with(name))
            || matches!(module["project_name"].as_str(), Some("C11" | "C12" | "N1" | "N2S"))
            || module["name"] == "rv1126"
    })
}

/// Without folders and endings, as printers show it.
fn plain_name(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let name = name.strip_suffix(".3mf").unwrap_or(name);

    name.strip_suffix(".gcode").unwrap_or(name)
}

/// As the printer and Bambu Lab's help pages write it.
fn error_words(error: u64) -> String {
    format!("error {:04X}-{:04X}, which the printer's screen explains", error >> 16, error & 0xffff)
}

/// Lists are always told as a whole.
fn merge(known: &mut Value, news: Value) {
    match (known, news) {
        (Value::Object(known), Value::Object(news)) => {
            for (name, value) in news {
                merge(known.entry(name).or_insert(Value::Null), value);
            }
        }
        (known, news) => *known = news,
    }
}

/// Other programs count from 1 and talk to the same printer, so this starts where they don't.
fn next_number() -> u32 {
    static COUNT: AtomicU32 = AtomicU32::new(0);

    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let start = (now.as_micros() as u32 ^ std::process::id().rotate_left(16)) % 1_000_000_000;

    // Only the first call finds nothing here.
    let _ = COUNT.compare_exchange(0, start + 1_000_000, Ordering::Relaxed, Ordering::Relaxed);

    COUNT.fetch_add(1, Ordering::Relaxed)
}

fn lost(error: io::Error) -> Error {
    Error::NoAnswer(error.to_string())
}

fn too_long(_: tokio::time::error::Elapsed) -> Error {
    Error::NoAnswer("it took too long".into())
}
