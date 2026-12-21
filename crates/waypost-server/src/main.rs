//! waypost-server: HTTP API over a memory-mapped waypost index.

// Handlers return a ready 4xx/5xx `Response` as their error.
#![allow(clippy::result_large_err)]

mod compat;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use waypost_core::format::{FormatError, LandmarkMeta};
use waypost_core::geo::Point;
use waypost_core::lookup::{
    self, Answer, DEFAULT_BEARING_TOL_DEG, Heading, Index, MAX_RADIUS_M, Snapped,
};
use waypost_store::{Address, Fetched, Storage, StoreError};

/// Most points one batch request may carry.
pub const MAX_BATCH: usize = 10_000;
/// Batches up to this size run on the request thread; larger ones in parallel.
const PARALLEL_FROM: usize = 256;
/// After SIGTERM the server keeps answering this long before it stops
/// accepting. Clients on reused connections get `Connection: close` and open
/// a new one, and a load balancer sees `/readyz` fail and stops sending.
const DRAIN: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(version, about = "Serves reverse geocoding over a waypost index")]
struct Args {
    /// Index file built by waypost-builder.
    #[arg(long, env = "WAYPOST_INDEX")]
    index: std::path::PathBuf,
    /// Listen address.
    #[arg(long, env = "WAYPOST_LISTEN", default_value = "0.0.0.0:8080")]
    listen: String,
    /// Get the index from S3-compatible storage, s3://bucket/prefix. The
    /// download goes beside --index. Credentials come from the AWS_*
    /// environment variables. Empty: serve the local file.
    #[arg(
        long,
        env = "WAYPOST_STORAGE",
        value_name = "ADDRESS",
        hide_env_values = true
    )]
    storage: Option<String>,
    /// Serve this stored version instead of the latest.
    #[arg(
        long,
        env = "WAYPOST_INDEX_VERSION",
        value_name = "VERSION",
        hide_env_values = true
    )]
    index_version: Option<String>,
}

#[derive(Default)]
pub struct Metrics {
    reverse: AtomicU64,
    batch: AtomicU64,
    snap: AtomicU64,
    snap_batch: AtomicU64,
    batch_points: AtomicU64,
    bad_requests: AtomicU64,
    /// Reverse lookup latency histogram, bucket upper bounds in microseconds.
    reverse_buckets: [AtomicU64; BUCKETS_US.len()],
    reverse_us_sum: AtomicU64,
    reverse_count: AtomicU64,
    /// Snap lookup latency histogram, bucket upper bounds in microseconds.
    snap_buckets: [AtomicU64; BUCKETS_US.len()],
    snap_us_sum: AtomicU64,
    snap_count: AtomicU64,
}

const BUCKETS_US: [u64; 8] = [5, 10, 25, 50, 100, 250, 1000, u64::MAX];

/// Which handler a latency sample belongs to.
#[derive(Clone, Copy)]
enum OpKind {
    Reverse,
    Snap,
}

impl Metrics {
    fn observe(&self, kind: OpKind, us: u64) {
        let i = BUCKETS_US
            .iter()
            .position(|&b| us <= b)
            .unwrap_or(BUCKETS_US.len() - 1);
        let (buckets, sum, count) = match kind {
            OpKind::Reverse => (
                &self.reverse_buckets,
                &self.reverse_us_sum,
                &self.reverse_count,
            ),
            OpKind::Snap => (&self.snap_buckets, &self.snap_us_sum, &self.snap_count),
        };
        buckets[i].fetch_add(1, Ordering::Relaxed);
        sum.fetch_add(us, Ordering::Relaxed);
        count.fetch_add(1, Ordering::Relaxed);
    }
}

pub struct AppState {
    /// Version of the index when it came from the storage. Set before `index`.
    pub index_version: OnceLock<String>,
    pub index: OnceLock<Index>,
    pub metrics: Metrics,
    /// Set on SIGTERM: every answer then closes its connection, and
    /// `/readyz` fails.
    pub draining: AtomicBool,
}

type St = State<Arc<AppState>>;

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

fn not_ready() -> Response {
    error(StatusCode::SERVICE_UNAVAILABLE, "index is loading")
}

/// Counts a rejected request and answers 400 with a JSON error body.
fn bad(st: &AppState, msg: impl Into<String>) -> Response {
    st.metrics.bad_requests.fetch_add(1, Ordering::Relaxed);
    error(StatusCode::BAD_REQUEST, msg)
}

