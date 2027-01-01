//! PrusaLink's API, from Prusa's own description: https://github.com/prusa3d/Prusa-Link-Web/tree/master/spec

use std::time::Duration;

use digest_auth::{AuthContext, HttpMethod};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue, WWW_AUTHENTICATE};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde_json::Value;

use crate::http::{self, Answer, Http, text};
use crate::{Connection, Error, Info, Kind, Login, Result, State, Status, Temperature, Upload, Uploaded};

#[derive(Debug, Clone)]
pub struct PrusaLink {
    http: Http,
    login: Option<Login>,
    storage: Option<String>,
}

impl PrusaLink {
    pub fn new(connection: Connection) -> Result<Self> {
        if connection.key.is_some() && connection.login.is_some() {
            return Err(Error::Setup("PrusaLink takes a key or a login, and not both".into()));
        }

        let key = connection.key.as_deref().map(|key| ("x-api-key", key));
        let http = Http::new(&connection.address, key, connection.patience)?;

        Ok(Self { http, login: connection.login, storage: connection.storage })
    }

    pub async fn info(&self) -> Result<Info> {
        let version = self.get(&["api", "version"]).await?;

        if !version["text"].as_str().is_some_and(|text| text.starts_with("PrusaLink")) {
            return Err(Error::Unexpected("it does not say that it is PrusaLink".into()));
        }

        let about = self.get_if_there(&["api", "v1", "info"]).await?;
        let status = self.status().await?;

        Ok(Info {
            kind: Kind::PrusaLink,
            name: text(&about["name"]).or_else(|| text(&about["hostname"])),
            version: text(&version["version"]).or_else(|| text(&version["server"])),
            ready: !matches!(status.state, State::NeedsAttention | State::Occupied | State::Unknown),
        })
    }

    pub async fn status(&self) -> Result<Status> {
        let status = self.get(&["api", "v1", "status"]).await?;

        if !status["printer"]["state"].is_string() {
            return Err(Error::Unexpected("the answer has no state".into()));
        }

        // Only the job knows the file. It may be over by now, and the rest is worth telling without it.
        let job = match status["job"]["id"].is_number() {
            true => self.get_if_there(&["api", "v1", "job"]).await?,
            false => Value::Null,
        };

        Ok(read_status(&status, &job))
    }

    pub async fn upload(&self, upload: Upload) -> Result<Uploaded> {
        upload.check_name()?;

        let path = format!("{}/{}", self.storage().await?, upload.name);

        let request = self.request(Method::PUT, &files(&path)).await?;
        let request = request.header(CONTENT_TYPE, "application/octet-stream");
        let request = request.header("overwrite", "?1").header("print-after-upload", "?0");

        match http::send_plain_file(request, upload).await?.check() {
            Err(conflict @ Error::Refused { status: 409, .. }) => Err(self.why(conflict).await),
            answer => answer.map(|_| Uploaded::at(path)),
        }
    }

    /// Where files go: what was asked for, or else the first storage that takes them.
    async fn storage(&self) -> Result<String> {
        if let Some(storage) = &self.storage {
            return Ok(storage.trim_matches('/').into());
        }

        let storages = match self.get(&["api", "v1", "storage"]).await {
            Err(Error::Refused { status: 404, .. }) => {
                return Err(Error::Unexpected("its PrusaLink is too old to take files this way".into()));
            }
            answer => answer?,
        };

        let usable = |storage: &&Value| storage["available"] == true && storage["read_only"] != true;
        let storage = storages["storage_list"].as_array().into_iter().flatten().find(usable);
        let path = storage.and_then(|storage| storage["path"].as_str()).map(|path| path.trim_matches('/'));

        match path {
            Some(path) if !path.is_empty() => Ok(path.into()),
            _ => Err(Error::NotReady("it has no storage for files, such as a USB drive".into())),
        }
    }

    pub async fn delete(&self, file: &Uploaded) -> Result<()> {
        let path = files(&file.path);

        // The same request would delete a folder.
        let about = match self.get(&path).await {
            Err(Error::Refused { status: 404, .. }) => return Err(Error::Missing),
            about => about?,
        };

        match about["type"].as_str() {
            Some("FOLDER") => return Err(Error::Missing),
            Some(_) => {}
            None => return Err(Error::Unexpected("it does not say whether this is a file".into())),
        }

        let request = self.request(Method::DELETE, &path).await?;

        match http::send(request.timeout(self.http.patience_to_act())).await?.check() {
            Err(Error::Refused { status: 404, .. }) => Err(Error::Missing),
            Err(conflict @ Error::Refused { status: 409, .. }) => Err(self.why(conflict).await),
            answer => answer.map(drop),
        }
    }

    pub async fn start(&self, file: &Uploaded) -> Result<()> {
        self.status().await?.check_can_start()?;

        let request = self.request(Method::POST, &files(&file.path)).await?;

        match http::send(request.timeout(self.http.patience_to_act())).await?.check() {
            Err(Error::Refused { status: 404, .. }) => Err(Error::Missing),
            Err(conflict @ Error::Refused { status: 409, .. }) => Err(self.why(conflict).await),
            answer => answer.map(drop),
        }
    }

    /// A conflict has many reasons. The one that matters most is a print that is under way.
    async fn why(&self, conflict: Error) -> Error {
        match self.status().await {
            Ok(status) if status.state.is_busy() => Error::Busy,
            _ => conflict,
        }
    }

    pub async fn pause(&self) -> Result<()> {
        self.to_job(Method::PUT, Some("pause")).await
    }

