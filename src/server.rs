//! HTTP endpoint.
//!
//! Policy-free on purpose: it renders whatever it is asked for, within limits
//! that exist to bound cost rather than to enforce entitlement. Whoever
//! proxies it -- freemap-v3-api, which already gates elevation sources on
//! premiumExpiration -- decides what each user may ask for.
//!
//! The response is one multipart/form-data body rather than URLs to fetch
//! separately. That skips a whole storage layer: no render id, no TTL, no
//! cleanup. The usual arguments for separate URLs -- parallel fetch, per
//! artifact caching -- buy little while nothing is cached, and a render that
//! took twenty seconds is not waiting on a second connection. When
//! precomputation arrives, cacheable GETs will earn their keep and can be
//! added alongside.

use anyhow::Result;
use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::signal::unix::{SignalKind, signal};

use crate::config::Doc;
use crate::panorama::Cancel;
use crate::progress::{Job, Jobs, Phase, Registration};
use crate::queue::{Queue, Rejected};
use crate::{avif, credit, panorama, peaks, viewshed};

/// Caps on what a single request may cost. Not entitlement -- that belongs to
/// the caller -- just a bound on how much work one request can demand.
const MAX_PIXELS: usize = 24_000_000;
const MAX_SUPERSAMPLE: u32 = 9;
/// Not a cost bound -- `MAX_PIXELS` and `MAX_RAYS` are. It is where the 6 m
/// pyramid stops having anything finer to say, and what keeps a negative
/// `step` out of the marcher. A `step` too coarse for the fov or the band
/// casts to a width of 0 the same way, and is caught by the empty-dimension
/// check below.
const MIN_STEP: f64 = 0.005;
/// Rays -- `width * supersample_x` -- which is what the marcher runs and so
/// what the wall clock follows. `MAX_PIXELS` does not bound it: a short band
/// lets `step` fall far enough to multiply columns while the pixel count stays
/// put. A full turn 0.02 degrees per pixel at 9 rays is this many, about 65 s.
const MAX_RAYS: usize = 162_000;
/// Beyond this a viewshed is mostly answering questions about the curvature of
/// the earth, and the cost grows with the square of it.
const MAX_VIEWSHED_RADIUS: f64 = 300_000.0;
/// Separate from `MAX_PIXELS`, which the panorama also uses. Four times it, so
/// a viewshed of any given radius may be drawn at twice the resolution.
///
/// A square, so the linear factor is what a caller feels: at the cap the image
/// is 9797 px a side.
///
/// Measured, because reasoning about it undercounted by eightfold. The
/// renderer's own buffers are the small part -- one byte per pixel of alpha
/// while the rays run, four once it is RGBA, so about 480 MB. Encoding is the
/// rest: `avif::write_fast_png` builds the whole PNG in memory while the RGBA
/// image is still live, writes it to a `/tmp` that `PrivateTmp=yes` puts on a
/// tmpfs -- so that file is RAM as well -- and `avifenc` then decodes it and
/// converts 96 megapixels to 10-bit 4:4:4. A full-size request measured
/// **3.3 GB resident plus 0.8 GB of tmpfs**, against 45 GB free on fm6.
///
/// Affordable, and renders are serialised so it is one request's worth rather
/// than everyone's -- but unguarded it would abort the process rather than
/// fail the request, taking the queue with it. `terrain.service` carries a
/// `MemoryMax` for that reason; raise this cap and raise that with it.
const MAX_VIEWSHED_PIXELS: usize = 96_000_000;
/// A warm tint that reads over both map and imagery; opacity carries the
/// detail, so the colour is deliberately flat.
const DEFAULT_VIEWSHED_COLOUR: (f64, f64, f64) = (255.0, 214.0, 102.0);
/// How often progress is sent. Fast enough to feel live, slow enough that a
/// queued client is not woken four times a second to be told nothing changed.
const TICK_MS: u64 = 250;
/// How long an unknown token is given to appear before the stream gives up --
/// the client may well subscribe before its own request has been accepted.
const UNKNOWN_TICKS: u32 = 40;

/// One multipart part: field name, optional filename, bytes.
type Part = (String, Option<String>, Vec<u8>);

