//! waypost-store: index versions in S3-compatible storage.
//!
//! The prepare run publishes a finished index as a new version, the server
//! downloads the latest one at start. Layout in the storage:
//! `<prefix>/v<format>/<version>.wpi` and `<version>.json`. A version exists
//! only when its info file exists; the info file is written last, so an
//! upload that was cut off is never seen. Nothing is ever overwritten.
//!
//! The public calls are blocking. [`Storage`] owns a small tokio runtime, so
//! the callers (a clap binary and a server's blocking task) stay free of async.

mod describe;
mod fetch;
mod publish;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::TryStreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, RetryConfig};
use serde::{Deserialize, Serialize};
use waypost_core::format::{FORMAT_VERSION, FormatError};

use crate::describe::{Op, storage};

pub use fetch::{Fetched, remove_others};
pub use publish::Published;

/// Size of one part when uploading and of one range when downloading. The
/// library stops a request after 30 s, so a range of 8 MiB needs about
/// 1.1 MB/s (32 MiB would need about 4.3 MB/s). S3 allows 10,000 parts in one
/// upload, so 8 MiB parts cap an index at about 80 GB.
const DEFAULT_CHUNK: usize = 8 * 1024 * 1024;
/// Parts or ranges in flight at once.
const CONCURRENCY: usize = 4;
/// The library's defaults (10 retries within 3 minutes) would let one request
/// for a whole index hang for minutes; a start that cannot get an answer
/// should fail soon, so the platform's restart is the retry.
const MAX_RETRIES: usize = 3;
const RETRY_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A fixed text: the address may hold a password, so it is never repeated.
    #[error(
        "storage address must look like s3://bucket/prefix, with no user name, password, query or fragment"
    )]
    Address,
    /// A fixed text: the settings may hold a password, so they are never repeated.
    #[error(
        "the storage endpoint (AWS_ENDPOINT_URL, AWS_ENDPOINT or AWS_ENDPOINT_URL_S3) must not hold a user name or password"
    )]
    Endpoint,
    /// A fixed text: the endpoint is not repeated.
    #[error(
        "the storage endpoint is an http:// address: set AWS_ALLOW_HTTP=true to allow it (a local storage only)"
    )]
    EndpointHttp,
    /// A fixed text: the library's text can repeat the settings it refused.
    #[error("the storage settings are not usable: check the bucket and the AWS_* variables")]
    Setup,
    /// Built by `describe` from fixed parts, never from the library's text.
    #[error("storage gives no answer or an error: {0}")]
    Storage(String),
    #[error("the storage holds no index of format {format}")]
    NoVersion { format: u32 },
    #[error("index version {version} is not in the storage")]
    Missing { version: String },
    #[error("index version {version} is damaged: {reason}")]
    Damaged { version: String, reason: String },
    #[error("index version {version} needs {needed} bytes on the disk, {free} are free")]
    NoSpace {
        version: String,
        needed: u64,
        free: u64,
    },
    #[error("disk: {0}")]
    Io(#[from] std::io::Error),
    #[error("index file: {0}")]
    Index(#[from] FormatError),
}

/// Checks the endpoint variables before any request. Refuses an `@` (a user
/// name or password) in any of the variables the library reads for it, and an
/// `http://` endpoint unless `AWS_ALLOW_HTTP` is true, which the library
/// would refuse only at the first request, with a text that does not name the
/// setting. The errors never repeat the value.
fn check_endpoint(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Result<(), StoreError> {
    let is_http = |v: &str| v.trim_start().to_ascii_lowercase().starts_with("http://");
    let mut at_sign = false;
    let mut http = false;
    // `AWS_ENDPOINT_URL_S3` takes precedence over the other two in the library.
    let mut s3_http = None;
    // The library applies the variables in order: the last one counts.
    let mut allow_http = false;
    for (name, value) in vars {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
            continue;
        };
        if !name.starts_with("AWS_") {
            continue;
        }
        match name.to_ascii_lowercase().as_str() {
            "aws_endpoint_url" | "aws_endpoint" => {
                at_sign |= value.contains('@');
                http |= is_http(value);
            }
            "aws_endpoint_url_s3" => {
                at_sign |= value.contains('@');
                s3_http = Some(is_http(value));
            }
            // The values the library reads as true (object_store config.rs).
            "aws_allow_http" => {
                allow_http = matches!(
                    value.to_ascii_lowercase().as_str(),
                    "1" | "true" | "on" | "yes" | "y"
                );
            }
            _ => {}
        }
    }
    if at_sign {
        Err(StoreError::Endpoint)
    } else if s3_http.unwrap_or(http) && !allow_http {
        Err(StoreError::EndpointHttp)
    } else {
        Ok(())
    }
}

/// Where the versions live: `s3://bucket/prefix`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    bucket: String,
    prefix: String,
}

