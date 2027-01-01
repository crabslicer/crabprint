//! Moonraker's HTTP API, from its documentation: https://moonraker.readthedocs.io/en/latest/external_api/introduction/

use std::time::Duration;

use bytes::Bytes;
use reqwest::multipart::Form;
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};

use crate::http::{self, Answer, Http, json_body, text};
use crate::{Connection, Error, Info, Kind, Result, State, Status, Temperature, Upload, Uploaded};

/// Below this much, the time so far says too little about the time left.
const ENOUGH_TO_GUESS: f64 = 0.02;

#[derive(Debug, Clone)]
pub struct Moonraker {
    http: Http,
}

impl Moonraker {
    pub fn new(connection: Connection) -> Result<Self> {
        let key = connection.key.as_deref().map(|key| ("x-api-key", key));

        Ok(Self { http: Http::new(&connection.address, key, connection.patience)? })
    }

    pub async fn info(&self) -> Result<Info> {
        let (state, server) = self.server().await?;
        let ready = state == "ready";

        // Klipper knows the name, and answers only while it runs. The name is not worth failing for.
        let name = match ready {
            true => ask(self.http.get("printer/info")).await.ok().and_then(|info| text(&info["hostname"])),
            false => None,
        };

        // It says this when it can't find out.
        let version = text(&server["moonraker_version"]).filter(|version| version != "?");

        Ok(Info { kind: Kind::Moonraker, name, version, ready })
    }

    /// The state of Klipper, and all of what Moonraker says about itself.
    async fn server(&self) -> Result<(String, Value)> {
        let server = ask(self.http.get("server/info")).await?;

        match text(&server["klippy_state"]) {
            Some(state) => Ok((state, server)),
            None => Err(Error::Unexpected("it is not Moonraker, for it says nothing about Klipper".into())),
        }
    }

    pub async fn status(&self) -> Result<Status> {
        let objects = json!({ "objects": {
            "webhooks": null,
            "print_stats": null,
            "virtual_sdcard": ["progress", "file_position"],
            "display_status": ["progress"],
            "extruder": ["temperature", "target"],
            "heater_bed": ["temperature", "target"],
        }});

        let request = self.http.post("printer/objects/query").timeout(self.http.patience());

        match ask(json_body(request, &objects)).await {
            Ok(answer) if answer["status"].is_object() => Ok(read_status(&answer["status"])),
            Ok(_) => Err(Error::Unexpected("the answer has no status".into())),
            // Without Klipper there is nobody to answer. Moonraker knows whether that is why.
            Err(refused @ Error::Refused { .. }) => match self.server().await?.0.as_str() {
                "ready" => Err(refused),
                "startup" => Ok(Status::only(State::Starting, None)),
                "disconnected" => Ok(Status::only(State::NeedsAttention, Some("Klipper is not running".into()))),
                other => Ok(Status::only(State::NeedsAttention, Some(format!("Klipper says: {other}")))),
            },
            Err(error) => Err(error),
        }
    }

    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        upload.check_name()?;

        let name = upload.name.clone();
        let form = Form::new().text("root", "gcodes");
        let answer = http::send_file(self.http.post("server/files/upload"), form, "file", upload).await?;

        // The file is in use.
        if answer.status == StatusCode::FORBIDDEN && self.status().await?.state.is_busy() {
            return Err(Error::Busy);
        }

        // The printer may have given it another name.
        let path = text(&read(answer)?["item"]["path"]).unwrap_or(name);

