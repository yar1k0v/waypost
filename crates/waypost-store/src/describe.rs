//! Error texts that cannot hold a secret (NFR-IDX-1).
//!
//! The text of an `object_store` error holds the request URL and the body the
//! server sent back, and a body can name a key ID or a token. So the library's
//! text is never printed. Our own text is built from fixed parts: the
//! operation, the kind of failure, the HTTP status, an S3 error code that is
//! plain letters and digits, and for a connection problem the kind of the
//! `std::io::Error` behind it, or else the kind of the HTTP failure as a fixed word.

use std::io::ErrorKind;

use object_store::RetryError;
use object_store::client::{HttpError, HttpErrorKind};

use crate::StoreError;

/// What the code was doing when the storage failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    List,
    ReadInfo,
    LookUp,
    Download,
    Upload,
    WriteInfo,
    Delete,
}

impl Op {
    fn text(self) -> &'static str {
        match self {
            Op::List => "list the versions",
            Op::ReadInfo => "read the info file",
            Op::LookUp => "look up the index file",
            Op::Download => "download the index file",
            Op::Upload => "upload the index file",
            Op::WriteInfo => "write the info file",
            Op::Delete => "delete a version",
        }
    }
}

/// Everything about a failure that is safe to print.
#[derive(Debug, Default)]
pub(crate) struct Facts {
    pub(crate) not_found: bool,
    pub(crate) denied: bool,
    pub(crate) status: Option<u16>,
    pub(crate) code: Option<String>,
    pub(crate) timeout: bool,
    pub(crate) io: Option<ErrorKind>,
    /// The kind of the first `HttpError` in the chain.
    pub(crate) http: Option<HttpErrorKind>,
}

/// A fixed word for a kind of HTTP client failure.
fn http_kind_word(kind: HttpErrorKind) -> &'static str {
    match kind {
        HttpErrorKind::InvalidRequest => "invalid request",
        HttpErrorKind::Connect => "connect",
        HttpErrorKind::Request => "request",
        HttpErrorKind::Timeout => "timeout",
        HttpErrorKind::Interrupted => "interrupted",
        HttpErrorKind::Decode => "decode",
        // `Unknown`, and kinds a later version of the library adds.
        _ => "unknown",
    }
}

/// The S3 `<Code>` of an error body, only when it is 1 to 64 ASCII letters or digits.
pub(crate) fn code_of(body: &str) -> Option<String> {
    let start = body.find("<Code>")? + "<Code>".len();
    let len = body[start..].find("</Code>")?;
    let code = &body[start..start + len];
    let plain = (1..=64).contains(&code.len()) && code.bytes().all(|c| c.is_ascii_alphanumeric());
    plain.then(|| code.to_string())
}

impl Facts {
    /// Reads the kind of the error and walks its source chain.
    pub(crate) fn of(error: &object_store::Error) -> Facts {
        let mut facts = Facts {
            not_found: matches!(error, object_store::Error::NotFound { .. }),
            denied: matches!(
                error,
                object_store::Error::PermissionDenied { .. }
                    | object_store::Error::Unauthenticated { .. }
            ),
            ..Facts::default()
        };
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(e) = current {
            if let Some(retry) = e.downcast_ref::<RetryError>()
                && facts.status.is_none()
            {
                facts.status = retry.status().map(|s| s.as_u16());
                facts.code = retry.body().and_then(code_of);
            }
            if let Some(http) = e.downcast_ref::<HttpError>() {
                facts.timeout |= http.kind() == HttpErrorKind::Timeout;
                facts.http.get_or_insert(http.kind());
            }
            if let Some(io) = e.downcast_ref::<std::io::Error>()
                && facts.io.is_none()
            {
                facts.io = Some(io.kind());
            }
            current = e.source();
        }
        facts
    }

    /// The text: `<operation>: <kind> (<details>)`.
    pub(crate) fn text(&self, op: Op) -> String {
        let kind = if self.not_found || self.status == Some(404) {
            "not found"
        } else if self.denied || matches!(self.status, Some(401 | 403)) {
            "access denied"
        } else {
            "no answer"
        };
        let mut details = Vec::new();
        if let Some(status) = self.status {
            details.push(format!("HTTP status {status}"));
        }
        if let Some(code) = &self.code {
            details.push(format!("code {code}"));
        }
        if self.timeout || self.io == Some(ErrorKind::TimedOut) {
            details.push("timeout".to_string());
        } else if let Some(kind) = self.io {
            details.push(format!("connection error {kind:?}"));
        } else if self.status.is_none()
            && let Some(kind) = self.http
        {
            // No status and no I/O kind: the kind of the HTTP failure, a fixed word.
            details.push(format!("request error: {}", http_kind_word(kind)));
        }
        if details.is_empty() {
            format!("{}: {kind}", op.text())
        } else {
            format!("{}: {kind} ({})", op.text(), details.join(", "))
        }
    }
}

/// The text of a storage error, from fixed parts only.
pub(crate) fn describe(op: Op, error: &object_store::Error) -> String {
    Facts::of(error).text(op)
}

/// For `map_err`: `.map_err(storage(Op::List))`.
pub(crate) fn storage(op: Op) -> impl Fn(object_store::Error) -> StoreError {
    move |e| StoreError::Storage(describe(op, &e))
}