impl Address {
    /// An empty text is `None`: no storage, work from a local file. Bucket and
    /// prefix are both needed. A user name, password, query or fragment is
    /// refused, and the error never repeats the text.
    pub fn parse(text: &str) -> Result<Option<Address>, StoreError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if text.contains(['@', '?', '#', '\\']) {
            return Err(StoreError::Address);
        }
        let rest = text.strip_prefix("s3://").ok_or(StoreError::Address)?;
        let (bucket, prefix) = rest.split_once('/').ok_or(StoreError::Address)?;
        let prefix = prefix.trim_matches('/');
        let bad_bucket =
            bucket.is_empty() || bucket.contains(|c: char| c == ':' || c.is_whitespace());
        if bad_bucket || prefix.is_empty() || Path::parse(prefix).is_err() {
            return Err(StoreError::Address);
        }
        Ok(Some(Address {
            bucket: bucket.to_string(),
            prefix: prefix.to_string(),
        }))
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }
}

/// The info file of a version (JSON, readers ignore unknown fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub size: u64,
    pub sha256: String,
    /// Hash of the build settings; the prepare run skips a build when it is unchanged.
    pub settings_id: String,
    pub builder_version: String,
    #[serde(default)]
    pub data_date: Option<String>,
}

/// True for a version name such as `20261221T114659Z-8c1d2e3f`.
pub fn is_version(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 25
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'Z'
        && b[16] == b'-'
        && b[17..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

/// What the storage holds as its latest version, after a look at its files.
#[derive(Debug)]
pub enum Latest {
    /// No version of this format.
    None,
    /// The newest version, with an info file that parses and an index file of the stated size.
    Usable(String, Info),
    /// The newest version cannot be used: a server would stop on it.
    Damaged { version: String, reason: String },
}

/// The version names in one `v<format>/` folder of the storage.
#[derive(Default)]
struct Listing {
    /// Versions that have an info file.
    json: BTreeSet<String>,
    /// Versions that have an index file.
    wpi: BTreeSet<String>,
}

pub struct Storage {
    rt: tokio::runtime::Runtime,
    store: Arc<dyn ObjectStore>,
    prefix: Path,
    format: u32,
    chunk: usize,
}

impl Storage {
    /// Connects with the standard `AWS_*` environment variables.
    pub fn open(address: &Address) -> Result<Storage, StoreError> {
        let retry = RetryConfig {
            max_retries: MAX_RETRIES,
            retry_timeout: RETRY_TIMEOUT,
            ..Default::default()
        };
        check_endpoint(std::env::vars_os())?;
        let store = AmazonS3Builder::from_env()
            .with_bucket_name(&address.bucket)
            .with_retry(retry)
            // Some S3-compatible storages have no bulk delete.
            .with_disable_bulk_delete(true)
            .build()
            .map_err(|_| StoreError::Setup)?;
        Self::with_store(
            Arc::new(store),
            &address.prefix,
            FORMAT_VERSION,
            DEFAULT_CHUNK,
        )
    }

    /// Any store, a format and a part size: for tests.
    pub fn with_store(
        store: Arc<dyn ObjectStore>,
        prefix: &str,
        format: u32,
        chunk: usize,
    ) -> Result<Storage, StoreError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let prefix = Path::parse(prefix.trim_matches('/')).map_err(|_| StoreError::Address)?;
        Ok(Storage {
            rt,
            store,
            prefix,
            format,
            chunk: chunk.max(1),
        })
    }

    pub fn format(&self) -> u32 {
        self.format
    }

    /// The latest version of this format and its info file; `None` when there is none.
    pub fn latest(&self) -> Result<Option<(String, Info)>, StoreError> {
        self.rt.block_on(self.latest_async())
    }

    /// Like [`Storage::latest`], and also looks up the index file of the latest
    /// version (size only, nothing is downloaded). An info file that does not
    /// parse, or an index file that is missing or of another size, is
    /// `Latest::Damaged`; a storage error is an error. The SHA-256 is not
    /// checked here, so a file with the right size and other bytes passes.
    pub fn latest_checked(&self) -> Result<Latest, StoreError> {
        self.rt.block_on(self.latest_checked_async())
    }

    async fn latest_checked_async(&self) -> Result<Latest, StoreError> {
        let listing = self.list_folder().await?;
        let Some(version) = listing.json.last().cloned() else {
            return Ok(Latest::None);
        };
        let checked = match self.read_info(&version).await {
            Ok(info) => self.check_index_file(&version, &info).await.map(|()| info),
            Err(e) => Err(e),
        };
        match checked {
            Ok(info) => Ok(Latest::Usable(version, info)),
            Err(StoreError::Damaged { reason, .. }) => Ok(Latest::Damaged { version, reason }),
            Err(e) => Err(e),
        }
    }

    fn folder(&self) -> Path {
        self.prefix.clone().join(format!("v{}", self.format))
    }

    fn object(&self, version: &str, ext: &str) -> Path {
        self.folder().join(format!("{version}.{ext}"))
    }

    async fn list_folder(&self) -> Result<Listing, StoreError> {
        let folder = self.folder();
        let metas: Vec<_> = self
            .store
            .list(Some(&folder))
            .try_collect()
            .await
            .map_err(storage(Op::List))?;
        let mut out = Listing::default();
        for m in metas {
            let Some(name) = m.location.filename() else {
                continue;
            };
            if let Some(v) = name.strip_suffix(".json").filter(|v| is_version(v)) {
                out.json.insert(v.to_string());
            } else if let Some(v) = name.strip_suffix(".wpi").filter(|v| is_version(v)) {
                out.wpi.insert(v.to_string());
            }
        }
        Ok(out)
    }

    async fn latest_async(&self) -> Result<Option<(String, Info)>, StoreError> {
        let listing = self.list_folder().await?;
        let Some(version) = listing.json.last().cloned() else {
            return Ok(None);
        };
        let info = self.read_info(&version).await?;
        Ok(Some((version, info)))
    }

    /// Reads and checks the info file of a version.
    async fn read_info(&self, version: &str) -> Result<Info, StoreError> {
        let path = self.object(version, "json");
        let got = match self.store.get(&path).await {
            Ok(got) => got,
            Err(object_store::Error::NotFound { .. }) => {
                return Err(StoreError::Missing {
                    version: version.to_string(),
                });
            }
            Err(e) => return Err(storage(Op::ReadInfo)(e)),
        };
        let bytes = got.bytes().await.map_err(storage(Op::ReadInfo))?;
        let damaged = |reason: String| StoreError::Damaged {
            version: version.to_string(),
            reason,
        };
        let info: Info = serde_json::from_slice(&bytes)
            .map_err(|e| damaged(format!("info file does not parse: {e}")))?;
        if info.sha256.len() != 64 || !info.sha256.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(damaged("info file holds no SHA-256".into()));
        }
        Ok(info)
    }
}