/// The query parameters, or a JSON 400 when the query string does not parse.
fn query<P>(st: &AppState, q: Result<Query<P>, QueryRejection>) -> Result<P, Response> {
    q.map(|Query(p)| p).map_err(|e| bad(st, e.body_text()))
}

/// The JSON body, or a JSON 400 when it does not parse.
fn body<B>(st: &AppState, b: Result<Json<B>, JsonRejection>) -> Result<B, Response> {
    b.map(|Json(b)| b).map_err(|e| bad(st, e.body_text()))
}

/// The loaded index, or 503 while it loads.
fn index(st: &AppState) -> Result<&Index, Response> {
    st.index.get().ok_or_else(not_ready)
}

pub const BAD_COORDS: &str = "lat must be in [-90, 90] and lon in [-180, 180]";
const BAD_BEARING: &str = "bearing must be in [0, 360)";
const BAD_RADIUS: &str = "radius must be in (0, 1000] metres";
const NO_ROAD: &str = "no road within radius";

fn point(lat: Option<f64>, lon: Option<f64>) -> Result<Point, String> {
    let (Some(lat), Some(lon)) = (lat, lon) else {
        return Err("lat and lon are required".into());
    };
    Point::from_deg(lat, lon).ok_or_else(|| BAD_COORDS.into())
}

fn radius(r: Option<f64>) -> Result<f64, String> {
    match r {
        None => Ok(lookup::DEFAULT_RADIUS_M),
        Some(r) if r.is_finite() && r > 0.0 && r <= MAX_RADIUS_M => Ok(r),
        Some(_) => Err(BAD_RADIUS.into()),
    }
}

/// Language index for the first code of a `,`-separated list that the index
/// knows, so `lang=de,fr` works when only one of them was built in.
fn lang(idx: &Index, code: Option<&str>) -> Result<Option<u32>, String> {
    match code {
        None | Some("") => Ok(None),
        Some(c) => c
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .find_map(|p| idx.lang_index(p))
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "lang {c} is not in this index; available: {:?}",
                    idx.meta().settings.langs
                )
            }),
    }
}

fn house_match(v: Option<&str>) -> Result<lookup::HouseMatch, String> {
    match v {
        None | Some("") => Ok(lookup::HouseMatch::default()),
        Some(v) => lookup::HouseMatch::parse(v)
            .ok_or_else(|| format!("house must be exact or nearest, not {v}")),
    }
}

fn street_rule(v: Option<&str>) -> Result<lookup::StreetRule, String> {
    match v {
        None | Some("") => Ok(lookup::StreetRule::default()),
        Some(v) => lookup::StreetRule::parse(v)
            .ok_or_else(|| format!("street must be hybrid or road, not {v}")),
    }
}

/// The landmark classes of a `landmark` parameter, one bit per class of the
/// index. `all` also fits an index without landmarks: its answers have none.
fn landmarks(known: Option<&LandmarkMeta>, v: Option<&str>) -> Result<u64, String> {
    let v = match v {
        None => return Ok(0),
        Some("all") => return Ok(u64::MAX),
        Some(v) => v,
    };
    let classes = known.map_or(&[][..], |k| &k.classes);
    let mut asked = 0;
    for name in v.split(',').map(str::trim) {
        // A name can stand for several classes with different distances.
        let of_name = (0..classes.len()).filter(|&i| classes[i].name == name);
        let bits = of_name.fold(0, |bits, i| bits | (1 << i));
        if bits == 0 {
            let mut names: Vec<&str> = classes.iter().map(|c| c.name.as_str()).collect();
            names.sort_unstable();
            names.dedup();
            return Err(format!(
                "landmark must be all or classes of this index, not {name:?}; available: {names:?}"
            ));
        }
        asked |= bits;
    }
    Ok(asked)
}

/// `roads=vehicle` (default) skips pedestrian ways; `roads=all` keeps them.
fn vehicle_only(v: Option<&str>) -> Result<bool, String> {
    match v {
        None | Some("vehicle") => Ok(true),
        Some("all") => Ok(false),
        Some(o) => Err(format!("roads must be vehicle or all, not {o}")),
    }
}

fn bearing_tol(t: Option<f64>) -> Result<f64, String> {
    match t {
        None => Ok(DEFAULT_BEARING_TOL_DEG),
        Some(t) if t > 0.0 && t <= 180.0 => Ok(t),
        Some(_) => Err("bearing_tol must be in (0, 180] degrees".into()),
    }
}

