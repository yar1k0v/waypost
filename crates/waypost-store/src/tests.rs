//! Scenario tests with the in-memory store of `object_store`: no network.
//! Each test is named with the scenario ID of the feature doc.
#![allow(non_snake_case)]

use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use futures_util::stream::BoxStream;
use object_store::aws::AmazonS3Builder;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
};
use waypost_core::format::{BuildSettings, IndexWriter, Meta};

use super::*;
use crate::describe::{Facts, Op, code_of, describe};

/// A tiny but valid index; `tag` makes its bytes (and hash) differ.
fn sample(dir: &FsPath, tag: &str) -> PathBuf {
    let path = dir.join(format!("{tag}.wpi"));
    let mut w = IndexWriter::create(&path).unwrap();
    w.add_bytes("strings", tag.repeat(40).as_bytes()).unwrap();
    let meta = Meta {
        builder_version: "test".into(),
        data_date: Some("2026-12-01T00:00:00Z".into()),
        settings: BuildSettings {
            street_cell: 50_000,
            admin_cell: 500_000,
            langs: vec!["en".into()],
        },
        ..Default::default()
    };
    w.finish(meta).unwrap();
    path
}

/// The n-th minute of a fixed hour: later n, later version name.
fn at(n: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 11, n, 0).unwrap()
}

fn storage_of(mem: &Arc<dyn ObjectStore>, format: u32) -> Storage {
    Storage::with_store(mem.clone(), "index", format, 64).unwrap()
}

fn mem() -> Arc<dyn ObjectStore> {
    Arc::new(InMemory::new())
}

fn publish(s: &Storage, dir: &FsPath, tag: &str, minute: u32, keep: u32) -> String {
    let file = sample(dir, tag);
    let done = s
        .publish_at(&file, "settings-1", keep, None, at(minute))
        .unwrap();
    assert!(done.warnings.is_empty(), "{:?}", done.warnings);
    done.version
}

fn versions(s: &Storage) -> (Vec<String>, Vec<String>) {
    let l = s.rt.block_on(s.list_folder()).unwrap();
    (l.json.into_iter().collect(), l.wpi.into_iter().collect())
}

/// Wraps the in-memory store and cuts off the second part of an upload once armed.
#[derive(Debug)]
struct CutOff {
    inner: InMemory,
    armed: AtomicBool,
}

impl fmt::Display for CutOff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CutOff({})", self.inner)
    }
}

#[derive(Debug)]
struct CutOffUpload {
    inner: Box<dyn MultipartUpload>,
    parts: usize,
    armed: bool,
}

#[async_trait]
impl MultipartUpload for CutOffUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        self.parts += 1;
        if self.armed && self.parts == 2 {
            return Box::pin(async {
                Err(object_store::Error::Generic {
                    store: "test",
                    source: "connection cut off".into(),
                })
            });
        }
        self.inner.put_part(data)
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        self.inner.complete().await
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        self.inner.abort().await
    }
}

#[async_trait]
impl ObjectStore for CutOff {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        let inner = self.inner.put_multipart_opts(location, opts).await?;
        Ok(Box::new(CutOffUpload {
            inner,
            parts: 0,
            armed: self.armed.load(Ordering::SeqCst),
        }))
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[test]
fn FR_IDX_1_3_cut_off_upload_leaves_the_latest_version() {
    let tmp = tempfile::tempdir().unwrap();
    let cut = Arc::new(CutOff {
        inner: InMemory::new(),
        armed: AtomicBool::new(false),
    });
    let s = Storage::with_store(cut.clone(), "index", 4, 64).unwrap();
    let earlier = publish(&s, tmp.path(), "a", 1, 3);

    cut.armed.store(true, Ordering::SeqCst);
    let file = sample(tmp.path(), "b");
    let err = s
        .publish_at(&file, "settings-1", 3, None, at(2))
        .unwrap_err();
    assert!(matches!(err, StoreError::Storage(_)), "{err}");

    // The info file was not written: the latest version is the earlier one.
    let (version, _) = s.latest().unwrap().unwrap();
    assert_eq!(version, earlier);
    // A starting server gets the earlier version.
    let disk = tmp.path().join("disk");
    let got = s.fetch(&disk, None).unwrap();
    assert_eq!(got.version, earlier);
    assert_eq!(versions(&s).0, vec![earlier]);
}

#[test]
fn FR_IDX_2_3_damaged_or_short_index_is_refused_and_named() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let s = storage_of(&mem, 4);
    let version = publish(&s, tmp.path(), "a", 1, 3);
    let object = s.object(&version, "wpi");
    let original =
        s.rt.block_on(async { mem.get(&object).await.unwrap().bytes().await.unwrap() });
    let disk = tmp.path().join("disk");