        Ok(Uploaded::at(path))
    }

    pub async fn download(&self, file: &Uploaded, largest: usize) -> Result<Bytes> {
        let folders = ["server", "files", "gcodes"].into_iter().chain(file.path.split('/'));

        http::fetch_file(self.http.request(Method::GET, self.http.url_to(folders)), largest, self.http.patience()).await
    }

    pub async fn delete(&self, file: &Uploaded) -> Result<()> {
        let folders = ["server", "files", "gcodes"].into_iter().chain(file.path.trim_start_matches('/').split('/'));
        let request = self.http.request(Method::DELETE, self.http.url_to(folders));
        let answer = http::send(request.timeout(self.http.patience_to_act())).await?;

        // The file is in use.
        if answer.status == StatusCode::FORBIDDEN && self.status().await?.state.is_busy() {
            return Err(Error::Busy);
        }

        match read(answer) {
            Err(Error::Refused { status: 404, .. }) => Err(Error::Missing),
            // Also for a folder, which has a request of its own.
            Err(Error::Refused { status: 400, message }) if message.contains("Invalid file path") => {
                Err(Error::Missing)
            }
            answer => answer.map(drop),
        }
    }

    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        self.status().await?.check_can_start()?;

        let request = json_body(self.command_request("start"), &json!({ "filename": file.path }));

        match ask(request).await {
            Err(Error::Refused { status: 400, message }) if message.contains("Unable to open file") => {
                Err(Error::Missing)
            }
            answer => answer.map(drop),
        }
    }

    pub async fn pause(&self) -> Result<()> {
        self.command("pause").await
    }

    pub async fn resume(&self) -> Result<()> {
        if self.status().await?.state == State::Printing {
            return Err(Error::NotReady("it is not paused".into()));
        }

        self.command("resume").await
    }

    pub async fn cancel(&self) -> Result<()> {
        self.command("cancel").await
    }

    /// Klipper says yes to these at any time, also when it does nothing.
    async fn command(&self, command: &str) -> Result<()> {
        let status = self.status().await?;

        if !status.state.is_busy() {
            // It may have stopped for a reason.
            status.check_can_start()?;

            return Err(Error::NotReady("nothing is printing".into()));
        }

        ask(self.command_request(command)).await.map(drop)
    }

    fn command_request(&self, command: &str) -> RequestBuilder {
        self.http.post(&format!("printer/print/{command}")).timeout(self.http.patience_to_act())
    }
}

async fn ask(request: RequestBuilder) -> Result<Value> {
    read(http::send(request).await?)
}

fn read(answer: Answer) -> Result<Value> {
    let mut body = answer.json()?;

    // Answers come in a "result", though the documentation shows most of them without.
    Ok(match body.get_mut("result") {
        Some(result) => result.take(),
        None => body,
    })
}

fn read_status(objects: &Value) -> Status {
    let stats = &objects["print_stats"];
    let webhooks = &objects["webhooks"];

    match webhooks["state"].as_str() {
        None | Some("ready") => {}
        Some("startup") => return Status::only(State::Starting, text(&webhooks["state_message"])),
        Some(_) => return Status::only(State::NeedsAttention, text(&webhooks["state_message"])),
    }

    let state = match stats["state"].as_str() {
        Some("standby") => State::Idle,
        Some("printing") => State::Printing,
        Some("paused") => State::Paused,
        Some("complete") => State::Finished,
        Some("cancelled") => State::Canceled,
        Some("error") => State::Failed,
        _ => State::Unknown,
    };

    let share = |value: &Value| value["progress"].as_f64().map(|progress| progress.clamp(0.0, 1.0));

    // The display's comes from the slicer, when it wrote any, and follows the time better than the place in the file.
    let progress = match state {
        State::Idle => None,
        State::Finished => Some(1.0),
        _ => share(&objects["display_status"]).or_else(|| share(&objects["virtual_sdcard"])),
    };

    let printed = match state {
        State::Idle => None,
        _ => stats["print_duration"].as_f64().and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
    };

    // While it heats and homes, the place in the file moves on, and the time that counts does not.
    let remaining = match (progress, printed.filter(|printed| !printed.is_zero())) {
        (Some(progress), Some(printed)) if state.is_busy() && progress >= ENOUGH_TO_GUESS => {
            Duration::try_from_secs_f64(printed.as_secs_f64() * (1.0 - progress) / progress).ok()
        }

        _ => None,
    };

    let temperature =
        |heater: &Value| Some(Temperature { now: heater["temperature"].as_f64()?, target: heater["target"].as_f64()? });

    Status {
        state,
        file: text(&stats["filename"]),
        progress,
        position: objects["virtual_sdcard"]["file_position"].as_u64().filter(|_| state.is_busy()),
        printed,
        remaining,
        nozzle: temperature(&objects["extruder"]),
        bed: temperature(&objects["heater_bed"]),
        message: text(&stats["message"]),
    }
}
