//! OctoPrint's REST API, from its documentation: https://docs.octoprint.org/en/main/api/
//!
//! Version 2 answers in new shapes only to those who ask for them, which is not done here. Where a shape has changed,
//! both are read anyway.

use std::time::Duration;

use bytes::Bytes;
use reqwest::multipart::Form;
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};

use crate::http::{self, Answer, Http, json_body, text};
use crate::{Connection, Error, Info, Kind, Result, State, Status, Temperature, Upload, Uploaded};

#[derive(Debug, Clone)]
pub struct OctoPrint {
    http: Http,
}

impl OctoPrint {
    pub fn new(connection: Connection) -> Result<Self> {
        let key = connection.key.as_deref().map(|key| ("x-api-key", key));

        Ok(Self { http: Http::new(&connection.address, key, connection.patience)? })
    }

    pub async fn info(&self) -> Result<Info> {
        let version = ask(self.http.get("api/version")).await?;

        // Others speak this language too, and say their own name here.
        if !version["text"].as_str().is_some_and(|text| text.starts_with("OctoPrint")) {
            return Err(Error::Unexpected("it does not say that it is OctoPrint".into()));
        }

        let ready = self.printer().await?.is_some_and(|printer| printer["state"]["flags"]["operational"] == true);

        Ok(Info { kind: Kind::OctoPrint, name: None, version: text(&version["server"]), ready })
    }