fn heading(bearing: Option<f64>, tol_deg: f64) -> Result<Option<Heading>, &'static str> {
    match bearing {
        None => Ok(None),
        Some(b) if (0.0..360.0).contains(&b) => Ok(Some(Heading {
            bearing_deg: b,
            tol_deg,
        })),
        Some(_) => Err(BAD_BEARING),
    }
}

fn batch_size(n: usize) -> Result<(), String> {
    if n > MAX_BATCH {
        return Err(format!("at most {MAX_BATCH} points per batch"));
    }
    Ok(())
}

/// Runs one lookup or snap and records its latency.
fn timed<T>(m: &Metrics, kind: OpKind, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    m.observe(kind, t.elapsed().as_micros() as u64);
    r
}

#[derive(Deserialize)]
pub struct ReverseParams {
    lat: Option<f64>,
    lon: Option<f64>,
    radius: Option<f64>,
    lang: Option<String>,
    #[serde(default)]
    admin_only: bool,
    street: Option<String>,
    house: Option<String>,
    landmark: Option<String>,
}

#[derive(Deserialize)]
pub struct SnapParams {
    lat: Option<f64>,
    lon: Option<f64>,
    radius: Option<f64>,
    lang: Option<String>,
    roads: Option<String>,
    bearing: Option<f64>,
    bearing_tol: Option<f64>,
}

#[derive(Deserialize)]
pub struct BatchPoint {
    lat: f64,
    lon: f64,
    #[serde(default)]
    id: Option<serde_json::Value>,
    /// Snap batches only: the vehicle heading at this point.
    #[serde(default)]
    bearing: Option<f64>,
    /// Search radius for this point, metres. Overrides the batch radius.
    #[serde(default)]
    radius: Option<f64>,
}

#[derive(Deserialize)]
pub struct BatchRequest {
    points: Vec<BatchPoint>,
    radius: Option<f64>,
    lang: Option<String>,
    #[serde(default)]
    admin_only: bool,
    street: Option<String>,
    house: Option<String>,
    landmark: Option<String>,
}

#[derive(Deserialize)]
pub struct SnapBatchRequest {
    points: Vec<BatchPoint>,
    radius: Option<f64>,
    lang: Option<String>,
    roads: Option<String>,
    bearing_tol: Option<f64>,
}

/// One kind of per-point work in a batch.
trait BatchOp: Send + Sync + 'static {
    type Out<'a>: Serialize + Send;
    fn kind(&self) -> OpKind;
    fn run<'a>(
        &self,
        idx: &'a Index,
        pt: Point,
        bearing: Option<f64>,
        radius: Option<f64>,
    ) -> Result<Self::Out<'a>, &'static str>;
}

/// A reverse lookup; `pt` is replaced per point.
struct ReverseOp(lookup::Query);

impl BatchOp for ReverseOp {
    type Out<'a> = Answer<'a>;

    fn kind(&self) -> OpKind {
        OpKind::Reverse
    }

    fn run<'a>(
        &self,
        idx: &'a Index,
        pt: Point,
        _: Option<f64>,
        radius: Option<f64>,
    ) -> Result<Answer<'a>, &'static str> {
        let q = lookup::Query {
            pt,
            radius_m: radius.unwrap_or(self.0.radius_m),
            ..self.0
        };
        Ok(idx.lookup(&q))
    }
}

struct SnapOp {
    radius_m: f64,
    lang: Option<u32>,
    vehicle: bool,
    bearing_tol: f64,
}

impl BatchOp for SnapOp {
    type Out<'a> = Snapped<'a>;

    fn kind(&self) -> OpKind {
        OpKind::Snap
    }

    fn run<'a>(
        &self,
        idx: &'a Index,
        pt: Point,
        bearing: Option<f64>,
        radius: Option<f64>,
    ) -> Result<Snapped<'a>, &'static str> {
        let h = heading(bearing, self.bearing_tol)?;
        idx.snap(
            pt,
            radius.unwrap_or(self.radius_m),
            self.lang,
            self.vehicle,
            h,
        )
        .ok_or(NO_ROAD)
    }
}

#[derive(Serialize)]
struct BatchItem<'a, T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a serde_json::Value>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    out: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

#[derive(Serialize)]
struct BatchResponse<T> {
    results: Vec<T>,
}

