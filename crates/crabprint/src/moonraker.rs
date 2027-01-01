//! Moonraker's HTTP API, from its documentation: https://moonraker.readthedocs.io/en/latest/external_api/introduction/

use std::time::Duration;

use reqwest::multipart::Form;
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};

use crate::http::{self, Answer, Http};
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
        Ok(Info { kind: Kind::Moonraker, name, version: text(&server["moonraker_version"]), ready })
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
            "virtual_sdcard": ["progress"],
            "display_status": ["progress"],
            "extruder": ["temperature", "target"],
            "heater_bed": ["temperature", "target"],
        }});
        let request = self.http.post("printer/objects/query").timeout(self.http.patience);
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
        // The printer may have given it another name.
        let path = text(&read(answer)?["item"]["path"]).unwrap_or(name);
        Ok(Uploaded { path })
    }

    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        let status = self.status().await?;
        match status.state {
            state if state.is_busy() => return Err(Error::Busy),
            State::Starting => return Err(Error::NotReady("it is starting".into())),
            State::NeedsAttention => {
                return Err(Error::NotReady(status.message.unwrap_or_else(|| "it needs attention".into())));
            }
            _ => {}
        }
        let request = json_body(self.command_request("start"), &json!({ "filename": file.path }));
        ask(request).await.map(drop)
    }

    pub async fn command(&self, command: &str) -> Result<()> {
        ask(self.command_request(command)).await.map(drop)
    }

    fn command_request(&self, command: &str) -> RequestBuilder {
        let patience = self.http.patience.max(Duration::from_secs(60));
        self.http.post(&format!("printer/print/{command}")).timeout(patience)
    }
}

fn json_body(request: RequestBuilder, body: &Value) -> RequestBuilder {
    request.header("content-type", "application/json").body(body.to_string())
}

async fn ask(request: RequestBuilder) -> Result<Value> {
    read(http::send(request).await?)
}

fn read(answer: Answer) -> Result<Value> {
    let body = serde_json::from_slice::<Value>(&answer.body);
    if answer.status == StatusCode::UNAUTHORIZED {
        return Err(Error::Key);
    }
    if answer.status.is_redirection() {
        return Err(Error::Unexpected("it sends us to another address".into()));
    }
    if !answer.status.is_success() {
        let message = body.ok().and_then(|body| text(&body["error"]["message"]).or_else(|| text(&body["message"])));
        let message = message.unwrap_or_else(|| answer.status.canonical_reason().unwrap_or("no reason given").into());
        return Err(Error::Refused { status: answer.status.as_u16(), message });
    }
    let mut body = body.map_err(|_| Error::Unexpected("the answer is not JSON".into()))?;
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
    let remaining = match (progress, printed) {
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
        printed,
        remaining,
        nozzle: temperature(&objects["extruder"]),
        bed: temperature(&objects["heater_bed"]),
        message: text(&stats["message"]),
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}
