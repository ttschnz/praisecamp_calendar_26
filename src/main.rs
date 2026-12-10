//! Small web service that turns the PraiseCamp app (a WordPress site wrapped in a
//! WebView) into an iCalendar feed at `/calendar.ics`.
//!
//! The rendered calendar is cached for `CACHE_TTL_SECS`. When a refetch fails (or is
//! slower than `MAX_WAIT_SECS`) the last good calendar is served instead, marked with
//! `X-Cache: stale`.

mod ics;
mod scrape;

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use chrono::{DateTime, SecondsFormat, Utc};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

#[derive(Clone, Debug)]
pub struct Config {
    pub listen: SocketAddr,
    /// Base URL of the WordPress site, without trailing slash.
    pub site: String,
    /// How long a successfully fetched calendar is served without refetching.
    pub ttl: Duration,
    /// After a failed fetch, wait this long before trying again (serving the cache meanwhile).
    pub retry_after: Duration,
    /// How long a request waits for a refetch before it gets the cached calendar instead.
    pub max_wait: Duration,
    /// Length of events that only have a start ("ab 14:00") or only an end ("bis 00:15").
    pub default_duration_min: i64,
    /// Optional file the last good calendar is written to, so it survives restarts.
    pub cache_file: Option<PathBuf>,
    /// Overrides the camp year (year of the December days) instead of reading it from the site.
    pub camp_year: Option<i32>,
    pub calendar_name: String,
}

impl Config {
    fn from_env() -> Result<Self> {
        Ok(Self {
            listen: env_parse("LISTEN_ADDR", "0.0.0.0:1234")?,
            site: env_str("SITE_URL", "https://app.praisecamp.ch")
                .trim_end_matches('/')
                .to_owned(),
            ttl: Duration::from_secs(env_parse("CACHE_TTL_SECS", "900")?),
            retry_after: Duration::from_secs(env_parse("RETRY_AFTER_SECS", "120")?),
            max_wait: Duration::from_secs(env_parse("MAX_WAIT_SECS", "10")?),
            default_duration_min: env_parse("DEFAULT_DURATION_MIN", "60")?,
            cache_file: std::env::var_os("CACHE_FILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            camp_year: match std::env::var("CAMP_YEAR") {
                Ok(v) if !v.is_empty() => Some(v.parse().context("invalid value for CAMP_YEAR")?),
                _ => None,
            },
            calendar_name: env_str("CALENDAR_NAME", "PraiseCamp"),
        })
    }
}

fn env_str(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn env_parse<T>(key: &str, default: &str) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    env_str(key, default)
        .parse()
        .with_context(|| format!("invalid value for {key}"))
}

struct Snapshot {
    ics: Bytes,
    events: usize,
    fetched_at: DateTime<Utc>,
    /// Seminar/workshop pages that did not load in this refresh.
    problems: Vec<String>,
}

#[derive(Clone, Copy)]
enum Freshness {
    Fresh,
    Stale,
}

struct AppState {
    cfg: Config,
    client: reqwest::Client,
    cache: RwLock<Option<Arc<Snapshot>>>,
    /// Time of the last fetch attempt; the lock also makes sure only one fetch runs at a time.
    last_attempt: Mutex<Option<Instant>>,
    last_error: RwLock<Option<(DateTime<Utc>, String)>>,
    /// Events of the last successful refresh by UID, for seminar/workshop pages that fail to load.
    previous: Mutex<HashMap<String, scrape::Event>>,
}

impl AppState {
    fn is_fresh(&self, snap: &Snapshot) -> bool {
        (Utc::now() - snap.fetched_at)
            .to_std()
            .map_or(true, |age| age < self.cfg.ttl)
    }

    /// Returns the calendar, refetching it if the cache is older than the TTL.
    /// Falls back to the cached calendar when the refetch fails, or when it takes longer
    /// than `max_wait` (the refetch then finishes in the background).
    async fn calendar(self: &Arc<Self>) -> Option<(Arc<Snapshot>, Freshness)> {
        let cached = self.cache.read().await.clone();
        if let Some(snap) = &cached {
            if self.is_fresh(snap) {
                return Some((snap.clone(), Freshness::Fresh));
            }
        }
        let task = tokio::spawn({
            let st = self.clone();
            async move { st.refresh_if_due().await }
        });
        match cached {
            None => task.await.ok().flatten(),
            Some(stale) => match tokio::time::timeout(self.cfg.max_wait, task).await {
                Ok(Ok(Some(result))) => Some(result),
                _ => Some((stale, Freshness::Stale)),
            },
        }
    }

    /// Fetches unless the cache is fresh or a fetch failed less than `retry_after` ago.
    /// Only one fetch runs at a time.
    async fn refresh_if_due(&self) -> Option<(Arc<Snapshot>, Freshness)> {
        let mut last_attempt = self.last_attempt.lock().await;
        // Another request may have refreshed while we waited for the lock.
        let cached = self.cache.read().await.clone();
        if let Some(snap) = &cached {
            if self.is_fresh(snap) {
                return Some((snap.clone(), Freshness::Fresh));
            }
        }
        if last_attempt.is_some_and(|t| t.elapsed() < self.cfg.retry_after) {
            // A fetch failed only moments ago: don't hammer the site.
            return cached.map(|snap| (snap, Freshness::Stale));
        }

        *last_attempt = Some(Instant::now());
        match self.refresh().await {
            Ok(snap) => Some((snap, Freshness::Fresh)),
            Err(err) => {
                let msg = format!("{err:#}");
                if cached.is_some() {
                    warn!("refetch failed, serving cached calendar: {msg}");
                } else {
                    warn!("fetch failed and nothing is cached yet: {msg}");
                }
                *self.last_error.write().await = Some((Utc::now(), msg));
                cached.map(|snap| (snap, Freshness::Stale))
            }
        }
    }