#[derive(Deserialize)]
pub struct Request {
    lon: f64,
    lat: f64,
    /// Accepted only to warn about it. Priority moved to the `X-Priority`
    /// header because a body field cannot be overridden by the proxy; a caller
    /// still sending it here would otherwise have every premium user silently
    /// served at priority 0, with nothing to show why.
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default = "d_az")]
    az: f64,
    #[serde(default = "d_fov")]
    fov: f64,
    #[serde(default = "d_alt_min")]
    alt_min: f64,
    #[serde(default = "d_alt_max")]
    alt_max: f64,
    #[serde(default = "d_step")]
    step: f64,
    #[serde(default = "d_eye")]
    eye: f64,
    #[serde(default = "d_eye_radius")]
    eye_search_radius: f64,
    #[serde(default = "d_range")]
    range: f64,
    #[serde(default = "d_ss")]
    supersample_x: u32,
    #[serde(default = "d_ss")]
    supersample_y: u32,
    /// Include the depth buffer. Off by default: most viewers never hover, and
    /// it is by far the largest part of the response.
    #[serde(default)]
    depth: bool,
    #[serde(default = "d_depth_step")]
    depth_step: u16,
    #[serde(default = "d_peaks")]
    peaks: bool,
    /// Keep at most this many peaks, most label-worthy first -- dominance
    /// discounted by distance, or by `peak_rank` if one is given. 0 is no cap,
    /// and no cap is the simplest correct answer -- see the docs.
    #[serde(default)]
    max_peaks: usize,
    /// Multiplier on the ridge silhouettes; 0 removes them.
    #[serde(default = "d_ridge_strength")]
    ridge_strength: f64,
    /// Stroke thickness in output pixels.
    #[serde(default = "d_ridge_width")]
    ridge_width: f64,
    /// `#rrggbb` for the silhouettes; black by default, which reads as shading.
    #[serde(default)]
    ridge_color: Option<String>,
    /// `#rrggbb` for near terrain, before haze washes it towards the sky.
    ///
    /// Ignored when `ground_gradient` is given, which replaces the blend
    /// rather than feeding it.
    #[serde(default)]
    ground_color: Option<String>,
    /// Distance-to-colour ramp for the ground, replacing the built-in haze.
    ///
    /// `{"far_distance": "auto", "stops": [[0, "#3a4a34"], [0.45, "#6f89a0"],
    /// [1, "sky"]]}`. Positions run 0 at the eye to 1 at `far_distance`; see
    /// `crate::gradient`. Omitted, the original two-colour haze renders
    /// exactly as it always has.
    ///
    /// `clip` drops terrain past `far_distance` rather than holding the last
    /// stop's colour. Off by default, and ignored under `"auto"`.
    #[serde(default)]
    ground_gradient: Option<serde_json::Value>,
    /// `avif` or `png`. AVIF is fifteen to thirty times smaller for the same
    /// picture; PNG is here for callers that predate it.
    #[serde(default)]
    format: Format,
    /// AVIF quality, 1-100. PNG is lossless and ignores it, but still
    /// range-checks it rather than making the bounds depend on `format`.
    #[serde(default = "d_quality")]
    quality: u8,
    /// Multiplier on the 8-bit dither. 0 disables it, which is how to tell
    /// whether a gradient artefact is dithering or something else.
    #[serde(default = "d_dither")]
    dither_strength: f64,
    /// Degrees of extra elevation given to terrain at `range`, tapering to
    /// nothing at the viewpoint. Spreads out distance that the true projection
    /// compresses into the horizon. 0, the default, is the true projection.
    ///
    /// Terrain rises clear of what hides it, so ground the eye cannot see
    /// comes into view and the picture stops being a photograph. Peaks that
    /// only appear this way come back with `revealed: true`.
    #[serde(default)]
    depth_lift: f64,
    /// Formula deciding which summits `max_peaks` keeps, as a MapLibre-shaped
    /// JSON prefix expression. See `rank`.
    ///
    /// The only ranking knob. Omitting it runs the same expression the docs
    /// present as the default, because that expression *is* the default --
    /// see `peaks::default_rank`.
    #[serde(default)]
    peak_rank: Option<serde_json::Value>,
    /// Which peaks come back at all, as the same kind of expression.
    ///
    /// The only filter there is. Omitted, every visible peak in the frame
    /// comes back -- the service measures, and the caller decides.
    #[serde(default)]
    peak_filter: Option<serde_json::Value>,
}

fn d_gamma() -> f64 {
    1.0
}

#[derive(Deserialize, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Avif,
    Png,
}

#[derive(Deserialize)]
pub struct ViewshedRequest {
    lon: f64,
    lat: f64,
    /// How far to look, ground metres.
    #[serde(default = "d_vs_radius")]
    radius: f64,
    /// Ground metres per pixel. With `radius` this fixes the image size, and
    /// the two are checked together -- either alone looks harmless.
    #[serde(default = "d_vs_scale")]
    scale: f64,
    #[serde(default = "d_eye")]
    eye: f64,
    #[serde(default = "d_eye_radius")]
    eye_search_radius: f64,
    /// Height above ground of what is being looked at; 0 is the ground.
    #[serde(default)]
    target_height: f64,
    /// Curve on the overlay's opacity: `alpha ** (1/gamma)`, 0.1–10. Above 1
    /// lifts grazing ground, which is most of a large viewshed, without
    /// driving the near field solid the way a plain gain would.
    #[serde(default = "d_gamma")]
    gamma: f64,
    /// Least opacity visible ground may take, 0–1. A stencil rather than a
    /// shading. Hidden ground stays fully transparent regardless.
    #[serde(default)]
    alpha_floor: f64,
    /// `#rrggbb` for the visible area. Opacity carries the detail, so a flat
    /// colour is the point.
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    format: Format,
    #[serde(default = "d_quality")]
    quality: u8,
}

fn d_vs_radius() -> f64 {
    30_000.0
}
fn d_vs_scale() -> f64 {
    20.0
}

fn d_az() -> f64 {
    0.0
}
fn d_fov() -> f64 {
    360.0
}
fn d_alt_min() -> f64 {
    -18.0
}
fn d_alt_max() -> f64 {
    12.0
}
fn d_step() -> f64 {
    0.05
}
fn d_eye() -> f64 {
    1.7
}
fn d_eye_radius() -> f64 {
    10.0
}
fn d_range() -> f64 {
    300_000.0
}
fn d_ss() -> u32 {
    9
}
fn d_depth_step() -> u16 {
    4
}
fn d_peaks() -> bool {
    true
}
fn d_ridge_strength() -> f64 {
    1.0
}
fn d_ridge_width() -> f64 {
    1.0
}
fn d_quality() -> u8 {
    avif::QUALITY
}
fn d_dither() -> f64 {
    panorama::DEFAULT_DITHER
}

#[derive(Clone)]
pub struct Ctx {
    root: PathBuf,
    doc: Arc<Doc>,
    /// Read once at startup from the elevation API's source list; `serve`
    /// refuses to start unless every source it serves is named there, with a
    /// credit.
    credits: Arc<credit::Credits>,
    peaks_file: Option<PathBuf>,
    /// One render at a time: a single render already saturates nine cores, so
    /// overlapping them trades latency for nothing. Priority-ordered, so a
    /// premium request does not queue behind anonymous ones.
    queue: Queue,
    /// One `/sun/route` at a time: each fills that endpoint's pool, and one
    /// waiting for the pool would spend its time budget there.
    sun_routes: Arc<tokio::sync::Semaphore>,
    jobs: Jobs,
}

/// Register the caller's `X-Job` token, if it sent one.
///
/// The token is the client's to invent; the server only needs it to be short
/// and unique. Absent, everything works exactly as before -- progress is
/// something a caller opts into.
fn job_for(jobs: &Jobs, headers: &header::HeaderMap) -> (Option<Arc<Job>>, Option<Registration>) {
    let Some(token) = headers.get("x-job").and_then(|v| v.to_str().ok()) else {
        return (None, None);
    };
    match jobs.register(token.trim()) {
        Some((job, reg)) => (Some(job), Some(reg)),
        None => (None, None),
    }
}