    pub async fn resume(&self) -> Result<()> {
        self.to_job(Method::PUT, Some("resume")).await
    }

    pub async fn cancel(&self) -> Result<()> {
        self.to_job(Method::DELETE, None).await
    }

    /// Commands name the job that they are for, so they never hit one that was started meanwhile.
    async fn to_job(&self, method: Method, command: Option<&str>) -> Result<()> {
        let status = self.get(&["api", "v1", "status"]).await?;

        let Some(id) = status["job"]["id"].as_u64() else {
            return Err(Error::NotReady("nothing is printing".into()));
        };

        let id = id.to_string();
        let path: Vec<&str> = ["api", "v1", "job", &id].into_iter().chain(command).collect();
        let request = self.request(method, &path).await?;

        http::send(request.timeout(self.http.patience_to_act())).await?.check().map(drop)
    }

    async fn get(&self, path: &[&str]) -> Result<Value> {
        let request = self.request(Method::GET, path).await?;
        let answer = http::send(request.timeout(self.http.patience())).await?;

        if answer.status == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }

        answer.json()
    }

    /// For what is worth knowing, and not worth failing for when the printer has no such thing.
    async fn get_if_there(&self, path: &[&str]) -> Result<Value> {
        match self.get(path).await {
            Err(Error::Refused { .. }) => Ok(Value::Null),
            answer => answer,
        }
    }

    /// A request that is signed in, if there is a login.
    async fn request(&self, method: Method, path: &[&str]) -> Result<RequestBuilder> {
        let url = self.http.url_to(path.iter().copied());

        let signature = match &self.login {
            Some(login) => self.sign(login, &method, &url).await?,
            None => None,
        };

        // Without this, errors come as plain text.
        let request = self.http.request(method, url).header(ACCEPT, "application/json");

        Ok(match signature {
            Some(signature) => request.header(AUTHORIZATION, signature),
            None => request,
        })
    }

    /// Signs with HTTP Digest, which needs a challenge from the printer first. A request that does nothing fetches it, so
    /// that a file or a command is never sent twice.
    async fn sign(&self, login: &Login, method: &Method, url: &Url) -> Result<Option<HeaderValue>> {
        let harmless = self.http.request(Method::GET, self.http.url_to(["api", "version"].into_iter()));
        let answer = http::send(harmless.timeout(self.http.patience())).await?;

        if answer.status != StatusCode::UNAUTHORIZED {
            // It lets everybody in, or has something else to say, which the request itself will hear too.
            return Ok(None);
        }

        let challenge = read_challenge(&answer)?;
        let strange = |_| Error::Unexpected("its way to sign in is not known".into());
        let mut challenge = digest_auth::parse(&challenge).map_err(strange)?;

        let method = HttpMethod::from(method.as_str());
        let context = AuthContext::new_with_method(&login.user, &login.password, url.path(), None::<&[u8]>, method);
        let signature = challenge.respond(&context).map_err(strange)?.to_header_string();

        let mut signature = HeaderValue::from_str(&signature)
            .map_err(|_| Error::Setup("the user name has a character that can't be sent".into()))?;
        signature.set_sensitive(true);

        Ok(Some(signature))
    }
}

/// A printer can offer several ways to sign in.
fn read_challenge(answer: &Answer) -> Result<String> {
    let offers = answer.headers.get_all(WWW_AUTHENTICATE).iter().filter_map(|offer| offer.to_str().ok());
    let is_digest = |offer: &&str| offer.get(..7).is_some_and(|start| start.eq_ignore_ascii_case("digest "));

    match offers.into_iter().find(is_digest) {
        Some(offer) => Ok(offer.into()),
        None => Err(Error::Unexpected("it does not offer to sign in with a password".into())),
    }
}

fn files(path: &str) -> Vec<&str> {
    ["api", "v1", "files"].into_iter().chain(path.split('/').filter(|part| !part.is_empty())).collect()
}

fn read_status(status: &Value, job: &Value) -> Status {
    let printer = &status["printer"];
    let now = &status["job"];
    let has_job = now["id"].is_number();

    let state = match printer["state"].as_str() {
        Some("IDLE" | "READY") => State::Idle,
        Some("PRINTING") => State::Printing,
        Some("PAUSED") => State::Paused,
        Some("FINISHED") => State::Finished,
        Some("STOPPED") => State::Canceled,
        Some("ERROR" | "ATTENTION") => State::NeedsAttention,
        // On its way into or out of a print, or at something of its own.
        Some("BUSY") if has_job => State::Printing,
        Some("BUSY") => State::Occupied,
        _ => State::Unknown,
    };

    let seconds = |value: &Value| value.as_f64().and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());

    let temperature = |now: &str, target: &str| {
        Some(Temperature { now: printer[now].as_f64()?, target: printer[target].as_f64().unwrap_or(0.0) })
    };

    // It says "OK" when all is well, which is not worth a message.
    let words = &printer["status_printer"];
    let message = text(&words["message"]).filter(|_| words["ok"] == false);

    Status {
        state,
        file: text(&job["file"]["display_name"]).or_else(|| text(&job["file"]["name"])),
        progress: now["progress"].as_f64().map(|percent| (percent / 100.0).clamp(0.0, 1.0)),
        position: None,
        printed: seconds(&now["time_printing"]),
        remaining: seconds(&now["time_remaining"]).filter(|_| state.is_busy()),
        nozzle: temperature("temp_nozzle", "target_nozzle"),
        bed: temperature("temp_bed", "target_bed"),
        message,
    }
}