    // One changed byte: same size, other hash.
    let mut changed = original.to_vec();
    let last = changed.len() / 2;
    changed[last] ^= 0xff;
    s.rt.block_on(mem.put(&object, PutPayload::from(changed)))
        .unwrap();
    let err = s.fetch(&disk, None).unwrap_err();
    match &err {
        StoreError::Damaged { version: v, reason } => {
            assert_eq!(v, &version);
            assert!(reason.contains("SHA-256"), "{reason}");
        }
        other => panic!("not Damaged: {other}"),
    }
    assert!(err.to_string().contains(&version));
    let folder = disk.join("v4");
    assert_eq!(
        std::fs::read_dir(&folder).unwrap().count(),
        0,
        "no file is left"
    );

    // A short file is damaged too, and is not taken for a network problem.
    let short = original.slice(..original.len() - 10);
    s.rt.block_on(mem.put(&object, PutPayload::from(short)))
        .unwrap();
    let err = s.fetch(&disk, None).unwrap_err();
    assert!(matches!(err, StoreError::Damaged { .. }), "{err}");
    assert!(err.to_string().contains(&version));
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);

    // The good file downloads and is not downloaded again.
    s.rt.block_on(mem.put(&object, PutPayload::from(original)))
        .unwrap();
    let first = s.fetch(&disk, None).unwrap();
    assert!(first.download.is_some());
    let second = s.fetch(&disk, None).unwrap();
    assert!(second.download.is_none());
    assert_eq!(first.path, second.path);
}

#[test]
fn FR_IDX_3_1_older_server_gets_the_latest_of_its_own_format() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let (s4, s5) = (storage_of(&mem, 4), storage_of(&mem, 5));
    let own = publish(&s4, tmp.path(), "a", 1, 3);
    let newer_format = publish(&s5, tmp.path(), "b", 2, 3);
    assert_ne!(own, newer_format);

    let disk = tmp.path().join("disk");
    let got = s4.fetch(&disk, None).unwrap();
    assert_eq!(got.version, own);
    assert!(got.path.starts_with(disk.join("v4")));
    assert_eq!(s4.latest().unwrap().unwrap().0, own);
}

#[test]
fn FR_IDX_3_2_no_index_of_the_format_names_the_format() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    publish(&storage_of(&mem, 5), tmp.path(), "a", 1, 3);
    let s4 = storage_of(&mem, 4);

    let err = s4.fetch(&tmp.path().join("disk"), None).unwrap_err();
    assert!(matches!(err, StoreError::NoVersion { format: 4 }), "{err}");
    assert!(err.to_string().contains("format 4"), "{err}");
}

#[test]
fn FR_IDX_5_2_chosen_version_that_is_not_stored_is_never_replaced_by_the_latest() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let s = storage_of(&mem, 4);
    let oldest = publish(&s, tmp.path(), "a", 1, 3);
    publish(&s, tmp.path(), "b", 2, 3);
    let disk = tmp.path().join("disk");

    let missing = "20261221T000000Z-deadbeef";
    let err = s.fetch(&disk, Some(missing)).unwrap_err();
    assert!(matches!(err, StoreError::Missing { .. }), "{err}");
    assert!(err.to_string().contains(missing), "{err}");
    let err = s.fetch(&disk, Some("latest")).unwrap_err();
    assert!(matches!(err, StoreError::Missing { .. }), "{err}");

    // A stored one is served, even when it is not the latest.
    let got = s.fetch(&disk, Some(&oldest)).unwrap();
    assert_eq!(got.version, oldest);
}

#[test]
fn FR_IDX_6_1_fourth_version_removes_the_oldest_only() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let s = storage_of(&mem, 4);
    let v: Vec<String> = ["a", "b", "c", "d"]
        .iter()
        .zip(1..)
        .map(|(tag, minute)| publish(&s, tmp.path(), tag, minute, 3))
        .collect();

    let (json, wpi) = versions(&s);
    assert_eq!(json, v[1..].to_vec());
    assert_eq!(wpi, v[1..].to_vec());
}