pub async fn serve(
    root: PathBuf,
    mut doc: Doc,
    elevation_sources: &std::path::Path,
    peaks_file: Option<PathBuf>,
    listen: &str,
) -> Result<()> {
    let entries = credit::load_entries(elevation_sources)?;

    credit::check_attributions(doc.sources.iter().map(|s| s.id.as_str()), &entries)?;

    let credits = credit::credits_of(&doc.sources, &entries);

    crate::coverage::attach(&mut doc);

    let ctx = Ctx {
        root,
        doc: Arc::new(doc),
        credits: Arc::new(credits),
        peaks_file,
        queue: Queue::new(),
        sun_routes: Arc::new(tokio::sync::Semaphore::new(1)),
        jobs: Jobs::new(),
    };

    let queue = ctx.queue.clone();
    let sun_routes = ctx.sun_routes.clone();
    let app = Router::new()
        .route("/panorama", post(panorama_route))
        .route("/viewshed", post(viewshed_route))
        .route("/sun", axum::routing::get(sun_route))
        .route("/sun/route", post(sun_along_route))
        .route("/progress/{token}", axum::routing::get(progress_route))
        .route("/peak/{osm_id}", axum::routing::get(peak_route))
        .route("/peak/{osm_id}/route", axum::routing::get(route_route))
        .route("/saddle/{osm_id}", axum::routing::get(saddle_route))
        .route("/health", axum::routing::get(|| async { "ok" }))
        .with_state(ctx);

    if !avif::available() {
        eprintln!(
            "warning: avifenc not found, so every request will fail unless it \
             asks for format=png -- install libavif-bin"
        );
    }

    let listener = tokio::net::TcpListener::bind(listen).await?;
    println!("listening on {listen}");
    // SIGTERM as well as SIGINT, because systemd restarts with SIGTERM and an
    // unhandled one is a default-disposition kill: a deploy would drop whatever
    // is rendering rather than letting it finish. What is left to drain is one
    // render, the queue behind it having been shed; `TimeoutStopSec` in the
    // unit bounds even that.
    let mut sigterm = signal(SignalKind::terminate())?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            // The listener closes with this future, so a queued request has
            // nowhere to send its answer.
            queue.shutdown();
            sun_routes.close();
            println!("draining: not accepting new requests");
        })
        .await?;
    Ok(())
}

/// Media type for a part, from the name it is sent under.
fn content_type(filename: &str) -> &'static str {
    match filename.rsplit('.').next() {
        Some("avif") => "image/avif",
        Some("png") => "image/png",
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

/// One peak from the peaks file, by its OSM node id.
async fn peak_route(
    State(ctx): State<Ctx>,
    axum::extract::Path(osm_id): axum::extract::Path<String>,
) -> Response {
    lookup(&ctx, &osm_id, "peak", peaks::by_osm_id).await
}

/// One peak's route over its key col, by its OSM node id.
async fn route_route(
    State(ctx): State<Ctx>,
    axum::extract::Path(osm_id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<RouteQuery>,
) -> Response {
    let simplify = q.simplify.unwrap_or(0.0);
    if !(0.0..=100_000.0).contains(&simplify) {
        return bad("simplify is metres, 0 to 100000");
    }
    lookup(&ctx, &osm_id, "route", move |p, id| {
        peaks::route_by_osm_id(p, id, simplify)
    })
    .await
}

#[derive(Deserialize)]
struct RouteQuery {
    simplify: Option<f64>,
}

/// One saddle from the peaks file, by its OSM node id.
async fn saddle_route(
    State(ctx): State<Ctx>,
    axum::extract::Path(osm_id): axum::extract::Path<String>,
) -> Response {
    lookup(&ctx, &osm_id, "saddle", peaks::saddle_by_osm_id).await
}

async fn lookup(
    ctx: &Ctx,
    osm_id: &str,
    what: &'static str,
    read: impl FnOnce(&std::path::Path, i64) -> Result<Option<serde_json::Value>> + Send + 'static,
) -> Response {
    let Ok(osm_id) = osm_id.parse::<i64>() else {
        return bad("osm_id is not a number");
    };
    let Some(file) = ctx.peaks_file.clone() else {
        return (StatusCode::NOT_FOUND, "no peaks file").into_response();
    };
    // A lookup is a millisecond's read; this only keeps a burst from taking
    // every blocking thread.
    static LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let Ok(_permit) = LOOKUPS.acquire().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match tokio::task::spawn_blocking(move || read(&file, osm_id)).await {
        Ok(Ok(Some(f))) => (
            [(header::CONTENT_TYPE, "application/geo+json")],
            f.to_string(),
        )
            .into_response(),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, format!("no such {what}")).into_response(),
        failed => {
            eprintln!("{what} {osm_id}: {failed:?}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{what} lookup failed"),
            )
                .into_response()
        }
    }
}

/// Days a `/sun` request may ask about: the forecast's 16 and then some.
const MAX_SUN_DAYS: usize = 31;

#[derive(Deserialize)]
struct SunQuery {
    lon: f64,
    lat: f64,
    /// The days' edges, epoch ms, comma-separated: n + 1 of them for n days.
    days: String,
    #[serde(default = "d_eye")]
    eye: f64,
    #[serde(default = "d_eye_radius")]
    eye_search_radius: f64,
    #[serde(default = "d_range")]
    range: f64,
}

