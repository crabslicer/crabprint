//! What every printer that speaks HTTP needs: an address, a key, and answers that are looked at with care.

use std::error::Error as _;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{StreamExt, stream};
#[cfg(feature = "prusalink")]
use reqwest::header::CONTENT_LENGTH;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
#[cfg(any(feature = "moonraker", feature = "octoprint"))]
use reqwest::multipart::{Form, Part};
use reqwest::{Body, Client, RequestBuilder, StatusCode, Url, redirect};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::upload::{Content, Progress};
use crate::{Error, Result, Upload};

/// More than any answer that is read here. It keeps a stranger at the address from filling the memory.
const LARGEST_ANSWER: usize = 4 << 20;
const PIECE: usize = 64 << 10;
/// An upload that does not move for this long is lost. At its end the printer also reads through the file.
const STALLED: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct Http {
    client: Client,
    base: Url,
    patience: Duration,
}

pub struct Answer {
    pub status: StatusCode,
    pub body: Bytes,

    #[cfg(feature = "prusalink")]
    pub headers: HeaderMap,
}

impl Http {
    pub fn new(address: &str, key: Option<(&'static str, &str)>, patience: Duration) -> Result<Self> {
        let mut headers = HeaderMap::new();

        if let Some((name, key)) = key {
            let mut value = HeaderValue::from_str(key)
                .map_err(|_| Error::Setup("the API key has a character that no key has".into()))?;

            value.set_sensitive(true);
            headers.insert(HeaderName::from_static(name), value);
        }

        let client = Client::builder()
            .default_headers(headers)
            .connect_timeout(patience)
            // Following a redirect would hand the key to whoever it points at.
            .redirect(redirect::Policy::none())
            // Printers are near, and a proxy has no use for their keys.
            .no_proxy()
            // A connection that is kept can be gone by the next call, and a print must never be started twice: so a new
            // one each time, and nothing is sent again.
            .pool_max_idle_per_host(0)
            .retry(reqwest::retry::never())
            .build()
            .map_err(|error| Error::Setup(words(error)))?;

        Ok(Self { client, base: base(address)?, patience })
    }

    #[cfg(any(feature = "moonraker", feature = "octoprint"))]
    pub fn get(&self, path: &str) -> RequestBuilder {
        self.client.get(self.url(path)).timeout(self.patience)
    }

    #[cfg(any(feature = "moonraker", feature = "octoprint"))]
    pub fn post(&self, path: &str) -> RequestBuilder {
        self.client.post(self.url(path))
    }

    /// An address from the path's parts, which may hold any character.
    #[cfg(any(feature = "octoprint", feature = "prusalink"))]
    pub fn url_to<'a>(&self, parts: impl Iterator<Item = &'a str>) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut().expect("an http address has a path").pop_if_empty().extend(parts);

        url
    }

    #[cfg(any(feature = "octoprint", feature = "prusalink"))]
    pub fn request(&self, method: reqwest::Method, url: Url) -> RequestBuilder {
        self.client.request(method, url)
    }

    #[cfg(any(feature = "moonraker", feature = "prusalink"))]
    pub fn patience(&self) -> Duration {
        self.patience
    }

    /// A printer may first finish a move.
    pub fn patience_to_act(&self) -> Duration {
        self.patience.max(Duration::from_secs(60))
    }

    #[cfg(any(feature = "moonraker", feature = "octoprint"))]
    fn url(&self, path: &str) -> Url {
        self.base.join(path).expect("the paths here are fixed")
    }
}

impl Answer {
    /// What was asked for, or why not.
    pub fn json(self) -> Result<Value> {
        let answer = self.check()?;

        serde_json::from_slice(&answer.body).map_err(|_| Error::Unexpected("the answer is not JSON".into()))
    }

    /// Whether the printer said yes.
    pub fn check(self) -> Result<Self> {
        if self.status == StatusCode::UNAUTHORIZED {
            return Err(Error::Key);
        }

        if self.status.is_redirection() {
            return Err(Error::Unexpected("it sends us to another address, which may start with https://".into()));
        }

        if !self.status.is_success() {
            let message =
                self.reason().unwrap_or_else(|| self.status.canonical_reason().unwrap_or("no reason given").into());

            return Err(Error::Refused { status: self.status.as_u16(), message });
        }

        Ok(self)
    }

    /// The printer's own words for why not. Each system has them in another place.
    fn reason(&self) -> Option<String> {
        let Ok(body) = serde_json::from_slice::<Value>(&self.body) else {
            let plain = std::str::from_utf8(&self.body).ok()?.trim();

            // A whole page is no reason.
            return (!plain.is_empty() && plain.len() < 300 && !plain.starts_with('<')).then(|| plain.to_owned());
        };

        let places = [&body["error"]["message"], &body["error"], &body["message"], &body["text"], &body["title"]];

        places.into_iter().find_map(text)
    }
}

#[cfg(any(feature = "moonraker", feature = "octoprint"))]
pub fn json_body(request: RequestBuilder, body: &Value) -> RequestBuilder {
    request.header("content-type", "application/json").body(body.to_string())
}

pub fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

pub async fn send(request: RequestBuilder) -> Result<Answer> {
    let response = request.send().await.map_err(lost)?;
    let status = response.status();

    #[cfg(feature = "prusalink")]
    let headers = response.headers().clone();

    let mut body = Vec::new();
    let mut pieces = response.bytes_stream();

    while let Some(piece) = pieces.next().await {
        let piece = piece.map_err(lost)?;

        if body.len() + piece.len() > LARGEST_ANSWER {
            return Err(Error::Unexpected("the answer is far too long".into()));
        }

        body.extend_from_slice(&piece);
    }

    Ok(Answer {
        status,
        body: body.into(),
        #[cfg(feature = "prusalink")]
        headers,
    })
}