#[test]
fn FR_IDX_6_1_chosen_version_that_is_not_stored_removes_nothing_and_warns() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let s = storage_of(&mem, 4);
    let mut all: Vec<String> = [("a", 1), ("b", 2), ("c", 3)]
        .iter()
        .map(|&(tag, minute)| publish(&s, tmp.path(), tag, minute, 3))
        .collect();

    // Keep one, but the chosen name is not stored: nothing is removed.
    let missing = "20261221T000000Z-deadbeef";
    let file = sample(tmp.path(), "d");
    let done = s
        .publish_at(&file, "settings-1", 1, Some(missing), at(4))
        .unwrap();
    all.push(done.version.clone());
    assert_eq!(versions(&s), (all.clone(), all));
    assert!(
        done.warnings
            .iter()
            .any(|w| w.contains(missing) && w.contains("nothing was cleaned up")),
        "{:?}",
        done.warnings
    );
}

#[test]
fn FR_IDX_6_2_clean_up_leaves_another_format_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let (s3, s4) = (storage_of(&mem, 3), storage_of(&mem, 4));
    for (tag, minute) in [("a", 1), ("b", 2), ("c", 3)] {
        publish(&s3, tmp.path(), tag, minute, 3);
    }
    let before = versions(&s3);
    assert_eq!(before.0.len(), 3);

    // Format 4 publishes four times and keeps only one.
    for (tag, minute) in [("d", 4), ("e", 5), ("f", 6), ("g", 7)] {
        publish(&s4, tmp.path(), tag, minute, 1);
    }
    assert_eq!(versions(&s4).0.len(), 1);
    assert_eq!(versions(&s3), before);
}

#[test]
fn address_with_a_password_is_refused_and_never_shown() {
    for text in [
        "s3://alice:hunter2@bucket/prefix",
        "s3://bucket/prefix?secret=hunter2",
        "s3://bucket/prefix#hunter2",
        "s3://bucket:hunter2/prefix",
    ] {
        let err = Address::parse(text).unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(matches!(err, StoreError::Address));
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(!shown.contains("alice"), "{shown}");
    }
    for text in [
        "http://bucket/prefix",
        "s3://bucket",
        "s3:///prefix",
        "s3://bucket//",
    ] {
        assert!(
            matches!(Address::parse(text), Err(StoreError::Address)),
            "{text}"
        );
    }
    assert!(Address::parse("  ").unwrap().is_none());
    let a = Address::parse("s3://bucket/some/prefix/").unwrap().unwrap();
    assert_eq!((a.bucket(), a.prefix()), ("bucket", "some/prefix"));
}

#[test]
fn clean_up_keeps_the_chosen_version_and_the_file_of_a_running_upload() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let s = storage_of(&mem, 4);
    let oldest = publish(&s, tmp.path(), "a", 1, 3);
    let middle = publish(&s, tmp.path(), "b", 2, 3);
    // An upload of another run: an index file without an info file, newer than
    // the oldest kept version. A leftover older than every kept version.
    let running = "20261221T110330Z-aaaaaaaa";
    let leftover = "20261221T110000Z-bbbbbbbb";
    for v in [running, leftover] {
        s.rt.block_on(mem.put(&s.object(v, "wpi"), PutPayload::from(vec![1u8; 10])))
            .unwrap();
    }

    // Keep one, but the operator chose the oldest.
    let file = sample(tmp.path(), "c");
    let done = s
        .publish_at(&file, "settings-1", 1, Some(&oldest), at(4))
        .unwrap();
    assert!(done.warnings.is_empty(), "{:?}", done.warnings);

    let (json, wpi) = versions(&s);
    assert_eq!(json, vec![oldest.clone(), done.version.clone()]);
    assert!(!json.contains(&middle));
    assert!(wpi.contains(&oldest) && wpi.contains(&done.version));
    assert!(wpi.contains(&running.to_string()), "running upload kept");
    assert!(
        !wpi.contains(&leftover.to_string()),
        "older leftover removed"
    );
}

fn expect_damaged(s: &Storage, version: &str, reason: &str) {
    match s.latest_checked().unwrap() {
        Latest::Damaged {
            version: v,
            reason: r,
        } => {
            assert_eq!(v, version);
            assert!(r.contains(reason), "{r}");
        }
        other => panic!("not damaged: {other:?}"),
    }
}