    async fn refresh(&self) -> Result<Arc<Snapshot>> {
        let started = Instant::now();
        let previous = self.previous.lock().await.clone();
        let scrape::Fetched { events, problems } =
            scrape::fetch_events(&self.client, &self.cfg, &previous).await?;
        let now = Utc::now();
        let ics = ics::render(&events, &self.cfg, now);
        let snap = Arc::new(Snapshot {
            ics: Bytes::from(ics),
            events: events.len(),
            fetched_at: now,
            problems,
        });
        *self.previous.lock().await = events.into_iter().map(|e| (e.uid.clone(), e)).collect();
        *self.cache.write().await = Some(snap.clone());
        *self.last_error.write().await = None;
        info!(
            events = snap.events,
            pages_failed = snap.problems.len(),
            took_ms = started.elapsed().as_millis() as u64,
            "calendar refreshed"
        );
        if let Some(path) = &self.cfg.cache_file {
            if let Err(err) = write_atomic(path, &snap.ics).await {
                warn!("could not write cache file {}: {err}", path.display());
            }
        }
        Ok(snap)
    }
}

async fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, data).await?;
    tokio::fs::rename(&tmp, path).await
}

async fn load_cache_file(path: &Path) -> Option<Snapshot> {
    let ics = tokio::fs::read_to_string(path).await.ok()?;
    if !ics.starts_with("BEGIN:VCALENDAR") {
        return None;
    }
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    Some(Snapshot {
        events: ics.matches("BEGIN:VEVENT").count(),
        fetched_at: modified.into(),
        ics: Bytes::from(ics),
        problems: Vec::new(),
    })
}

async fn calendar_ics(State(st): State<Arc<AppState>>) -> Response {
    let Some((snap, freshness)) = st.calendar().await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, st.cfg.retry_after.as_secs().to_string())],
            "calendar not available yet: fetching the PraiseCamp site failed, see / for details\n",
        )
            .into_response();
    };
    let mut resp = snap.ics.clone().into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/calendar; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline; filename=\"praisecamp.ics\""),
    );
    headers.insert(
        "x-cache",
        HeaderValue::from_static(match freshness {
            Freshness::Fresh => "fresh",
            Freshness::Stale => "stale",
        }),
    );
    let last_modified = snap.fetched_at.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    if let Ok(v) = HeaderValue::from_str(&last_modified) {
        headers.insert(header::LAST_MODIFIED, v);
    }
    resp
}

async fn status(State(st): State<Arc<AppState>>) -> String {
    let cache = st.cache.read().await.clone();
    let last_error = st.last_error.read().await.clone();
    let mut out = format!(
        "praisecamp-ics\nsource:     {}\ncalendar:   /calendar.ics\n",
        st.cfg.site
    );
    match cache {
        Some(snap) => {
            out.push_str(&format!(
                "cached:     {} events, fetched {} ({})\n",
                snap.events,
                snap.fetched_at.to_rfc3339_opts(SecondsFormat::Secs, true),
                if st.is_fresh(&snap) { "fresh" } else { "stale" },
            ));
            if !snap.problems.is_empty() {
                out.push_str(&format!(
                    "warnings:   {} seminar/workshop page(s) did not load in that refresh:\n",
                    snap.problems.len()
                ));
                for problem in &snap.problems {
                    out.push_str(&format!("            {problem}\n"));
                }
            }
        }
        None => out.push_str("cached:     nothing yet\n"),
    }
    if let Some((at, err)) = last_error {
        out.push_str(&format!(
            "last error: {} {err}\n",
            at.to_rfc3339_opts(SecondsFormat::Secs, true)
        ));
    }
    out
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = Config::from_env()?;
    let client = reqwest::Client::builder()
        .user_agent(concat!(
            "Mozilla/5.0 (compatible; praisecamp-ics/",
            env!("CARGO_PKG_VERSION"),
            ")"
        ))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?;

    let cached = match &cfg.cache_file {
        Some(path) => load_cache_file(path).await,
        None => None,
    };
    if let (Some(snap), Some(path)) = (&cached, &cfg.cache_file) {
        info!("loaded {} cached events from {}", snap.events, path.display());
    }

    let listen = cfg.listen;
    let state = Arc::new(AppState {
        cfg,
        client,
        cache: RwLock::new(cached.map(Arc::new)),
        last_attempt: Mutex::new(None),
        last_error: RwLock::new(None),
        previous: Mutex::new(HashMap::new()),
    });

    // Warm the cache so the first calendar request is fast.
    tokio::spawn({
        let st = state.clone();
        async move {
            let _ = st.calendar().await;
        }
    });

    let app = Router::new()
        .route("/", get(status))
        .route("/calendar.ics", get(calendar_ics))
        // Path of the 2024 version, so old subscriptions keep working.
        .route("/pc_calendar.ics", get(calendar_ics))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    info!("serving http://{listen}/calendar.ics");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}