/// Checks one batch point, then runs `run` on it. The result is flat on
/// purpose: one `Result` per point, so each item serializes as the answer
/// body or as `{"error": ...}`, never as `{"Ok": ...}` / `{"Err": ...}`.
fn batch_one<T>(
    p: &BatchPoint,
    run: impl FnOnce(Point, &BatchPoint) -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    let pt = Point::from_deg(p.lat, p.lon).ok_or(BAD_COORDS)?;
    if p.radius
        .is_some_and(|r| !(r.is_finite() && r > 0.0 && r <= MAX_RADIUS_M))
    {
        return Err(BAD_RADIUS);
    }
    run(pt, p)
}

/// Pairs each point's id with its result, in input order.
fn batch_items<'a, T>(
    points: &'a [BatchPoint],
    outs: Vec<Result<T, &'static str>>,
) -> Vec<BatchItem<'a, T>> {
    points
        .iter()
        .zip(outs)
        .map(|(p, r)| {
            let (out, error) = match r {
                Ok(o) => (Some(o), None),
                Err(e) => (None, Some(e)),
            };
            BatchItem {
                id: p.id.as_ref(),
                out,
                error,
            }
        })
        .collect()
}

/// Runs a batch on the blocking pool, so a 10k batch never stalls the async
/// workers that serve single lookups. Large batches run in parallel.
async fn run_batch<O: BatchOp>(st: Arc<AppState>, points: Vec<BatchPoint>, op: O) -> Response {
    st.metrics
        .batch_points
        .fetch_add(points.len() as u64, Ordering::Relaxed);
    let run = move || -> Response {
        let Some(idx) = st.index.get() else {
            return not_ready();
        };
        let run_one = |pt, p: &BatchPoint| {
            timed(&st.metrics, op.kind(), || {
                op.run(idx, pt, p.bearing, p.radius)
            })
        };
        let one = |p: &BatchPoint| batch_one(p, run_one);
        let outs: Vec<_> = if points.len() >= PARALLEL_FROM {
            points.par_iter().map(one).collect()
        } else {
            points.iter().map(one).collect()
        };
        Json(BatchResponse {
            results: batch_items(&points, outs),
        })
        .into_response()
    };
    tokio::task::spawn_blocking(run)
        .await
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "batch failed"))
}

async fn reverse(State(st): St, q: Result<Query<ReverseParams>, QueryRejection>) -> Response {
    st.metrics.reverse.fetch_add(1, Ordering::Relaxed);
    let run = || -> Result<Response, Response> {
        let p = query(&st, q)?;
        let bad = |e: String| bad(&st, e);
        // Everything that needs no index is checked before the ready check.
        let pt = point(p.lat, p.lon).map_err(bad)?;
        let radius_m = radius(p.radius).map_err(bad)?;
        let rule = street_rule(p.street.as_deref()).map_err(bad)?;
        let house = house_match(p.house.as_deref()).map_err(bad)?;
        let idx = index(&st)?;
        let q = lookup::Query {
            pt,
            radius_m,
            lang: lang(idx, p.lang.as_deref()).map_err(bad)?,
            admin_only: p.admin_only,
            street_rule: rule,
            house_match: house,
            landmarks: landmarks(idx.meta().landmarks.as_ref(), p.landmark.as_deref())
                .map_err(bad)?,
        };
        Ok(Json(timed(&st.metrics, OpKind::Reverse, || idx.lookup(&q))).into_response())
    };
    run().unwrap_or_else(|e| e)
}

async fn batch(State(st): St, b: Result<Json<BatchRequest>, JsonRejection>) -> Response {
    st.metrics.batch.fetch_add(1, Ordering::Relaxed);
    let parse = || -> Result<(Vec<BatchPoint>, ReverseOp), Response> {
        let req = body(&st, b)?;
        let bad = |e: String| bad(&st, e);
        // Everything that needs no index is checked before the ready check.
        batch_size(req.points.len()).map_err(bad)?;
        let radius_m = radius(req.radius).map_err(bad)?;
        let rule = street_rule(req.street.as_deref()).map_err(bad)?;
        let house = house_match(req.house.as_deref()).map_err(bad)?;
        let idx = index(&st)?;
        let q = lookup::Query {
            pt: Point { lat: 0, lon: 0 },
            radius_m,
            lang: lang(idx, req.lang.as_deref()).map_err(bad)?,
            admin_only: req.admin_only,
            street_rule: rule,
            house_match: house,
            landmarks: landmarks(idx.meta().landmarks.as_ref(), req.landmark.as_deref())
                .map_err(bad)?,
        };
        Ok((req.points, ReverseOp(q)))
    };
    match parse() {
        Ok((points, op)) => run_batch(st, points, op).await,
        Err(r) => r,
    }
}