/// Each day's sunrise and sunset over the terrain. Free and outside the render
/// queue, so it runs on a pool of its own: two cores at most, whatever is asked.
async fn sun_route(
    State(ctx): State<Ctx>,
    axum::extract::Query(q): axum::extract::Query<SunQuery>,
) -> Response {
    for (name, v) in [
        ("lon", q.lon),
        ("lat", q.lat),
        ("eye", q.eye),
        ("eye_search_radius", q.eye_search_radius),
        ("range", q.range),
    ] {
        if !v.is_finite() {
            return bad(format!("{name} must be a finite number"));
        }
    }
    if !(-85.0..=85.0).contains(&q.lat) || !(-180.0..=180.0).contains(&q.lon) {
        return bad("lon or lat out of range");
    }
    if !(0.0..=100.0).contains(&q.eye) {
        return bad("eye must lie within 0..100 m");
    }
    if !(0.0..=200.0).contains(&q.eye_search_radius) {
        return bad("eye_search_radius must lie within 0..200 m");
    }
    if !(1_000.0..=400_000.0).contains(&q.range) {
        return bad("range must lie within 1000..400000 m");
    }

    let Ok(bounds) = q
        .days
        .split(',')
        .map(|s| s.trim().parse::<i64>())
        .collect::<Result<Vec<_>, _>>()
    else {
        return bad("days is a list of epoch milliseconds");
    };
    if !(2..=MAX_SUN_DAYS + 1).contains(&bounds.len()) {
        return bad(format!("days is 2..{} edges", MAX_SUN_DAYS + 1));
    }
    // 1900 to 2200, where the sun's series holds.
    if bounds
        .iter()
        .any(|&t| !(-2_208_988_800_000..=7_258_118_400_000).contains(&t))
    {
        return bad("days must lie within 1900..2200");
    }
    // Each a day or so: a forecast's day is 23 to 25 hours across DST.
    if bounds
        .windows(2)
        .any(|w| !(3_600_000..=26 * 3_600_000).contains(&(w[1] - w[0])))
    {
        return bad("days must ascend, each 1..26 h long");
    }

    // A burst waits here rather than queueing on the pool. Owned and moved into
    // the job, so a client hanging up doesn't free it while the job still runs.
    static SUNS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));
    let Ok(permit) = SUNS.clone().acquire_owned().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };

    let (root, doc, credits) = (ctx.root.clone(), ctx.doc.clone(), ctx.credits.clone());
    let built = tokio::task::spawn_blocking(move || -> Result<serde_json::Value> {
        let _permit = permit;
        // Two cores of its own rather than the global pool, so a free request
        // takes no more than that from a render.
        static POOL: std::sync::LazyLock<rayon::ThreadPool> = std::sync::LazyLock::new(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .build()
                .expect("sun thread pool")
        });
        let (answer, sources) = POOL.install(|| -> Result<_> {
            let answer = crate::sun::sun_days(
                &root,
                &doc,
                q.lon,
                q.lat,
                q.eye,
                q.eye_search_radius,
                q.range,
                &bounds,
            )?;
            let mut sources: Vec<credit::Seen> = Vec::new();
            for &(from, fov) in &answer.arcs {
                for s in credit::sources_seen(&doc, &credits, q.lon, q.lat, q.range, from, fov) {
                    if !sources.iter().any(|t| t.source == s.source) {
                        sources.push(s);
                    }
                }
            }
            Ok((answer, sources))
        })?;
        Ok(serde_json::json!({
            "elevation": (answer.eye * 10.0).round() / 10.0,
            "days": answer.days,
            "sources": sources,
        }))
    })
    .await;

    match built {
        Ok(Ok(v)) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                // Terrain changes only with a pyramid rebuild, and the days
                // asked about are in the URL.
                (header::CACHE_CONTROL, "public, max-age=604800"),
            ],
            v.to_string(),
        )
            .into_response(),
        Ok(Err(e)) if e.to_string().contains("no elevation data") => {
            (StatusCode::NOT_FOUND, "no elevation data here").into_response()
        }
        failed => {
            eprintln!("sun failed: {failed:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "sun failed").into_response()
        }
    }
}

/// Points a `/sun/route` request may ask about, a ray each.
const MAX_SUN_POINTS: usize = 2000;
/// How long one may compute. Points strewn far apart share no blocks, and would
/// read the disk for minutes.
const SUN_ROUTE_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
/// How long one may wait for its turn: behind a few that use up theirs.
const SUN_ROUTE_WAIT: std::time::Duration = std::time::Duration::from_secs(50);
/// Points its credits are gathered from: a route's neighbours look over the
/// same models.
const SUN_CREDIT_POINTS: usize = 64;

#[derive(Deserialize)]
struct SunRouteRequest {
    /// `[lon, lat, epoch ms]` in the order they are passed.
    points: Vec<(f64, f64, f64)>,
    #[serde(default = "d_eye")]
    eye: f64,
    #[serde(default = "d_eye_radius")]
    eye_search_radius: f64,
    #[serde(default = "d_range")]
    range: f64,
}

/// The sun and the skyline under it along a route. Free and outside the render
/// queue, as `/sun` is.
async fn sun_along_route(State(ctx): State<Ctx>, Json(req): Json<SunRouteRequest>) -> Response {
    if !(1..=MAX_SUN_POINTS).contains(&req.points.len()) {
        return bad(format!("points must be 1..{MAX_SUN_POINTS}"));
    }
    // NaN and infinities lie in no range.
    if req
        .points
        .iter()
        .any(|(lon, lat, _)| !(-180.0..=180.0).contains(lon) || !(-85.0..=85.0).contains(lat))
    {
        return bad("lon or lat out of range");
    }
    if req
        .points
        .iter()
        .any(|(_, _, t)| !(-2_208_988_800_000.0..=7_258_118_400_000.0).contains(t))
    {
        return bad("times must lie within 1900..2200");
    }
    if !(0.0..=100.0).contains(&req.eye) {
        return bad("eye must lie within 0..100 m");
    }
    if !(0.0..=200.0).contains(&req.eye_search_radius) {
        return bad("eye_search_radius must lie within 0..200 m");
    }
    if !(1_000.0..=400_000.0).contains(&req.range) {
        return bad("range must lie within 1000..400000 m");
    }

    let cancel = Cancel::default();
    let _guard = CancelOnDrop(cancel.clone());

    // Closed on shutdown.
    let turn = ctx.sun_routes.clone().acquire_owned();
    let Ok(Ok(permit)) = tokio::time::timeout(SUN_ROUTE_WAIT, turn).await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
    };

    let (root, doc, credits) = (ctx.root.clone(), ctx.doc.clone(), ctx.credits.clone());
    let work = tokio::task::spawn_blocking(move || -> Result<serde_json::Value> {
        let _permit = permit;
        static POOL: std::sync::LazyLock<rayon::ThreadPool> = std::sync::LazyLock::new(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .build()
                .expect("sun route thread pool")
        });
        let passed = POOL.install(|| {
            crate::sun::along_route(
                &root,
                &doc,
                &req.points,
                req.eye,
                req.eye_search_radius,
                req.range,
                &cancel,
            )
        })?;

        // Only these had a ray to credit, and they may be a small part of it.
        let lit: Vec<_> = req
            .points
            .iter()
            .zip(&passed)
            .filter(|(_, p)| p.horizon.is_some())
            .collect();
        let step = lit.len().div_ceil(SUN_CREDIT_POINTS).max(1);
        let mut sources: Vec<credit::Seen> = Vec::new();
        for (&(lon, lat, _), p) in lit.into_iter().step_by(step) {
            for s in credit::sources_seen(&doc, &credits, lon, lat, req.range, p.azimuth, 0.0) {
                if !sources.iter().any(|t| t.source == s.source) {
                    sources.push(s);
                }
            }
        }

        let round = |v: f64| (v * 100.0).round() / 100.0;
        Ok(serde_json::json!({
            "azimuth": passed.iter().map(|p| round(p.azimuth)).collect::<Vec<_>>(),
            "altitude": passed.iter().map(|p| round(p.altitude)).collect::<Vec<_>>(),
            "horizon": passed.iter().map(|p| p.horizon.map(round)).collect::<Vec<_>>(),
            "sources": sources,
        }))
    });

    // Dropping the guard on the way out stops the work.
    let Ok(built) = tokio::time::timeout(SUN_ROUTE_BUDGET, work).await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "took too long").into_response();
    };

    match built {
        Ok(Ok(v)) => Json(v).into_response(),
        failed => {
            eprintln!("sun along a route failed: {failed:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "sun failed").into_response()
        }
    }
}