/// Sends a form with the file in it, for as long as it moves forward.
#[cfg(any(feature = "moonraker", feature = "octoprint"))]
pub async fn send_file(request: RequestBuilder, form: Form, field: &'static str, upload: Upload) -> Result<Answer> {
    let name = upload.name.clone();
    let (body, size, sent) = open(upload).await?;

    let part = Part::stream_with_length(body, size).file_name(name);
    let part = part.mime_str("application/octet-stream").expect("a fixed type");

    while_it_moves(request.multipart(form.part(field, part)), sent).await
}

/// Sends the file and nothing around it, for as long as it moves forward.
#[cfg(feature = "prusalink")]
pub async fn send_plain_file(request: RequestBuilder, upload: Upload) -> Result<Answer> {
    let (body, size, sent) = open(upload).await?;

    while_it_moves(request.header(CONTENT_LENGTH, size).body(body), sent).await
}

/// The content, its size, and a count of what is on its way.
async fn open(upload: Upload) -> Result<(Body, u64, Arc<AtomicU64>)> {
    let sent = Arc::new(AtomicU64::new(0));
    let Upload { content, progress, .. } = upload;

    let (body, size) = match content {
        Content::Bytes(bytes) => {
            let size = bytes.len() as u64;

            let pieces =
                (0..bytes.len()).step_by(PIECE).map(move |at| Ok(bytes.slice(at..bytes.len().min(at + PIECE))));

            (counted(stream::iter(pieces.collect::<Vec<_>>()), size, sent.clone(), progress), size)
        }

        Content::File(path) => {
            let file = tokio::fs::File::open(path).await.map_err(Error::File)?;
            let about = file.metadata().await.map_err(Error::File)?;

            if !about.is_file() {
                return Err(Error::File(io::Error::new(io::ErrorKind::InvalidInput, "it is not a file")));
            }

            let size = about.len();

            // No more than the size that was announced, should the file grow meanwhile.
            let pieces = stream::try_unfold(file.take(size), |mut file| async move {
                let mut piece = Vec::with_capacity(PIECE);
                let read = (&mut file).take(PIECE as u64).read_to_end(&mut piece).await?;

                Ok((read > 0).then(|| (Bytes::from(piece), file)))
            });

            (counted(pieces, size, sent.clone(), progress), size)
        }
    };

    Ok((body, size, sent))
}

async fn while_it_moves(request: RequestBuilder, sent: Arc<AtomicU64>) -> Result<Answer> {
    let sending = send(request);
    tokio::pin!(sending);

    let mut before = 0;

    loop {
        tokio::select! {
            answer = &mut sending => return answer,
            () = tokio::time::sleep(STALLED) => {
                let now = sent.load(Ordering::Relaxed);

                if now == before {
                    return Err(Error::NoAnswer("the upload stopped moving".into()));
                }

                before = now;
            }
        }
    }
}

fn counted(
    pieces: impl futures_util::Stream<Item = io::Result<Bytes>> + Send + 'static,
    size: u64,
    sent: Arc<AtomicU64>,
    progress: Option<Progress>,
) -> Body {
    Body::wrap_stream(pieces.inspect(move |piece| {
        if let Ok(piece) = piece {
            let now = sent.fetch_add(piece.len() as u64, Ordering::Relaxed) + piece.len() as u64;

            if let Some(progress) = &progress {
                progress(now, size);
            }
        }
    }))
}

fn base(address: &str) -> Result<Url> {
    let address = address.trim();
    let whole = if address.contains("://") { address.to_owned() } else { format!("http://{address}") };

    // The address is left out of the words, for it may hold a password.
    let wrong = |why: &str| Error::Setup(format!("the printer's address can't be used: {why}"));
    let mut url = Url::parse(&whole).map_err(|error| wrong(&error.to_string()))?;

    if !matches!(url.scheme(), "http" | "https") {
        return Err(wrong("it must start with http:// or https://"));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(wrong("it can't have a user name or a password in it"));
    }

    url.set_query(None);
    url.set_fragment(None);

    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }

    Ok(url)
}

fn lost(error: reqwest::Error) -> Error {
    // Reading the file to send happens within the request.
    let mut cause = error.source();

    while let Some(inner) = cause {
        if let Some(io) = inner.downcast_ref::<io::Error>()
            && error.is_body()
        {
            return Error::File(io::Error::new(io.kind(), io.to_string()));
        }

        cause = inner.source();
    }

    if error.is_connect() { Error::Unreachable(words(error)) } else { Error::NoAnswer(words(error)) }
}

/// The innermost cause says the most, such as "connection refused".
fn words(error: reqwest::Error) -> String {
    if error.is_timeout() {
        return "it took too long".into();
    }

    let error = error.without_url();
    let mut cause: &dyn std::error::Error = &error;

    while let Some(inner) = cause.source() {
        cause = inner;
    }

    cause.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let url = |address| base(address).map(String::from).map_err(|error| error.to_string());

        assert_eq!(url("192.168.1.50").unwrap(), "http://192.168.1.50/");
        assert_eq!(url(" voron.local:7125 ").unwrap(), "http://voron.local:7125/");
        assert_eq!(url("https://farm.example/printers/3").unwrap(), "https://farm.example/printers/3/");
        assert!(url("ftp://printer").unwrap_err().contains("http://"));
        assert!(url("").is_err());
        assert!(!url("http://me:secret@printer").unwrap_err().contains("secret"));
    }
}