    /// What the printer itself says, or nothing when OctoPrint has no connection to it.
    async fn printer(&self) -> Result<Option<Value>> {
        match ask(self.http.get("api/printer")).await {
            Ok(printer) => Ok(Some(printer)),
            Err(Error::Refused { status: 409, .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn status(&self) -> Result<Status> {
        let (job, printer) = tokio::try_join!(ask(self.http.get("api/job")), self.printer())?;

        let Some(printer) = printer else {
            let words = text(&job["error"]).or_else(|| text(&job["state"]));
            let words = words.unwrap_or_else(|| "OctoPrint is not connected to the printer".into());

            return Ok(Status::only(State::NeedsAttention, Some(words)));
        };

        if !printer["state"]["flags"].is_object() {
            return Err(Error::Unexpected("the answer has no state".into()));
        }

        Ok(read_status(&job, &printer))
    }

    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        upload.check_name()?;

        let form = Form::new().text("select", "false").text("print", "false");
        let answer = http::send_file(self.http.post("api/files/local"), form, "file", upload).await?;

        // The one reason here: it would replace the file that is printing.
        if answer.status == StatusCode::CONFLICT {
            return Err(Error::Busy);
        }

        let answer = read(answer)?;

        // OctoPrint changes names that it does not like. Without its name for the file, there is nothing to start.
        let path = text(&answer["files"]["local"]["path"]).or_else(|| text(&answer["file"]["path"]));
        let path = path.ok_or_else(|| Error::Unexpected("it does not say where it put the file".into()))?;

        Ok(Uploaded::at(path))
    }

    pub async fn download(&self, file: &Uploaded, largest: usize) -> Result<Bytes> {
        let folders = ["downloads", "files", "local"].into_iter().chain(file.path.split('/'));
        let request = self.http.request(Method::GET, self.http.url_to(folders));

        match http::fetch_file(request, largest, self.http.patience()).await {
            // As everywhere here, also for a wrong key.
            Err(Error::Refused { status: 403, .. }) => Err(Error::Key),
            answer => answer,
        }
    }

    pub async fn delete(&self, file: &Uploaded) -> Result<()> {
        let folders = ["api", "files", "local"].into_iter().chain(file.path.trim_start_matches('/').split('/'));
        let url = self.http.url_to(folders);

        // The same request would delete a folder, with all that is in it.
        let about = match ask(self.http.request(Method::GET, url.clone()).timeout(self.http.patience())).await {
            Err(Error::Refused { status: 404, .. }) => return Err(Error::Missing),
            about => about?,
        };

        match about["type"].as_str() {
            Some("folder") => return Err(Error::Missing),
            Some(_) => {}
            None => return Err(Error::Unexpected("it does not say whether this is a file".into())),
        }

        match ask(self.http.request(Method::DELETE, url).timeout(self.http.patience_to_act())).await {
            Err(Error::Refused { status: 404, .. }) => Err(Error::Missing),
            // The one reason here: it is printing.
            Err(Error::Refused { status: 409, .. }) => Err(Error::Busy),
            answer => answer.map(drop),
        }
    }

    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        self.status().await?.check_can_start()?;

        let folders = ["api", "files", "local"].into_iter().chain(file.path.split('/'));
        let request = self.http.request(Method::POST, self.http.url_to(folders)).timeout(self.http.patience_to_act());

        match ask(json_body(request, &json!({ "command": "select", "print": true }))).await {
            Err(Error::Refused { status: 404, .. }) => Err(Error::Missing),
            answer => answer.map(drop),
        }
    }

    pub async fn pause(&self) -> Result<()> {
        // Without the action it would change from one to the other.
        self.command(&json!({ "command": "pause", "action": "pause" })).await
    }

    pub async fn resume(&self) -> Result<()> {
        // While it is still pausing, OctoPrint says yes to this and then stays paused.
        if self.printer().await?.is_some_and(|printer| printer["state"]["flags"]["pausing"] == true) {
            return Err(Error::NotReady("it is still pausing".into()));
        }

        self.command(&json!({ "command": "pause", "action": "resume" })).await
    }

    pub async fn cancel(&self) -> Result<()> {
        self.command(&json!({ "command": "cancel" })).await
    }

    async fn command(&self, command: &Value) -> Result<()> {
        let request = self.http.post("api/job").timeout(self.http.patience_to_act());

        ask(json_body(request, command)).await.map(drop)
    }
}

async fn ask(request: RequestBuilder) -> Result<Value> {
    read(http::send(request).await?)
}

fn read(answer: Answer) -> Result<Value> {
    match answer.status {
        // Also for a missing or a wrong key.
        StatusCode::FORBIDDEN => Err(Error::Key),
        StatusCode::NO_CONTENT => Ok(Value::Null),
        _ => answer.json(),
    }
}

fn read_status(job: &Value, printer: &Value) -> Status {
    let flag = |name: &str| printer["state"]["flags"][name] == true;
    let now = &job["progress"];
    let file = &job["job"]["file"];

    // The documentation calls this a percentage, and shows a part of 1. The place in the file leaves no doubt.
    let place = now["filepos"].as_f64().zip(file["size"].as_f64()).filter(|(_, size)| *size > 0.0);
    let progress = place.map(|(at, size)| at / size).or_else(|| now["completion"].as_f64().map(|done| done / 100.0));
    let progress = progress.map(|progress| progress.clamp(0.0, 1.0));

    let state = if flag("error") || flag("closedOrError") {
        State::NeedsAttention
    } else if flag("paused") {
        State::Paused
    } else if ["printing", "pausing", "cancelling", "resuming", "finishing"].into_iter().any(flag) {
        State::Printing
    } else if flag("operational") {
        // After a print OctoPrint is as ready as before it, and only the progress stays. A canceled one leaves nothing.
        if progress == Some(1.0) { State::Finished } else { State::Idle }
    } else {
        State::Unknown
    };

    let seconds = |value: &Value| value.as_f64().and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());

    let temperature = |heater: &Value| {
        // No target is a heater that is off.
        Some(Temperature { now: heater["actual"].as_f64()?, target: heater["target"].as_f64().unwrap_or(0.0) })
    };

    // While idle, the file is only the one that is selected.
    let print = state.is_busy() || state == State::Finished;
    let troubled = state == State::NeedsAttention;

    Status {
        state,
        file: text(&file["path"]).or_else(|| text(&file["name"])).filter(|_| print),
        progress: progress.filter(|_| print),
        position: now["filepos"].as_u64().filter(|_| state.is_busy()),
        printed: seconds(&now["printTime"]).filter(|_| print),
        remaining: seconds(&now["printTimeLeft"]).filter(|_| state.is_busy()),
        nozzle: temperature(&printer["temperature"]["tool0"]),
        bed: temperature(&printer["temperature"]["bed"]),
        message: text(&job["error"]).or_else(|| text(&printer["state"]["text"]).filter(|_| troubled)),
    }
}