/// Live progress for a token, as server-sent events.
///
/// Opened alongside the request rather than instead of it: the render still
/// answers on its own connection, and this only reports. It may be opened
/// before the request lands, so an unknown token waits rather than 404s --
/// otherwise the client would have to race its own two connections.
async fn progress_route(
    State(ctx): State<Ctx>,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};

    struct Watch {
        waited: u32,
        seen: bool,
        finished: bool,
    }

    let jobs = ctx.jobs.clone();
    let stream = futures_util::stream::unfold(
        Watch {
            waited: 0,
            seen: false,
            finished: false,
        },
        move |mut st| {
            let jobs = jobs.clone();
            let token = token.clone();
            async move {
                if st.finished {
                    return None;
                }
                tokio::time::sleep(std::time::Duration::from_millis(TICK_MS)).await;
                let body = match jobs.get(&token) {
                    Some(job) => {
                        st.seen = true;
                        let snap = job.snapshot();
                        st.finished = snap.phase == Phase::Done;
                        snap.to_json(st.finished)
                    }
                    // Gone after having been seen: the request finished and
                    // took its registration with it. That is the ordinary
                    // ending, and it usually arrives before the last tick can
                    // catch the job reporting `done` itself.
                    None if st.seen => {
                        st.finished = true;
                        serde_json::json!({
                            "phase": "done", "ahead": 0, "percent": 100, "final": true
                        })
                    }
                    // Never seen: it may not have arrived yet, since a client
                    // has to subscribe before or alongside its own request.
                    // Wait a while, then give up -- and say so, because the
                    // request may have been rejected before it ever
                    // registered, and a client waiting for `done` would
                    // reconnect for ever.
                    None => {
                        st.waited += 1;
                        st.finished = st.waited > UNKNOWN_TICKS;
                        serde_json::json!({
                            "phase": "unknown", "ahead": 0, "percent": 0, "final": st.finished
                        })
                    }
                };
                let event = Event::default().data(body.to_string());
                Some((Ok::<_, std::convert::Infallible>(event), st))
            }
        },
    );

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Cancellation has to be cooperative: a blocking task cannot be killed, and
/// dropping its JoinHandle only detaches it. This guard is owned by the
/// handler future, so if the client hangs up -- while queued or mid-render --
/// axum drops the future, the guard drops, and the work sees the flag and
/// abandons itself.
struct CancelOnDrop(Cancel);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn bad(msg: impl std::fmt::Display) -> Response {
    (StatusCode::BAD_REQUEST, msg.to_string()).into_response()
}

/// Queue priority, from a header rather than the body.
///
/// A body field would be client-controlled: anyone could POST
/// `priority: 2147483647` and outrank every real premium user for ever. The
/// public vhost sets `X-Priority: 0` unconditionally, which overwrites
/// whatever a caller sent, so only something reaching the service on loopback
/// -- freemap-v3-api, having authenticated the user -- can raise it.
fn priority_of(headers: &header::HeaderMap) -> i32 {
    headers
        .get("x-priority")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i32>().ok())
        .unwrap_or(0)
}