async fn snap(State(st): St, q: Result<Query<SnapParams>, QueryRejection>) -> Response {
    st.metrics.snap.fetch_add(1, Ordering::Relaxed);
    let run = || -> Result<Response, Response> {
        let p = query(&st, q)?;
        let bad = |e: String| bad(&st, e);
        // Everything that needs no index is checked before the ready check.
        let pt = point(p.lat, p.lon).map_err(bad)?;
        let tol = bearing_tol(p.bearing_tol).map_err(bad)?;
        heading(p.bearing, tol).map_err(|e| bad(e.into()))?;
        let radius_m = radius(p.radius).map_err(bad)?;
        let vehicle = vehicle_only(p.roads.as_deref()).map_err(bad)?;
        let idx = index(&st)?;
        let op = SnapOp {
            radius_m,
            lang: lang(idx, p.lang.as_deref()).map_err(bad)?,
            vehicle,
            bearing_tol: tol,
        };
        Ok(
            match timed(&st.metrics, OpKind::Snap, || {
                op.run(idx, pt, p.bearing, None)
            }) {
                Ok(s) => Json(s).into_response(),
                Err(e) => error(StatusCode::NOT_FOUND, e),
            },
        )
    };
    run().unwrap_or_else(|e| e)
}

async fn snap_batch(State(st): St, b: Result<Json<SnapBatchRequest>, JsonRejection>) -> Response {
    st.metrics.snap_batch.fetch_add(1, Ordering::Relaxed);
    let parse = || -> Result<(Vec<BatchPoint>, SnapOp), Response> {
        let req = body(&st, b)?;
        let bad = |e: String| bad(&st, e);
        // Everything that needs no index is checked before the ready check.
        batch_size(req.points.len()).map_err(bad)?;
        let radius_m = radius(req.radius).map_err(bad)?;
        let vehicle = vehicle_only(req.roads.as_deref()).map_err(bad)?;
        let tol = bearing_tol(req.bearing_tol).map_err(bad)?;
        let idx = index(&st)?;
        let op = SnapOp {
            radius_m,
            lang: lang(idx, req.lang.as_deref()).map_err(bad)?,
            vehicle,
            bearing_tol: tol,
        };
        Ok((req.points, op))
    };
    match parse() {
        Ok((points, op)) => run_batch(st, points, op).await,
        Err(r) => r,
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(st): St) -> Response {
    readiness(
        st.index.get().is_some(),
        st.draining.load(Ordering::Acquire),
    )
}

/// 200 only for a loaded index on a server that is not shutting down.
fn readiness(loaded: bool, draining: bool) -> Response {
    if draining {
        error(StatusCode::SERVICE_UNAVAILABLE, "shutting down")
    } else if loaded {
        "ready".into_response()
    } else {
        not_ready()
    }
}

/// Adds `Connection: close` to every answer once the server is draining.
/// The flag is read after the handler ran: a request that was being answered
/// when the signal came must not leave its connection open.
async fn close_when_draining(State(st): St, req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    if st.draining.load(Ordering::Acquire) {
        res.headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    res
}

/// The body of `/v1/info`: the index metadata, in its own field order, then
/// `index_version` when the index came from the storage.
#[derive(Serialize)]
struct InfoBody<'a> {
    #[serde(flatten)]
    meta: &'a waypost_core::format::Meta,
    #[serde(skip_serializing_if = "Option::is_none")]
    index_version: Option<&'a str>,
}

async fn info(State(st): St) -> Response {
    match st.index.get() {
        Some(idx) => Json(InfoBody {
            meta: idx.meta(),
            index_version: st.index_version.get().map(String::as_str),
        })
        .into_response(),
        None => not_ready(),
    }
}

/// Writes one Prometheus histogram in seconds, from microseconds.
fn write_histogram(
    s: &mut String,
    name: &str,
    help: &str,
    buckets: &[AtomicU64],
    sum_us: &AtomicU64,
    count: &AtomicU64,
) {
    use std::fmt::Write;
    let _ = writeln!(s, "# HELP {name} {help}\n# TYPE {name} histogram");
    let mut cum = 0;
    for (i, b) in BUCKETS_US.iter().enumerate() {
        cum += buckets[i].load(Ordering::Relaxed);
        let le = if *b == u64::MAX {
            "+Inf".to_string()
        } else {
            format!("{}", *b as f64 / 1e6)
        };
        let _ = writeln!(s, "{name}_bucket{{le=\"{le}\"}} {cum}");
    }
    let _ = writeln!(
        s,
        "{name}_sum {}",
        sum_us.load(Ordering::Relaxed) as f64 / 1e6
    );
    let _ = writeln!(s, "{name}_count {}", count.load(Ordering::Relaxed));
}

async fn metrics(State(st): St) -> Response {
    use std::fmt::Write;
    let m = &st.metrics;
    let mut s = String::new();
    let c = |s: &mut String, name: &str, help: &str, v: u64| {
        let _ = writeln!(s, "# HELP {name} {help}\n# TYPE {name} counter\n{name} {v}");
    };
    c(
        &mut s,
        "waypost_reverse_requests_total",
        "GET /v1/reverse requests.",
        m.reverse.load(Ordering::Relaxed),
    );
    c(
        &mut s,
        "waypost_batch_requests_total",
        "POST /v1/reverse/batch requests.",
        m.batch.load(Ordering::Relaxed),
    );
    c(
        &mut s,
        "waypost_snap_requests_total",
        "GET /v1/snap requests.",
        m.snap.load(Ordering::Relaxed),
    );
    c(
        &mut s,
        "waypost_snap_batch_requests_total",
        "POST /v1/snap/batch requests.",
        m.snap_batch.load(Ordering::Relaxed),
    );
    c(
        &mut s,
        "waypost_batch_points_total",
        "Points received in batches.",
        m.batch_points.load(Ordering::Relaxed),
    );
    c(
        &mut s,
        "waypost_bad_requests_total",
        "Requests rejected with 400.",
        m.bad_requests.load(Ordering::Relaxed),
    );
    write_histogram(
        &mut s,
        "waypost_reverse_seconds",
        "Reverse lookup latency.",
        &m.reverse_buckets,
        &m.reverse_us_sum,
        &m.reverse_count,
    );
    write_histogram(
        &mut s,
        "waypost_snap_seconds",
        "Snap lookup latency.",
        &m.snap_buckets,
        &m.snap_us_sum,
        &m.snap_count,
    );
    let _ = writeln!(
        s,
        "# HELP waypost_ready 1 when the index is loaded.\n# TYPE waypost_ready gauge\nwaypost_ready {}",
        st.index.get().is_some() as u8
    );
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], s).into_response()
}