fn expect_usable(s: &Storage, version: &str) {
    match s.latest_checked().unwrap() {
        Latest::Usable(v, _) => assert_eq!(v, version),
        other => panic!("not usable: {other:?}"),
    }
}

#[test]
fn FR_IDX_1_damaged_latest_version_is_not_usable_and_a_new_publish_is_served() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = mem();
    let s = storage_of(&mem, 4);
    let disk = tmp.path().join("disk");
    assert!(matches!(s.latest_checked().unwrap(), Latest::None));

    // Damage 1: the info file does not parse.
    let v1 = publish(&s, tmp.path(), "a", 1, 3);
    expect_usable(&s, &v1);
    s.rt.block_on(mem.put(
        &s.object(&v1, "json"),
        PutPayload::from(b"not json".to_vec()),
    ))
    .unwrap();
    expect_damaged(&s, &v1, "info file");
    let v2 = publish(&s, tmp.path(), "b", 2, 3);
    expect_usable(&s, &v2);
    assert_eq!(s.latest().unwrap().unwrap().0, v2);
    assert_eq!(s.fetch(&disk, None).unwrap().version, v2);

    // Damage 2: the index file is missing.
    s.rt.block_on(mem.delete(&s.object(&v2, "wpi"))).unwrap();
    expect_damaged(&s, &v2, "missing");
    let v3 = publish(&s, tmp.path(), "c", 3, 3);
    expect_usable(&s, &v3);
    assert_eq!(s.fetch(&disk, None).unwrap().version, v3);

    // Damage 3: the index file has another size.
    let object = s.object(&v3, "wpi");
    let original =
        s.rt.block_on(async { mem.get(&object).await.unwrap().bytes().await.unwrap() });
    let short = original.slice(..original.len() - 10);
    s.rt.block_on(mem.put(&object, PutPayload::from(short)))
        .unwrap();
    expect_damaged(&s, &v3, "bytes");
    let v4 = publish(&s, tmp.path(), "d", 4, 3);
    expect_usable(&s, &v4);
    let got = s.fetch(&disk, None).unwrap();
    assert_eq!(got.version, v4);
    assert!(got.path.exists());
}

/// A server that answers every request with 403 and an S3 error body that
/// holds a key ID and a token.
fn secret_server() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            let body = "<Error><Code>AccessDenied</Code><Message>no</Message>\
                <AWSAccessKeyId>AKIAIOSFODNN7EXAMPLE</AWSAccessKeyId>\
                <SessionToken>tok-SECRET-9f8e7d</SessionToken></Error>";
            let reply = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    port
}

#[test]
fn NFR_IDX_1_error_text_holds_no_url_password_key_id_or_token() {
    // A real answer of 403 with a body that names a key ID and a token.
    let port = secret_server();
    let s3 = Arc::new(
        AmazonS3Builder::new()
            .with_endpoint(format!("http://127.0.0.1:{port}"))
            .with_allow_http(true)
            .with_region("us-east-1")
            .with_bucket_name("bucket")
            .with_access_key_id("AKIDEXAMPLE")
            .with_secret_access_key("example-secret")
            .build()
            .unwrap(),
    );
    let s = Storage::with_store(s3.clone(), "index", 4, 64).unwrap();
    let raw =
        s.rt.block_on(async { s3.list(Some(&s.folder())).try_collect::<Vec<_>>().await })
            .unwrap_err()
            .to_string();
    assert!(
        raw.contains("AKIAIOSFODNN7EXAMPLE") && raw.contains("tok-SECRET-9f8e7d"),
        "the library's text is the leak this test is about: {raw}"
    );

    let err = s.latest().unwrap_err();
    let shown = format!("{err} {err:?}");
    assert!(matches!(err, StoreError::Storage(_)), "{shown}");
    assert!(shown.contains("list the versions"), "{shown}");
    assert!(shown.contains("access denied"), "{shown}");
    assert!(shown.contains("403"), "{shown}");
    assert!(shown.contains("AccessDenied"), "{shown}");
    for secret in ["AKIA", "tok-SECRET", "127.0.0.1", "http", "bucket"] {
        assert!(!shown.contains(secret), "{secret} in: {shown}");
    }

    // A text with a URL that holds a password, from a source that is no HTTP error.
    let leaky = object_store::Error::Generic {
        store: "S3",
        source: "GET https://alice:hunter2@storage.example/bucket?X-Amz-Signature=abc failed"
            .into(),
    };
    assert!(leaky.to_string().contains("hunter2"));
    let text = describe(Op::Download, &leaky);
    assert_eq!(text, "download the index file: no answer");

    // The code is printed only when it is plain letters and digits.
    assert_eq!(
        code_of("<Error><Code>SlowDown</Code></Error>").as_deref(),
        Some("SlowDown")
    );
    assert_eq!(code_of("<Code>Bad Code: AKIA</Code>"), None);
    assert_eq!(code_of("<Code></Code>"), None);
    assert_eq!(code_of(&format!("<Code>{}</Code>", "a".repeat(65))), None);
    assert!(code_of(&format!("<Code>{}</Code>", "a".repeat(64))).is_some());

    // A connection problem: the kind of the I/O error, or a timeout.
    let refused = Facts {
        io: Some(std::io::ErrorKind::ConnectionRefused),
        ..Facts::default()
    };
    assert_eq!(
        refused.text(Op::List),
        "list the versions: no answer (connection error ConnectionRefused)"
    );
    let slow = Facts {
        timeout: true,
        ..Facts::default()
    };
    assert_eq!(
        slow.text(Op::Upload),
        "upload the index file: no answer (timeout)"
    );
}