async fn panorama_route(
    State(ctx): State<Ctx>,
    headers: header::HeaderMap,
    Json(req): Json<Request>,
) -> Response {
    if req.priority.is_some() {
        eprintln!(
            "warning: request carried a body `priority` field, which is ignored; \
             set the X-Priority header instead"
        );
    }
    // Validate before arithmetic. `as usize` saturates rather than failing and
    // the product then wraps in release, so an absurd alt range sails past the
    // pixel limit and reaches the allocator -- one request aborting the
    // process on a service that is otherwise carefully bounded.
    // Every numeric field, not only the ones feeding the pixel count.
    //
    // A guard rather than a live fix: serde_json refuses the `NaN` and
    // `Infinity` literals and rejects out-of-range exponents, so today nothing
    // gets a non-finite past the parser. It is cheap insurance on a property
    // the geometry quietly depends on and the clamps do not provide -- a
    // `f64::clamp` returns NaN for a NaN input, so an unchecked field would
    // carry it straight into the marcher and answer 200 with an empty
    // picture. The CLI, which parses with `f64::from_str` and accepts "NaN",
    // does exactly that: `--range NaN` renders 100% sky and exits 0.
    //
    // Cheaper here than a debate later about whether some future entry point
    // -- a different body format, a query string, an internal caller -- has
    // the same parser guarantees.
    for (name, v) in [
        ("lon", req.lon),
        ("lat", req.lat),
        ("az", req.az),
        ("fov", req.fov),
        ("step", req.step),
        ("alt_min", req.alt_min),
        ("alt_max", req.alt_max),
        ("eye", req.eye),
        ("eye_search_radius", req.eye_search_radius),
        ("range", req.range),
        ("dither_strength", req.dither_strength),
    ] {
        if !v.is_finite() {
            return bad(format!("{name} must be a finite number"));
        }
    }
    if let Err(e) = panorama::validate_style(
        req.ridge_strength,
        req.ridge_width,
        req.depth_lift,
        panorama::DEFAULT_PROFILE_STEP,
    ) {
        return bad(e.to_string());
    }
    if !(-90.0..=90.0).contains(&req.alt_min) || !(-90.0..=90.0).contains(&req.alt_max) {
        return bad("alt_min and alt_max must lie within -90..90");
    }
    if req.alt_max <= req.alt_min {
        return bad("alt_max must exceed alt_min");
    }

    // Out of range is a 400, never a clamp. A caller sizes its own request
    // against these -- `step`, `fov` and `supersample_x` decide the two caps
    // below, and the first two are the geometry it inverts the picture with --
    // so a value quietly rewritten leaves it reasoning about a render it did
    // not get.
    if req.step < MIN_STEP {
        return bad(format!("step must be at least {MIN_STEP}"));
    }
    if !(0.1..=360.0).contains(&req.fov) {
        return bad("fov must lie within 0.1..360");
    }
    if !(1..=MAX_SUPERSAMPLE).contains(&req.supersample_x)
        || !(1..=MAX_SUPERSAMPLE).contains(&req.supersample_y)
    {
        return bad(format!(
            "supersampling must lie within 1..{MAX_SUPERSAMPLE}"
        ));
    }
    if !(1_000.0..=400_000.0).contains(&req.range) {
        return bad("range must lie within 1000..400000 m");
    }
    if !(0.0..=200.0).contains(&req.eye_search_radius) {
        return bad("eye_search_radius must lie within 0..200 m");
    }
    if !(0.0..=8.0).contains(&req.dither_strength) {
        return bad("dither_strength must lie within 0..8");
    }
    if req.depth_step < 1 {
        return bad("depth_step must be at least 1");
    }
    if !(1..=100).contains(&req.quality) {
        return bad("quality must lie within 1..100");
    }

    // `render`'s own rounding, and its refusal of an empty frame: either
    // dimension rounding away clears both caps below, because `width * 0` is
    // under any pixel limit and a short band buys no rays.
    let (width, height) = match panorama::frame(req.fov, req.alt_min, req.alt_max, req.step) {
        Ok(wh) => wh,
        Err(e) => return bad(e.to_string()),
    };
    if width.checked_mul(height).is_none_or(|n| n > MAX_PIXELS) {
        return bad(format!(
            "{width}x{height} exceeds the {MAX_PIXELS} pixel limit; raise step or narrow fov"
        ));
    }
    // The time bound, where the pixel count is only the size of the answer:
    // these are the rays `render` marches, and a short band buys none of them
    // back.
    let rays = width * req.supersample_x as usize;
    if rays > MAX_RAYS {
        return bad(format!(
            "{width} columns at supersample_x {} is {rays} rays, over the \
             {MAX_RAYS} limit; raise step, narrow fov or supersample less",
            req.supersample_x
        ));
    }

    let colour = |field: &str, given: &Option<String>, fallback| match given {
        Some(s) => panorama::parse_colour(s).map_err(|e| format!("{field}: {e}")),
        None => Ok(fallback),
    };
    let (ridge_colour, ground_colour) = match (
        colour("ridge_color", &req.ridge_color, panorama::DEFAULT_RIDGE),
        colour("ground_color", &req.ground_color, panorama::DEFAULT_GROUND),
    ) {
        (Ok(r), Ok(g)) => (r, g),
        (Err(e), _) | (_, Err(e)) => return bad(e),
    };

    let gradient = match &req.ground_gradient {
        Some(v) => match crate::gradient::Gradient::parse(v)
            .and_then(|g| crate::gradient::validate(&g, req.range).map(|()| g))
        {
            Ok(g) => Some(g),
            Err(e) => return bad(e.to_string()),
        },
        None => None,
    };

    let p = panorama::Params {
        lon: req.lon,
        lat: req.lat,
        eye_height: req.eye,
        eye_search_radius: req.eye_search_radius,
        az_start: req.az,
        az_span: req.fov,
        alt_min: req.alt_min,
        alt_max: req.alt_max,
        step_deg: req.step,
        max_range: req.range,
        edge_ratio: 1.35,
        edge_hidden_ref: 20_000.0,
        eye_level: false,
        supersample_x: req.supersample_x,
        supersample_y: req.supersample_y,
        // Unbounded above: the composite clamps alpha to 1 anyway, so a large
        // value only makes the linework solid and costs nothing. A ceiling
        // here would silently rewrite the caller's number instead. Negative is
        // rejected above as meaningless -- alpha clamps at zero too, so it
        // would draw exactly what 0 draws.
        ridge_strength: req.ridge_strength,
        ridge_width: req.ridge_width,
        ridge_colour,
        ground_colour,
        gradient,
        dither_strength: req.dither_strength,
        depth_lift: req.depth_lift,
        // Not a request field. It is the resolution `dominance` is measured
        // at, which exists so two renders of one viewpoint agree -- and the
        // default already achieves that, so exposing it only invited a client
        // to break it.
        peak_profile_step: panorama::DEFAULT_PROFILE_STEP,
    };

    let cancel = Cancel::default();
    let guard = CancelOnDrop(cancel.clone());
    let (job, _registration) = job_for(&ctx.jobs, &headers);

    let (permit, queued) = match ctx.queue.acquire(priority_of(&headers), job.clone()).await {
        Ok(v) => v,
        Err(Rejected::Full) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "render queue is full; try again shortly",
            )
                .into_response();
        }
        Err(Rejected::ShuttingDown) => {
            return (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response();
        }
    };

    // Rendering is CPU-bound and blocking; keep it off the async runtime.
    let want_peaks = req.peaks && ctx.peaks_file.is_some();
    let peaks_file = ctx.peaks_file.clone();
    let root = ctx.root.clone();
    let doc = ctx.doc.clone();
    let credits = ctx.credits.clone();
    // Compiled here, before a render slot is taken, so a bad formula costs the
    // caller a 400 rather than costing everyone twenty seconds of queue.
    let rank = match &req.peak_rank {
        Some(j) => match crate::rank::Program::compile(j) {
            Ok(p) => Some(p),
            Err(e) => return bad(format!("peak_rank: {e}")),
        },
        None => None,
    };
    let filter = match &req.peak_filter {
        Some(j) => match crate::rank::Program::compile(j) {
            Ok(p) => Some(p),
            Err(e) => return bad(format!("peak_filter: {e}")),
        },
        None => None,
    };

    let render_cancel = cancel.clone();
    let built = tokio::task::spawn_blocking(move || -> Result<Vec<Part>> {
        // The permit lives here, not in the handler. Handler locals drop in
        // reverse declaration order, so a permit held there would be released
        // the instant the client hung up -- admitting the next render while
        // this one is still marching at full width and has not yet noticed the
        // cancel flag. Holding it until the blocking task actually returns is
        // what keeps "one render at a time" true.
        let _permit = permit;
        let cancel = render_cancel;
        if let Some(job) = &job {
            job.set_phase(Phase::Rendering);
        }
        // Candidates go in before marching, so the render answers them from
        // the columns it produces anyway.
        let mut found = match (want_peaks, &peaks_file) {
            (true, Some(pf)) => peaks::load(pf, p.lon, p.lat, p.max_range)?,
            _ => Vec::new(),
        };
        let (img, stats) = panorama::render(&root, &doc, &p, &cancel, &mut found, job.as_deref())?;
        if let Some(job) = &job {
            job.set_phase(Phase::Encoding);
        }

        peaks::select(
            &mut found,
            &peaks::Selection {
                max_peaks: req.max_peaks,
                height: stats.height,
                rank,
                filter,
            },
        );

        let seen = credit::sources_seen(
            &doc,
            &credits,
            p.lon,
            p.lat,
            p.max_range,
            p.az_start,
            p.az_span,
        );

        let meta = serde_json::json!({
            "width": stats.width,
            "height": stats.height,
            "eye_elevation": stats.eye_elevation,
            "az_start": p.az_start,
            "fov": p.az_span,
            "alt_min": p.alt_min,
            "alt_max": p.alt_max,
            "step_deg": p.step_deg,
            // What `dominance` was actually measured on, after being held to
            // the ray spacing. Two requests return the same peaks only if
            // they agree here, so a client rendering a view twice can check
            // rather than assume.
            "peak_profile_step": stats.peak_profile_step,
            // Where `ground_gradient` ended up, metres. Present only when one
            // was asked for, and worth reading back when `far_distance` was
            // `"auto"`: it was measured from this frame, so a client wanting
            // one palette across a pan pins the number it gets here.
            "far_distance": stats.far_distance,
            "samples": stats.samples,
            // The terrain models behind this view, each with its own credit, so
            // a client names what answered rather than the whole catalogue.
            "sources": seen,
            "depth": req.depth.then(|| serde_json::json!({
                "encoding": "u16-le log, row delta-coded, gzip",
                "near_m": panorama::DEPTH_NEAR,
                "far_m": panorama::DEPTH_FAR,
                "step": req.depth_step,
                "sky": 0,
            })),
            "peaks": found,
        });

        let mut parts: Vec<Part> = Vec::new();
        parts.push(("meta".into(), None, serde_json::to_vec(&meta)?));

        // Encoding is seconds of work holding the render permit, so a client
        // that hung up during the march must not buy the next one a wait.
        anyhow::ensure!(!cancel.is_cancelled(), "cancelled");
        let (name, bytes) = match req.format {
            Format::Avif => (
                "panorama.avif",
                avif::encode(&img, req.quality, avif::SPEED)?,
            ),
            Format::Png => {
                let mut png = std::io::Cursor::new(Vec::new());
                img.write_to(&mut png, image::ImageFormat::Png)?;
                ("panorama.png", png.into_inner())
            }
        };
        parts.push(("image".into(), Some(name.into()), bytes));

        if req.depth {
            parts.push((
                "depth".into(),
                Some("depth.bin.gz".into()),
                panorama::depth_bytes(&stats.depth, req.depth_step)?,
            ));
        }
        if let Some(job) = &job {
            job.set_phase(Phase::Done);
        }
        Ok(parts)
    })
    .await
    // Log inside the task, around the whole of it: peak resolution can be
    // cancelled too, and once the client has hung up nothing after the await
    // runs, so this is the only place any of it can be observed.
    .inspect(|outcome| {
        if let Err(e) = outcome
            && cancel.is_cancelled()
        {
            eprintln!("render abandoned: client hung up ({e})");
        }
    });

    // Only reachable while the client is still connected: if it hangs up, axum
    // drops this future and none of the code below runs. Cancellation is
    // therefore reported by the blocking task's own logging, not from here.
    let parts = match built {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            eprintln!("render failed: {e:#}");
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
        Err(e) => {
            eprintln!("render task failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
    };

    // Held until here so the cancellation window covers queueing and rendering
    // alike.
    drop(guard);

    multipart(parts, queued)
}

async fn viewshed_route(
    State(ctx): State<Ctx>,
    headers: header::HeaderMap,
    Json(req): Json<ViewshedRequest>,
) -> Response {
    for (name, v) in [
        ("lon", req.lon),
        ("lat", req.lat),
        ("radius", req.radius),
        ("scale", req.scale),
        ("eye", req.eye),
        ("eye_search_radius", req.eye_search_radius),
        ("target_height", req.target_height),
        ("gamma", req.gamma),
        ("alpha_floor", req.alpha_floor),
    ] {
        if !v.is_finite() {
            return bad(format!("{name} must be a finite number"));
        }
    }
    // Rejected rather than clamped, as everywhere here: a gamma of 0 is a
    // division by zero and a negative one inverts the picture, showing least
    // where the eye sees most.
    if !(0.1..=10.0).contains(&req.gamma) {
        return bad("gamma must lie within 0.1..10");
    }
    if !(0.0..=1.0).contains(&req.alpha_floor) {
        return bad("alpha_floor must lie within 0..1");
    }
    if !(0.0..=200.0).contains(&req.eye_search_radius) {
        return bad("eye_search_radius must lie within 0..200 m");
    }
    if !(0.0..=1_000.0).contains(&req.target_height) {
        return bad("target_height must lie within 0..1000 m");
    }
    if !(1..=100).contains(&req.quality) {
        return bad("quality must lie within 1..100");
    }
    if req.radius <= 0.0 || req.radius > MAX_VIEWSHED_RADIUS {
        return bad(format!(
            "radius must be positive and at most {MAX_VIEWSHED_RADIUS} m"
        ));
    }
    if req.scale <= 0.0 {
        return bad("scale must be positive");
    }

    // Checked together, because neither is alarming alone: a 100 km radius is
    // reasonable, 5 m per pixel is reasonable, and asking for both is a
    // 40000 x 40000 raster.
    let px = viewshed::extent(req.radius, req.scale);
    if px.checked_mul(px).is_none_or(|n| n > MAX_VIEWSHED_PIXELS) {
        return bad(format!(
            "{px}x{px} is {} pixels, over the {MAX_VIEWSHED_PIXELS} limit; \
             raise scale or reduce radius",
            px.saturating_mul(px)
        ));
    }

    let colour = match &req.color {
        Some(s) => match panorama::parse_colour(s) {
            Ok(c) => c,
            Err(e) => return bad(format!("color: {e}")),
        },
        None => DEFAULT_VIEWSHED_COLOUR,
    };

    let p = viewshed::Params {
        lon: req.lon,
        lat: req.lat,
        eye_height: req.eye,
        eye_search_radius: req.eye_search_radius,
        radius: req.radius,
        scale: req.scale,
        target_height: req.target_height,
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        colour: (colour.0 as u8, colour.1 as u8, colour.2 as u8),
        gamma: req.gamma,
        alpha_floor: req.alpha_floor,
    };

    let cancel = Cancel::default();
    let _guard = CancelOnDrop(cancel.clone());
    let (job, _registration) = job_for(&ctx.jobs, &headers);
    let (permit, queued) = match ctx.queue.acquire(priority_of(&headers), job.clone()).await {
        Ok(v) => v,
        Err(Rejected::Full) => {
            return (StatusCode::SERVICE_UNAVAILABLE, "queue full").into_response();
        }
        Err(Rejected::ShuttingDown) => {
            return (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response();
        }
    };

    let (root, doc) = (ctx.root.clone(), ctx.doc.clone());
    let credits = ctx.credits.clone();
    let work = cancel.clone();
    let built = tokio::task::spawn_blocking(move || -> Result<Vec<Part>> {
        let _permit = permit;
        if let Some(job) = &job {
            job.set_phase(Phase::Rendering);
        }
        let out = viewshed::render(&root, &doc, &p, &work, job.as_deref())?;
        anyhow::ensure!(!work.is_cancelled(), "cancelled");
        if let Some(job) = &job {
            job.set_phase(Phase::Encoding);
        }

        let seen = credit::sources_seen(&doc, &credits, p.lon, p.lat, p.radius, 0.0, 360.0);

        let meta = serde_json::json!({
            "width": out.image.width(),
            "height": out.image.height(),
            // West, south, east, north -- the order Leaflet's LatLngBounds
            // wants once you pair them up.
            "bounds": out.bounds,
            "eye_elevation": out.eye_elevation,
            "radius": p.radius,
            "scale": p.scale,
            "target_height": p.target_height,
            "rays": out.rays,
            "samples": out.samples,
            "sources": seen,
        });

        let mut png = std::io::Cursor::new(Vec::new());
        let (name, bytes) = match req.format {
            Format::Avif => (
                "viewshed.avif",
                avif::encode_rgba(&out.image, req.quality, avif::SPEED)?,
            ),
            Format::Png => {
                out.image.write_to(&mut png, image::ImageFormat::Png)?;
                ("viewshed.png", png.into_inner())
            }
        };
        if let Some(job) = &job {
            job.set_phase(Phase::Done);
        }
        Ok(vec![
            ("meta".into(), None, serde_json::to_vec(&meta)?),
            ("image".into(), Some(name.into()), bytes),
        ])
    })
    .await;

    let parts = match built {
        Ok(Ok(p)) => p,
        Ok(Err(e)) if e.to_string() == "cancelled" => {
            return (StatusCode::REQUEST_TIMEOUT, "cancelled").into_response();
        }
        Ok(Err(e)) => {
            // Logged here rather than in an `inspect` on `built`: that sees
            // only the JoinError, so a panic was reported and an ordinary
            // failure -- no elevation at the viewpoint, avifenc missing --
            // went out as a 500 with nothing in the log.
            eprintln!("viewshed failed: {e:#}");
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
        }
        Err(e) => {
            eprintln!("viewshed panicked: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response();
        }
    };
    multipart(parts, queued)
}

/// Pack the parts into one multipart/form-data body.
fn multipart(parts: Vec<Part>, queued: usize) -> Response {
    let boundary = "dempyramid7f3a9c2e";
    let mut body = Vec::new();
    for (name, filename, data) in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match &filename {
            // A part with a filename arrives as a Blob; without one, as a
            // string. That is what lets `meta` come back parseable directly.
            // Typed, so the Blob the client receives carries its own type and
            // can be used directly. Left as octet-stream this happened to work
            // only because <img> sniffs its content, and any client wrapping
            // the bytes in a Blob of the declared type got an unusable one.
            Some(f) => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\n\
                     Content-Type: {}\r\n\r\n",
                    content_type(f)
                )
                .as_bytes(),
            ),
            None => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"\r\n\
                     Content-Type: application/json\r\n\r\n"
                )
                .as_bytes(),
            ),
        }
        body.extend_from_slice(&data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    (
        [
            (
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            ),
            (
                header::HeaderName::from_static("x-queue-depth"),
                queued.to_string(),
            ),
        ],
        Body::from(body),
    )
        .into_response()
}