pub fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/reverse", get(reverse))
        .route("/v1/reverse/batch", post(batch))
        .route("/reverse", get(compat::reverse))
        .route("/snap", get(compat::snap))
        .route("/v1/snap", get(snap))
        .route("/v1/snap/batch", post(snap_batch))
        .route("/v1/info", get(info))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        // 10k points of about 60 bytes each fit well within 2 MB.
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        // Outermost: it sees the answer of every route and of the layers.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            close_when_draining,
        ))
        .with_state(state)
}

/// Makes the wanted version of the index available on the disk, beside
/// `index_path`, and logs what happened.
fn fetch_index(
    address: &Address,
    index_path: &std::path::Path,
    chosen: Option<&str>,
) -> Result<Fetched, StoreError> {
    let dir = match index_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    let fetched = Storage::open(address)?.fetch(dir, chosen)?;
    let mb = fetched.size as f64 / 1e6;
    match (&fetched.fallback, fetched.download) {
        (Some(reason), _) => eprintln!(
            "warning: storage gives no answer ({reason}), serving version {} from disk",
            fetched.version
        ),
        (None, Some(took)) => eprintln!(
            "index version {}: {mb:.1} MB downloaded in {:.1}s",
            fetched.version,
            took.as_secs_f64()
        ),
        (None, None) => eprintln!(
            "index version {}: {mb:.1} MB already on disk",
            fetched.version
        ),
    }
    Ok(fetched)
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let address = Address::parse(args.storage.as_deref().unwrap_or("")).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let chosen = args
        .index_version
        .clone()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let state = Arc::new(AppState {
        index_version: OnceLock::new(),
        index: OnceLock::new(),
        metrics: Metrics::default(),
        draining: AtomicBool::new(false),
    });

    // A signal while the index is still being downloaded or loaded ends the
    // process at once: the blocking task below cannot be stopped, and the
    // runtime would wait for it. After ready, the graceful shutdown below
    // does the work.
    let early = state.clone();
    tokio::spawn(async move {
        termination().await;
        if early.index.get().is_none() {
            eprintln!("shutting down before the index was ready");
            std::process::exit(0);
        }
    });

    // Load in the background: /healthz answers at once, /readyz after warm-up.
    let st = state.clone();
    let path = args.index.clone();
    tokio::task::spawn_blocking(move || {
        // With a storage the file comes from the download, beside `path`.
        let fetched = address.as_ref().map(|a| {
            fetch_index(a, &path, chosen.as_deref()).unwrap_or_else(|e| {
                eprintln!("cannot get the index: {e}");
                std::process::exit(1);
            })
        });
        let path = fetched.as_ref().map_or(path, |f| f.path.clone());
        let t = Instant::now();
        match Index::open(&path) {
            Ok(idx) => {
                idx.warm();
                let m = idx.meta();
                eprintln!(
                    "index {} loaded in {:.1}s: sources {:?}, data {:?}",
                    path.display(),
                    t.elapsed().as_secs_f64(),
                    m.sources,
                    m.data_date
                );
                if let Some(f) = &fetched {
                    let _ = st.index_version.set(f.version.clone());
                }
                let _ = st.index.set(idx);
                // Ready: the other downloads are not needed any more.
                if let Some(f) = &fetched
                    && let Some(dir) = f.path.parent().and_then(|p| p.parent())
                    && let Err(e) = waypost_store::remove_others(dir, &f.path)
                {
                    eprintln!("could not remove older downloads: {e}");
                }
            }
            Err(e) => {
                eprintln!("cannot open index {}: {e}", path.display());
                // A download whose file itself is bad (format, corrupt) is
                // removed, so the next start downloads it again. Never on an
                // I/O error, and never a file that is served as a fallback.
                let bad_file = !matches!(e, FormatError::Io(_));
                if bad_file && fetched.as_ref().is_some_and(|f| f.fallback.is_none()) {
                    let _ = std::fs::remove_file(&path);
                }
                std::process::exit(1);
            }
        }
    });

    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .unwrap_or_else(|e| {
            eprintln!("cannot listen on {}: {e}", args.listen);
            std::process::exit(1);
        });
    eprintln!("listening on {}", args.listen);
    axum::serve(listener, app(state.clone()))
        .with_graceful_shutdown(shutdown_signal(state))
        .await
        .expect("server failed");
}

