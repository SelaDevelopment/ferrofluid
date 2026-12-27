use crate::config::S3;
use crate::error::{Error, Result, chain};
use crate::store::{Backend, Stamp, Store, Version, split};
use reqwest::StatusCode;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::ETAG;
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use std::time::Duration;

const CONNECT: Duration = Duration::from_secs(5);
// Time for one whole small request.
const ANSWER: Duration = Duration::from_secs(20);
// Time for one that may move a part of 8 MB.
const MOVE: Duration = Duration::from_secs(60);
const SMALL: usize = 256 * 1024;
// How long a signed address stays valid.
const VALID: Duration = Duration::from_secs(300);

/// Entries as objects that start with their stamp.
pub(crate) struct S3Store {
    client: Client,
    bucket: Bucket,
    credentials: Credentials,
    folder: String,
}

impl S3Store {
    pub(crate) fn open(config: &S3) -> Result<Self> {
        let endpoint = config
            .endpoint
            .parse()
            .map_err(|_| Error::Settings("the S3 endpoint is not an address".into()))?;
        let style = if config.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let client = Client::builder().connect_timeout(CONNECT).timeout(ANSWER);
        let folder = config.folder.trim_matches('/');
        Ok(Self {
            client: client.build().map_err(failed)?,
            bucket: Bucket::new(
                endpoint,
                style,
                config.bucket.clone(),
                config.region.clone(),
            )
            .map_err(|e| Error::Settings(e.to_string()))?,
            credentials: Credentials::new(&config.access_key, config.secret_key.get()),
            folder: if folder.is_empty() {
                String::new()
            } else {
                format!("{folder}/")
            },
        })
    }

    fn write(
        &self,
        key: &str,
        condition: Option<(&'static str, String)>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>> {
        let object = self.object(key);
        let mut action = self.bucket.put_object(Some(&self.credentials), &object);
        let headers = action.headers_mut();
        if let Some((name, value)) = &condition {
            headers.insert(*name, value.as_str());
        }
        let mut request = self.client.put(action.sign(VALID));
        if let Some((name, value)) = &condition {
            request = request.header(*name, value);
        }
        if bytes.len() > SMALL {
            request = request.timeout(MOVE);
        }
        let answer = send(request.body([&stamp[..], bytes].concat()))?;
        match answer.status() {
            StatusCode::OK => {
                let tag = tag(&answer)?;
                Ok(Some(Version { stamp, tag }))
            }
            StatusCode::PRECONDITION_FAILED => Ok(None),
            StatusCode::NOT_FOUND if condition.is_some() => {
                missing(answer)?;
                Ok(None)
            }
            _ => Err(refused(answer)),
        }
    }

    fn object(&self, key: &str) -> String {
        format!("{}{key}", self.folder)
    }
}

impl Backend for S3Store {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        let object = self.object(key);
        let action = self.bucket.get_object(Some(&self.credentials), &object);
        let answer = send(self.client.get(action.sign(VALID)).timeout(MOVE))?;
        match answer.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => {
                missing(answer)?;
                return Ok(None);
            }
            _ => return Err(refused(answer)),
        }
        let tag = tag(&answer)?;
        let bytes = answer.bytes().map_err(failed)?;
        let (bytes, stamp) =
            split(bytes.into()).ok_or_else(|| Error::Refused("an object is cut off".into()))?;
        Ok(Some((bytes, Version { stamp, tag })))
    }

    fn put(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> Result<()> {
        self.write(key, None, stamp, bytes).map(|_| ())
    }

    fn swap(
        &self,
        key: &str,
        was: Option<&Version>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>> {
        let condition = was.map_or_else(
            || ("if-none-match", "*".to_owned()),
            |v| ("if-match", v.tag.clone()),
        );
        self.write(key, Some(condition), stamp, bytes)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let object = self.object(key);
        let action = self.bucket.delete_object(Some(&self.credentials), &object);
        let answer = send(self.client.delete(action.sign(VALID)))?;
        match answer.status() {
            StatusCode::OK | StatusCode::NO_CONTENT => Ok(()),
            StatusCode::NOT_FOUND => missing(answer),
            _ => Err(refused(answer)),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut action = self.bucket.list_objects_v2(Some(&self.credentials));
            action.with_prefix(self.object(prefix));
            if let Some(token) = next.take() {
                action.with_continuation_token(token);
            }
            let answer = send(self.client.get(action.sign(VALID)))?;
            if answer.status() != StatusCode::OK {
                return Err(refused(answer));
            }
            let page = ListObjectsV2::parse_response(&answer.text().map_err(failed)?)
                .map_err(|_| Error::Refused("the list of objects is not readable".into()))?;
            let names = page.contents.into_iter().map(|object| object.key);
            keys.extend(names.filter_map(|n| Some(n.strip_prefix(&self.folder)?.to_owned())));
            next = page.next_continuation_token;
            if next.is_none() {
                return Ok(keys);
            }
        }
    }
}

/// Finds out if conditions of writes are kept, because two servers could own a world without them.
pub(crate) fn probe(store: &impl Store) -> Result<()> {
    let key = format!("probe/{:032x}", rand::random::<u128>());
    let kept = || -> Result<bool> {
        let first = store.swap(&key, None, &[])?;
        let again = store.swap(&key, None, &[])?;
        let wrong = Version {
            stamp: rand::random(),
            tag: "\"00000000000000000000000000000000\"".into(),
        };
        let other = store.swap(&key, Some(&wrong), &[])?;
        let right = store.swap(&key, first.as_ref(), &[])?;
        Ok(first.is_some() && again.is_none() && other.is_none() && right.is_some())
    };
    let kept = kept();
    let _ = store.delete(&key);
    if kept? {
        return Ok(());
    }
    let text = "this S3 service does not support conditional writes";
    Err(Error::Settings(text.into()))
}

// Overload and a write to the same object at the same moment are worth another try.
fn send(request: RequestBuilder) -> Result<Response> {
    let answer = request.send().map_err(failed)?;
    let status = answer.status();
    let busy = [
        StatusCode::CONFLICT,
        StatusCode::REQUEST_TIMEOUT,
        StatusCode::TOO_MANY_REQUESTS,
    ];
    if status.is_server_error() || busy.contains(&status) {
        return Err(Error::Unreachable(reason(answer)));
    }
    Ok(answer)
}

fn tag(answer: &Response) -> Result<String> {
    let tag = answer.headers().get(ETAG).and_then(|t| t.to_str().ok());
    tag.map(str::to_owned)
        .ok_or_else(|| Error::Refused("the S3 service gives no ETag".into()))
}

// Only a missing object is fine, a missing bucket is not.
fn missing(answer: Response) -> Result<()> {
    let reason = reason(answer);
    if reason.contains("NoSuchBucket") {
        return Err(Error::Refused(reason));
    }
    Ok(())
}

fn refused(answer: Response) -> Error {
    Error::Refused(reason(answer))
}

// The code and message of an answer, never the address with its signature.
fn reason(answer: Response) -> String {
    let status = answer.status();
    let body = answer.text().unwrap_or_default();
    let field = |name: &str| {
        let (_, rest) = body.split_once(&format!("<{name}>"))?;
        rest.split_once("</").map(|(text, _)| text)
    };
    match (field("Code"), field("Message")) {
        (Some(code), Some(text)) => format!("{status}, {code}, {text}"),
        (Some(code), None) => format!("{status}, {code}"),
        _ => status.to_string(),
    }
}

fn failed(e: reqwest::Error) -> Error {
    Error::Unreachable(chain(&e.without_url()))
}