#[test]
fn NFR_IDX_1_endpoint_with_a_user_name_is_refused_and_not_shown() {
    let var = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
    for name in ["AWS_ENDPOINT_URL", "AWS_ENDPOINT", "AWS_ENDPOINT_URL_S3"] {
        let err = check_endpoint([var(name, "https://alice:hunter2@storage.example")]).unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(matches!(err, StoreError::Endpoint), "{shown}");
        assert!(
            !shown.contains("hunter2") && !shown.contains("alice"),
            "{shown}"
        );
        assert!(!shown.contains("storage.example"), "{shown}");
    }
    // Clean endpoints, and an `@` in a variable that is no endpoint, pass.
    check_endpoint([
        var("AWS_ENDPOINT_URL", "http://127.0.0.1:8333"),
        var("AWS_ALLOW_HTTP", "true"),
        var("AWS_SECRET_ACCESS_KEY", "a@b"),
        var("PATH", "x@y"),
    ])
    .unwrap();
    check_endpoint([var("AWS_ENDPOINT_URL", "https://storage.example")]).unwrap();
}

#[test]
fn http_endpoint_needs_aws_allow_http_and_the_text_names_it() {
    let var = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
    for name in ["AWS_ENDPOINT_URL", "AWS_ENDPOINT", "AWS_ENDPOINT_URL_S3"] {
        let err = check_endpoint([var(name, "http://127.0.0.1:8333")]).unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(matches!(err, StoreError::EndpointHttp), "{shown}");
        assert!(shown.contains("AWS_ALLOW_HTTP=true"), "{shown}");
        assert!(!shown.contains("127.0.0.1"), "{shown}");
        // Allowed with every value the library reads as true.
        for yes in ["true", "TRUE", "1", "on", "yes", "y"] {
            check_endpoint([
                var(name, "http://127.0.0.1:8333"),
                var("AWS_ALLOW_HTTP", yes),
            ])
            .unwrap();
        }
        for no in ["false", "0", "off", "no", "n", "", "maybe"] {
            let err = check_endpoint([
                var(name, "http://127.0.0.1:8333"),
                var("AWS_ALLOW_HTTP", no),
            ])
            .unwrap_err();
            assert!(matches!(err, StoreError::EndpointHttp), "{no}");
        }
    }
    // The endpoint the library uses is the S3 one.
    check_endpoint([
        var("AWS_ENDPOINT_URL", "http://127.0.0.1:8333"),
        var("AWS_ENDPOINT_URL_S3", "https://storage.example"),
    ])
    .unwrap();
}

#[test]
fn http_failure_without_status_or_io_kind_gives_a_fixed_word() {
    use object_store::client::HttpErrorKind;
    let facts = Facts {
        http: Some(HttpErrorKind::Connect),
        ..Facts::default()
    };
    assert_eq!(
        facts.text(Op::List),
        "list the versions: no answer (request error: connect)"
    );
    // A status or an I/O kind is shown instead.
    let with_status = Facts {
        status: Some(500),
        http: Some(HttpErrorKind::Request),
        ..Facts::default()
    };
    assert_eq!(
        with_status.text(Op::List),
        "list the versions: no answer (HTTP status 500)"
    );
}