/// Resolves on Ctrl+C or SIGTERM, and says so in the log. After SIGTERM with
/// the index ready it first drains: the server keeps answering for `DRAIN`,
/// with `Connection: close` and a failing `/readyz`. Ctrl+C does not wait.
/// (SIGTERM before the index is ready ends the process in `main`.)
async fn shutdown_signal(state: Arc<AppState>) {
    let stop = termination().await;
    eprintln!("shutting down");
    if matches!(stop, Stop::Term) && state.index.get().is_some() {
        state.draining.store(true, Ordering::Release);
        tokio::time::sleep(DRAIN).await;
    }
}

/// What ended the wait in `termination`.
enum Stop {
    CtrlC,
    Term,
}

/// Resolves on Ctrl+C or SIGTERM. The server runs as PID 1 in its container,
/// where SIGTERM (`docker stop`, a Kubernetes rollout) is ignored unless handled.
async fn termination() -> Stop {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => Stop::CtrlC,
        _ = term => Stop::Term,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    use waypost_core::format::LandmarkClass;

    fn router(draining: bool) -> Router {
        app(Arc::new(AppState {
            index_version: OnceLock::new(),
            index: OnceLock::new(),
            metrics: Metrics::default(),
            draining: AtomicBool::new(draining),
        }))
    }

    fn empty() -> Router {
        router(false)
    }

    async fn status(r: Router, req: Request<Body>) -> StatusCode {
        r.oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn not_ready_until_index_loads() {
        let get = |u: &str| Request::get(u).body(Body::empty()).unwrap();
        assert_eq!(status(empty(), get("/healthz")).await, StatusCode::OK);
        assert_eq!(
            status(empty(), get("/readyz")).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status(empty(), get("/v1/reverse?lat=1&lon=1")).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(status(empty(), get("/metrics")).await, StatusCode::OK);
    }

    /// SC_IDX_2: a draining server closes every connection after its answer
    /// and fails `/readyz`; a server that is not draining does neither.
    #[tokio::test]
    async fn sc_idx_2_draining_closes_connections() {
        let get = |u: &str| Request::get(u).body(Body::empty()).unwrap();
        for u in ["/healthz", "/readyz", "/v1/info", "/metrics"] {
            let res = router(true).oneshot(get(u)).await.unwrap();
            assert_eq!(
                res.headers().get(header::CONNECTION),
                Some(&HeaderValue::from_static("close")),
                "draining {u}"
            );
            let res = router(false).oneshot(get(u)).await.unwrap();
            assert!(res.headers().get(header::CONNECTION).is_none(), "{u}");
        }
        // Liveness stays up while draining.
        assert_eq!(status(router(true), get("/healthz")).await, StatusCode::OK);
        assert_eq!(
            status(router(true), get("/readyz")).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // A loaded index cannot be built here: check the rule itself.
        assert_eq!(readiness(true, false).status(), StatusCode::OK);
        assert_eq!(
            readiness(true, true).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            readiness(false, false).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn bad_query_string_is_json_400() {
        for u in [
            "/v1/reverse?lat=abc&lon=1",
            "/v1/snap?lat=1&lon=1&radius=x",
            "/reverse?lat=1&lon=1&distance=x",
            "/v1/reverse?lat=1&lon=1&admin_only=maybe",
            "/v1/snap?lat=1&lon=1&bearing=400",
            "/v1/snap?lat=1&lon=1&bearing=90&bearing_tol=0",
        ] {
            let res = empty()
                .oneshot(Request::get(u).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{u}");
            let b = http_body_util::BodyExt::collect(res.into_body())
                .await
                .unwrap()
                .to_bytes();
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
            assert!(v["error"].is_string(), "{u}: {v}");
        }
    }

    #[test]
    fn landmark_takes_all_or_classes_of_the_index() {
        let class = |name: &str, max_distance_m| LandmarkClass {
            name: name.into(),
            max_distance_m,
        };
        let known = LandmarkMeta {
            classes: vec![
                class("hospital", 1000.0),
                class("fuel", 500.0),
                class("hospital", 500.0),
            ],
            sources: vec![],
        };
        let ask = |v| landmarks(Some(&known), v);
        assert_eq!(ask(None), Ok(0));
        assert_eq!(ask(Some("all")), Ok(u64::MAX));
        assert_eq!(ask(Some("fuel")), Ok(0b010));
        assert_eq!(ask(Some("fuel, hospital")), Ok(0b111));
        for v in ["", "bank", "fuel,", "fuel,bank", "Fuel", "all,fuel"] {
            let e = ask(Some(v)).unwrap_err();
            assert!(e.contains(r#"["fuel", "hospital"]"#), "{v}: {e}");
        }
        // An index without landmarks.
        assert_eq!(landmarks(None, None), Ok(0));
        assert_eq!(landmarks(None, Some("all")), Ok(u64::MAX));
        assert!(landmarks(None, Some("fuel")).is_err());
        assert!(landmarks(None, Some("")).is_err());
    }

    #[tokio::test]
    async fn bad_batch_body_is_400() {
        let req = Request::post("/v1/reverse/batch")
            .header("content-type", "application/json")
            .body(Body::from("{\"points\": 5}"))
            .unwrap();
        assert_eq!(status(empty(), req).await, StatusCode::BAD_REQUEST);
    }

    /// Pins the batch item shape: the answer body flat, or `{"error": ...}`.
    /// A nested `Result` once leaked `{"Ok": ...}` / `{"Err": ...}` (0.2.0).
    #[test]
    fn batch_items_are_flat() {
        let points: Vec<BatchPoint> = serde_json::from_value(serde_json::json!([
            {"id": 1, "lat": 42.3, "lon": 69.5},
            {"id": 2, "lat": 42.3, "lon": 69.5},
            {"id": 3, "lat": 91.0, "lon": 0.0},
            {"id": 4, "lat": 1.0, "lon": 1.0, "radius": 5000.0},
        ]))
        .unwrap();
        // Stand-ins for ReverseOp / SnapOp: point 2 fails inside the op,
        // like snap's "no road within radius".
        let op = |_: Point, p: &BatchPoint| {
            if p.id == Some(serde_json::json!(2)) {
                Err(NO_ROAD)
            } else {
                Ok(serde_json::json!({"match": "address", "display": "x"}))
            }
        };
        let outs = points.iter().map(|p| batch_one(p, op)).collect();
        let v = serde_json::to_value(BatchResponse {
            results: batch_items(&points, outs),
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({"results": [
                {"id": 1, "match": "address", "display": "x"},
                {"id": 2, "error": NO_ROAD},
                {"id": 3, "error": BAD_COORDS},
                {"id": 4, "error": BAD_RADIUS},
            ]})
        );
    }
}
