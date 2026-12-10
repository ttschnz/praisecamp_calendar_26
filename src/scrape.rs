//! Fetches the PraiseCamp WordPress site and extracts everything with a date and time.
//!
//! * Day pages (titled "27.12.", "28.12.", …) hold the daily programme as Elementor
//!   call-to-action tiles: a title plus "7:15 bis 8:30", "ab 14:00", "bis 00:15", …
//!   Most tiles link to a page (`/plenum/`, `/essen/`, …) with a location and a
//!   description; those pages are only published shortly before the camp, so a 404
//!   there just means "no details yet".
//! * Seminars and workshops are the `workshop-seminar` post type, one post per seminar or
//!   workshop and time slot. The REST API lists them, but date, time, room and speaker only
//!   appear on each one's rendered page. A page that fails to load keeps the event it had
//!   in the previous refresh, so one flaky page among a hundred doesn't hold up the rest.
//! * The camp's date range ("27.12.2026 – 01.01.2027") on the front page gives the year.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::LazyLock,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike, Utc};
use futures::{stream, StreamExt};
use regex::{Captures, Regex};
use reqwest::{Client, StatusCode};
use scraper::{ElementRef, Html, Node, Selector};
use serde::{de::DeserializeOwned, Deserialize};
use tracing::{debug, warn};

use crate::Config;

/// Times before this hour belong to the night after the listed day ("bis 00:15").
const ROLLOVER_HOUR: u32 = 5;
/// Pages fetched in parallel.
const CONCURRENCY: usize = 3;
/// Tries per HTTP request (timeouts, connection errors and 5xx are retried).
const ATTEMPTS: u32 = 3;
const HTML_ACCEPT: &str = "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8";
/// Path of the seminar/workshop overview that the "Seminare"/"Workshops" tiles link to.
const LISTING_PATH: &str = "/seminare-und-workshops";

#[derive(Debug, Clone)]
pub struct Event {
    pub uid: String,
    pub summary: String,
    /// Local time (Europe/Zurich).
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    pub location: Option<String>,
    pub description: String,
    pub url: Option<String>,
    pub categories: Vec<String>,
}

static DAY_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(\d{1,2})\.(\d{1,2})\.?\s*$").unwrap());
static DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d{1,2})\.(\d{1,2})\.(\d{4})?").unwrap());
static TIME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\d{1,2}):(\d{2})\b").unwrap());
static RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d{1,2})\.(\d{1,2})\.(\d{4})\s*[–—-]\s*(\d{1,2})\.(\d{1,2})\.(\d{4})").unwrap()
});

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("valid CSS selector")
}
static CTA: LazyLock<Selector> = LazyLock::new(|| sel(".elementor-cta"));
static CTA_TITLE: LazyLock<Selector> = LazyLock::new(|| sel(".elementor-cta__title"));
static CTA_DESC: LazyLock<Selector> = LazyLock::new(|| sel(".elementor-cta__description"));
static SINGLE_POST: LazyLock<Selector> =
    LazyLock::new(|| sel(r#"[data-elementor-type="single-post"]"#));
static TEMPLATE_ROOT: LazyLock<Selector> = LazyLock::new(|| {
    sel(r#"[data-elementor-type="single-page"], [data-elementor-type="single-post"], [data-elementor-type="wp-page"]"#)
});
static H1: LazyLock<Selector> = LazyLock::new(|| sel("h1"));
static ICON_LIST: LazyLock<Selector> = LazyLock::new(|| sel(".elementor-widget-icon-list"));
static ICON_LIST_TEXT: LazyLock<Selector> = LazyLock::new(|| sel(".elementor-icon-list-text"));
static LOCATION_LINK: LazyLock<Selector> =
    LazyLock::new(|| sel(r#"a[href*="/location/"], a[href*="post_type=location"]"#));
static POST_CONTENT: LazyLock<Selector> = LazyLock::new(|| {
    sel(".elementor-widget-theme-post-content, .elementor-widget-text-editor")
});
static TEXT_BLOCKS: LazyLock<Selector> = LazyLock::new(|| sel("p, li, h2, h3, h4, h5, h6"));
static PARAGRAPHS: LazyLock<Selector> = LazyLock::new(|| sel("p"));

#[derive(Deserialize)]
struct Rendered {
    #[serde(default)]
    rendered: String,
}

#[derive(Deserialize)]
struct WpPost {
    id: u64,
    #[serde(default)]
    link: String,
    title: Rendered,
    #[serde(default)]
    content: Option<Rendered>,
    #[serde(default)]
    format_workshop_seminare: Vec<u64>,
}

#[derive(Deserialize)]
struct WpTerm {
    id: u64,
    name: String,
}

/// What a refresh found.
pub struct Fetched {
    pub events: Vec<Event>,
    /// Seminar/workshop pages that did not load, and what happened to their events.
    pub problems: Vec<String>,
}

/// `previous` holds the events of the last successful refresh by UID; a seminar/workshop
/// whose page fails to load keeps its event from there.
pub async fn fetch_events(
    client: &Client,
    cfg: &Config,
    previous: &HashMap<String, Event>,
) -> Result<Fetched> {
    let site = cfg.site.as_str();
    let host = reqwest::Url::parse(site)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "praisecamp-ics".to_owned());
    let default_len = TimeDelta::minutes(cfg.default_duration_min);

    // Programme tiles from the day pages.
    let pages: Vec<WpPost> = wp_list(client, site, "pages", "id,link,title,content").await?;
    let years = YearResolver::new(&pages, site, cfg.camp_year);
    let mut tiles = Vec::new();
    let mut day_pages = 0;
    for page in &pages {
        let title = html_text(&page.title.rendered);
        let Some((day, month, year)) = DAY_TITLE_RE.captures(&title).and_then(|c| dmy(&c)) else {
            continue;
        };
        let Some(date) = years.resolve(day, month, year, &title) else {
            continue;
        };
        day_pages += 1;
        let html = page.content.as_ref().map_or("", |c| c.rendered.as_str());
        let found = day_tiles(date, html);
        debug!("{title}: {} programme items", found.len());
        tiles.extend(found);
    }
    if day_pages == 0 {
        bail!("no day pages (titled like \"27.12.\") found; did the site change?");
    }

    let (mut events, problems) =
        workshop_events(client, site, &years, &host, default_len, previous).await?;

    // Drop tiles that the individual seminars/workshops replace.
    let workshop_links: HashSet<&str> = events.iter().filter_map(|e| e.url.as_deref()).map(url_key).collect();
    let workshop_starts: HashSet<NaiveDateTime> = events.iter().map(|e| e.start).collect();
    tiles.retain(|t| !t.superseded(&workshop_links, &workshop_starts, default_len));

    // Location and description from the pages the tiles link to.
    let detail_urls: BTreeSet<String> = tiles
        .iter()
        .filter_map(|t| t.href.as_deref())
        .filter(|href| href.starts_with(site) && !href.contains(LISTING_PATH))
        .map(str::to_owned)
        .collect();
    let fetched: Vec<(String, Result<Option<String>>)> = stream::iter(detail_urls)
        .map(|url| async move {
            let html = get_optional_text(client, &url).await;
            (url, html)
        })
        .buffered(CONCURRENCY)
        .collect()
        .await;
    let mut details: HashMap<String, PageDetails> = HashMap::new();
    for (url, html) in fetched {
        match html {
            Ok(Some(html)) => {
                details.insert(url, PageDetails::parse(&html));
            }
            Ok(None) => debug!("{url} is not published (yet)"),
            // Details are a bonus: keep the programme even if a linked page misbehaves.
            Err(err) => warn!("no details from {url}: {err:#}"),
        }
    }
    events.extend(tiles.iter().map(|t| {
        let page = t.href.as_ref().and_then(|h| details.get(h));
        t.to_event(page, &host, default_len)
    }));

    events.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.summary.cmp(&b.summary)));
    Ok(Fetched { events, problems })
}

async fn workshop_events(
    client: &Client,
    site: &str,
    years: &YearResolver,
    host: &str,
    default_len: TimeDelta,
    previous: &HashMap<String, Event>,
) -> Result<(Vec<Event>, Vec<String>)> {
    let terms: HashMap<u64, String> =
        match wp_list::<WpTerm>(client, site, "format_workshop_seminare", "id,name").await {
            Ok(terms) => terms.into_iter().map(|t| (t.id, html_text(&t.name))).collect(),
            Err(err) => {
                warn!("could not load seminar/workshop types: {err:#}");
                HashMap::new()
            }
        };
    let workshops: Vec<WpPost> = wp_list(
        client,
        site,
        "workshop-seminar",
        "id,link,title,content,format_workshop_seminare",
    )
    .await?;
    // Owned URLs: borrowing `workshops` in the closure trips the compiler's
    // higher-ranked lifetime check once this future has to be `Send`.
    let links: Vec<String> = workshops.iter().map(|w| w.link.clone()).collect();
    let pages: Vec<Result<String>> = stream::iter(links)
        .map(|link| async move { get_text(client, &link).await })
        .buffered(CONCURRENCY)
        .collect()
        .await;
    let ctx = WorkshopContext { terms: &terms, years, host, default_len };
    collect_workshops(&workshops, pages, &ctx, previous)
}

/// What turning a seminar/workshop page into an event needs besides the page.
struct WorkshopContext<'a> {
    terms: &'a HashMap<u64, String>,
    years: &'a YearResolver,
    host: &'a str,
    default_len: TimeDelta,
}

/// One event per seminar/workshop post. A page that failed to load keeps its event from
/// `previous` (or is left out if there is none); the refresh only fails if no page loaded
/// or none of the loaded ones could be parsed.
fn collect_workshops(
    workshops: &[WpPost],
    pages: Vec<Result<String>>,
    ctx: &WorkshopContext,
    previous: &HashMap<String, Event>,
) -> Result<(Vec<Event>, Vec<String>)> {
    let mut events = Vec::new();
    let mut problems = Vec::new();
    let (mut loaded, mut parsed) = (0, 0);
    for (w, html) in workshops.iter().zip(pages) {
        let html = match html {
            Ok(html) => html,
            Err(err) => {
                let kept = previous.get(&workshop_uid(w.id, ctx.host));
                let outcome = if kept.is_some() {
                    "kept the previous version"
                } else {
                    "left out until it loads"
                };
                let problem = format!("{err:#}; {outcome}");
                warn!("{problem}");
                problems.push(problem);
                events.extend(kept.cloned());
                continue;
            }
        };
        loaded += 1;
        if let Some(ev) = workshop_event(w, &html, ctx) {
            events.push(ev);
            parsed += 1;
        }
    }
    if loaded == 0 && !workshops.is_empty() {
        bail!(
            "none of the {} seminar/workshop pages loaded, e.g. {}",
            workshops.len(),
            problems.first().map_or("", String::as_str)
        );
    }
    if loaded > 0 && parsed == 0 {
        bail!("none of the {loaded} seminars/workshops could be parsed; did the page layout change?");
    }
    Ok((events, problems))
}

fn workshop_uid(id: u64, host: &str) -> String {
    format!("workshop-{id}@{host}")
}

/// Fetches all items of a WordPress REST collection, following its pagination.
async fn wp_list<T: DeserializeOwned>(
    client: &Client,
    site: &str,
    endpoint: &str,
    fields: &str,
) -> Result<Vec<T>> {
    let mut out = Vec::new();
    for page in 1..=50 {
        let url = format!("{site}/wp-json/wp/v2/{endpoint}?per_page=100&page={page}&_fields={fields}");
        let resp = send(client, &url, "application/json")
            .await
            .with_context(|| format!("GET {url}"))?;
        let total_pages: u32 = resp
            .headers()
            .get("x-wp-totalpages")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let mut items: Vec<T> = resp.json().await.with_context(|| format!("parsing {url}"))?;
        out.append(&mut items);
        if page >= total_pages {
            break;
        }
    }
    Ok(out)
}

async fn get_text(client: &Client, url: &str) -> Result<String> {
    send(client, url, HTML_ACCEPT)
        .await
        .with_context(|| format!("GET {url}"))?
        .text()
        .await
        .with_context(|| format!("reading {url}"))
}

/// Like `get_text`, but a 404/410 (page not published) is `None` instead of an error.
async fn get_optional_text(client: &Client, url: &str) -> Result<Option<String>> {
    match send(client, url, HTML_ACCEPT).await {
        Ok(resp) => Ok(Some(resp.text().await.with_context(|| format!("reading {url}"))?)),
        Err(err) if matches!(err.status(), Some(StatusCode::NOT_FOUND | StatusCode::GONE)) => Ok(None),
        Err(err) => Err(err).with_context(|| format!("GET {url}")),
    }
}

/// GET with retries: the site sits behind Cloudflare and its origin now and then
/// answers 520/522 or times out for a few seconds.
async fn send(client: &Client, url: &str, accept: &str) -> reqwest::Result<reqwest::Response> {
    let mut delay = Duration::from_secs(2);
    let mut attempt = 1;
    loop {
        let result = client
            .get(url)
            .header(reqwest::header::ACCEPT, accept)
            .send()
            .await
            .and_then(|r| r.error_for_status());
        match result {
            Err(err) if attempt < ATTEMPTS && is_transient(&err) => {
                debug!("GET {url} failed ({err}), retrying in {delay:?}");
                tokio::time::sleep(delay).await;
                delay *= 3;
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn is_transient(err: &reqwest::Error) -> bool {
    err.is_timeout()
        || err.is_connect()
        || err.is_request()
        || err
            .status()
            .is_some_and(|s| s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS)
}

/// Day, month and optional year from a date regex match.
fn dmy(c: &Captures) -> Option<(u32, u32, Option<i32>)> {
    Some((
        c[1].parse().ok()?,
        c[2].parse().ok()?,
        c.get(3).and_then(|m| m.as_str().parse().ok()),
    ))
}

fn ymd(c: &Captures, day: usize, month: usize, year: usize) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(c[year].parse().ok()?, c[month].parse().ok()?, c[day].parse().ok()?)
}

/// The site writes dates without a year ("28.12."); this picks the camp's year for them.
struct YearResolver {
    camp: Option<(NaiveDate, NaiveDate)>,
    fallback_year: i32,
}

impl YearResolver {
    fn new(pages: &[WpPost], site: &str, camp_year: Option<i32>) -> Self {
        let fallback_year = camp_year.unwrap_or_else(|| {
            let today = Utc::now().date_naive();
            if today.month() >= 7 {
                today.year()
            } else {
                today.year() - 1
            }
        });
        if camp_year.is_some() {
            return Self { camp: None, fallback_year };
        }
        // Look for "27.12.2026 – 01.01.2027", front page first.
        let home = format!("{site}/");
        let mut ordered: Vec<&WpPost> = pages.iter().collect();
        ordered.sort_by_key(|p| p.link != home);
        let camp = ordered.iter().find_map(|p| {
            let text = html_text(&p.content.as_ref()?.rendered);
            let c = RANGE_RE.captures(&text)?;
            Some((ymd(&c, 1, 2, 3)?, ymd(&c, 4, 5, 6)?))
        });
        match camp {
            Some((a, b)) => debug!("camp runs {a} – {b}"),
            None => warn!("camp dates not found on the site, assuming the {fallback_year}/{} season", fallback_year + 1),
        }
        Self { camp, fallback_year }
    }

    fn resolve(&self, day: u32, month: u32, year: Option<i32>, what: &str) -> Option<NaiveDate> {
        if let Some(y) = year {
            return NaiveDate::from_ymd_opt(y, month, day);
        }
        let Some((first, last)) = self.camp else {
            let y = if month <= 6 { self.fallback_year + 1 } else { self.fallback_year };
            return NaiveDate::from_ymd_opt(y, month, day);
        };
        let distance = |d: NaiveDate| {
            if d < first {
                (first - d).num_days()
            } else if d > last {
                (d - last).num_days()
            } else {
                0
            }
        };
        let best = [first.year(), last.year()]
            .into_iter()
            .filter_map(|y| NaiveDate::from_ymd_opt(y, month, day))
            .min_by_key(|d| distance(*d))?;
        if distance(best) > 0 {
            warn!("\"{what}\": {day:02}.{month:02}. is outside the camp ({first} – {last}); using {best}");
        }
        Some(best)
    }
}

/// A time span as written on the site.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Span {
    /// "7:15 bis 8:30"
    Range(NaiveTime, NaiveTime),
    /// "ab 14:00" or just "19:30"
    From(NaiveTime),
    /// "bis 00:15"
    Until(NaiveTime),
}

impl Span {
    fn parse(text: &str) -> Option<Span> {
        let times: Vec<NaiveTime> = TIME_RE
            .captures_iter(text)
            .filter_map(|c| NaiveTime::from_hms_opt(c[1].parse().ok()?, c[2].parse().ok()?, 0))
            .collect();
        match times.as_slice() {
            [] => None,
            [t] if text.trim_start().to_lowercase().starts_with("bis") => Some(Span::Until(*t)),
            [t] => Some(Span::From(*t)),
            [a, b, ..] => Some(Span::Range(*a, *b)),
        }
    }

    /// Note for the description when the site gives only a start or only an end.
    fn missing_note(self) -> Option<&'static str> {
        match self {
            Span::Range(..) => None,
            Span::From(_) => Some("Ende nicht angegeben"),
            Span::Until(_) => Some("Beginn nicht angegeben"),
        }
    }

    /// Start and end on `date`. Times before ROLLOVER_HOUR are in the following night;
    /// a missing start or end is filled in with `default_len`.
    fn place(self, date: NaiveDate, default_len: TimeDelta) -> (NaiveDateTime, NaiveDateTime) {
        let at = |t: NaiveTime| {
            let day = if t.hour() < ROLLOVER_HOUR {
                date.succ_opt().unwrap_or(date)
            } else {
                date
            };
            day.and_time(t)
        };
        match self {
            Span::Range(a, b) => {
                let start = at(a);
                let mut end = at(b);
                if end < start {
                    end += TimeDelta::days(1);
                }
                (start, end)
            }
            Span::From(a) => (at(a), at(a) + default_len),
            Span::Until(b) => (at(b) - default_len, at(b)),
        }
    }
}

/// A programme tile on a day page.
#[derive(Debug, Clone)]
struct Tile {
    date: NaiveDate,
    title: String,
    when: String,
    span: Span,
    href: Option<String>,
    /// Stable per (day, title, occurrence), so calendar apps update instead of duplicating.
    uid_key: String,
}

fn day_tiles(date: NaiveDate, html: &str) -> Vec<Tile> {
    let frag = Html::parse_fragment(html);
    let mut seen: HashMap<String, u32> = HashMap::new();
    let mut out = Vec::new();
    for cta in frag.select(&CTA) {
        let title = cta.select(&CTA_TITLE).next().map(text).unwrap_or_default();
        let when = cta.select(&CTA_DESC).next().map(text).unwrap_or_default();
        // Day navigation tiles, "Angebote ansehen", "Happy New Year", … carry no time.
        let Some(span) = Span::parse(&when) else { continue };
        if title.is_empty() {
            continue;
        }
        let key = slug(&title);
        let n = {
            let n = seen.entry(key.clone()).or_insert(0);
            *n += 1;
            *n
        };
        let suffix = if n > 1 { format!("-{n}") } else { String::new() };
        out.push(Tile {
            uid_key: format!("{}-{key}{suffix}", date.format("%Y%m%d")),
            date,
            title,
            when,
            span,
            href: cta.value().attr("href").map(str::to_owned),
        });
    }
    out
}

impl Tile {
    /// True if the individual seminar/workshop events replace this tile: it links to one
    /// of them ("Outreach"), or it is a bare "Seminare"/"Workshops" placeholder pointing to
    /// the overview for a slot that has individual entries.
    fn superseded(
        &self,
        workshop_links: &HashSet<&str>,
        workshop_starts: &HashSet<NaiveDateTime>,
        default_len: TimeDelta,
    ) -> bool {
        let Some(href) = &self.href else { return false };
        if workshop_links.contains(url_key(href)) {
            return true;
        }
        let placeholder = matches!(self.title.to_lowercase().as_str(), "seminare" | "workshops");
        placeholder
            && href.contains(LISTING_PATH)
            && workshop_starts.contains(&self.span.place(self.date, default_len).0)
    }

    fn to_event(&self, page: Option<&PageDetails>, host: &str, default_len: TimeDelta) -> Event {
        let (start, end) = self.span.place(self.date, default_len);
        let mut description = Vec::new();
        if let Some(note) = self.span.missing_note() {
            description.push(format!("Zeit laut App: {} ({note})", self.when));
        }
        if let Some(text) = page.map(|p| p.description.as_str()).filter(|t| !t.is_empty()) {
            description.push(text.to_owned());
        }
        if let Some(href) = &self.href {
            description.push(href.clone());
        }
        Event {
            uid: format!("programm-{}@{host}", self.uid_key),
            summary: self.title.clone(),
            start,
            end,
            location: page.and_then(|p| p.location.clone()),
            description: description.join("\n\n"),
            url: self.href.clone(),
            categories: vec!["Programm".to_owned()],
        }
    }
}

/// Location and text of a page a programme tile links to.
#[derive(Debug, Default)]
struct PageDetails {
    location: Option<String>,
    description: String,
}

impl PageDetails {
    fn parse(html: &str) -> Self {
        let doc = Html::parse_document(html);
        let root = doc
            .select(&TEMPLATE_ROOT)
            .next()
            .unwrap_or_else(|| doc.root_element());
        let location = root.select(&LOCATION_LINK).map(text).find(|t| !t.is_empty());
        let content: Vec<ElementRef> = root.select(&POST_CONTENT).collect();
        let description = if content.is_empty() {
            blocks_text(root, &PARAGRAPHS)
        } else {
            content
                .into_iter()
                .map(|c| blocks_text(c, &TEXT_BLOCKS))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        Self { location, description }
    }
}

/// Details shown on a seminar/workshop page.
#[derive(Debug, Default)]
struct WorkshopDetails {
    title: Option<String>,
    date: Option<(u32, u32, Option<i32>)>,
    times: String,
    location: Option<String>,
    speakers: Vec<String>,
    /// Anything else in the info box, e.g. the language ("Hochdeutsch").
    extras: Vec<String>,
}

impl WorkshopDetails {
    fn parse(html: &str) -> Self {
        let doc = Html::parse_document(html);
        let root = doc
            .select(&SINGLE_POST)
            .next()
            .unwrap_or_else(|| doc.root_element());
        let mut d = Self {
            title: root.select(&H1).next().map(text).filter(|t| !t.is_empty()),
            ..Self::default()
        };
        let mut times = Vec::new();
        for widget in root.select(&ICON_LIST) {
            let t = widget
                .select(&ICON_LIST_TEXT)
                .map(text)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if t.is_empty() {
                continue;
            }
            let href = enclosing_link(widget).unwrap_or_default();
            if href.contains("post_type=location") || href.contains("/location/") {
                d.location.get_or_insert(t);
            } else if href.contains("/speaker/") {
                d.speakers.push(t);
            } else {
                let date = DATE_RE.captures(&t).and_then(|c| dmy(&c));
                let has_time = TIME_RE.is_match(&t);
                if date.is_some() && d.date.is_none() {
                    d.date = date;
                }
                if has_time {
                    times.push(t);
                } else if date.is_none() {
                    d.extras.push(t);
                }
            }
        }
        d.times = times.join(" ");
        d
    }
}

fn workshop_event(w: &WpPost, html: &str, ctx: &WorkshopContext) -> Option<Event> {
    let WorkshopContext { terms, years, host, default_len } = *ctx;
    let d = WorkshopDetails::parse(html);
    let title = d.title.clone().unwrap_or_else(|| html_text(&w.title.rendered));
    let Some((day, month, year)) = d.date else {
        warn!("\"{title}\": no date on {}, skipped", w.link);
        return None;
    };
    let Some(span) = Span::parse(&d.times) else {
        warn!("\"{title}\": no time on {}, skipped", w.link);
        return None;
    };
    let date = years.resolve(day, month, year, &title)?;
    let (start, end) = span.place(date, default_len);

    let kinds: Vec<String> = w
        .format_workshop_seminare
        .iter()
        .filter_map(|id| terms.get(id).cloned())
        .collect();
    let summary = match kinds.first() {
        Some(kind) => format!("{kind}: {title}"),
        None => title.clone(),
    };

    let mut description = Vec::new();
    let facts: Vec<&str> = kinds
        .iter()
        .chain(&d.speakers)
        .chain(&d.extras)
        .map(String::as_str)
        .collect();
    if !facts.is_empty() {
        description.push(facts.join(" · "));
    }
    if let Some(note) = span.missing_note() {
        description.push(format!("Zeit laut App: {} ({note})", d.times));
    }
    let body = w
        .content
        .as_ref()
        .map(|c| html_text_blocks(&c.rendered))
        .unwrap_or_default();
    if !body.is_empty() {
        description.push(body);
    }
    description.push(w.link.clone());

    Some(Event {
        uid: workshop_uid(w.id, host),
        summary,
        start,
        end,
        location: d.location,
        description: description.join("\n\n"),
        url: Some(w.link.clone()),
        categories: if kinds.is_empty() {
            vec!["Seminare & Workshops".to_owned()]
        } else {
            kinds
        },
    })
}

/// URL without query, fragment and trailing slash, for comparing links.
fn url_key(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/')
}

fn enclosing_link(el: ElementRef) -> Option<String> {
    el.ancestors()
        .filter_map(ElementRef::wrap)
        .find(|a| a.value().name() == "a")?
        .value()
        .attr("href")
        .map(str::to_owned)
}

/// Text of an element with whitespace collapsed (entities are decoded by the parser).
fn text(el: ElementRef) -> String {
    el.text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Like `text`, but `<br>` becomes a line break.
fn block_text(el: ElementRef) -> String {
    let mut raw = String::new();
    for node in el.descendants() {
        match node.value() {
            Node::Text(t) => raw.push_str(t),
            Node::Element(e) if e.name() == "br" => raw.push('\u{2028}'),
            _ => {}
        }
    }
    raw.split('\u{2028}')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Text of the blocks matching `blocks` inside `el`, one paragraph each.
fn blocks_text(el: ElementRef, blocks: &Selector) -> String {
    el.select(blocks)
        .map(block_text)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn html_text(fragment: &str) -> String {
    text(Html::parse_fragment(fragment).root_element())
}

/// Text of an HTML fragment, one paragraph per block element.
fn html_text_blocks(fragment: &str) -> String {
    let frag = Html::parse_fragment(fragment);
    let blocks = blocks_text(frag.root_element(), &TEXT_BLOCKS);
    if blocks.is_empty() {
        text(frag.root_element())
    } else {
        blocks
    }
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.to_lowercase().chars() {
        match ch {
            'ä' => out.push_str("ae"),
            'ö' => out.push_str("oe"),
            'ü' => out.push_str("ue"),
            'ß' => out.push_str("ss"),
            c if c.is_ascii_alphanumeric() => out.push(c),
            _ if !out.is_empty() && !out.ends_with('-') => out.push('-'),
            _ => {}
        }
    }
    out.trim_end_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }
    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_time(t(h, mi))
    }
    fn hour() -> TimeDelta {
        TimeDelta::minutes(60)
    }

    #[test]
    fn parses_time_spans() {
        assert_eq!(Span::parse("7:15 bis 8:30"), Some(Span::Range(t(7, 15), t(8, 30))));
        assert_eq!(Span::parse("ab 14:00"), Some(Span::From(t(14, 0))));
        assert_eq!(Span::parse("19:30"), Some(Span::From(t(19, 30))));
        assert_eq!(Span::parse("bis 00:15"), Some(Span::Until(t(0, 15))));
        assert_eq!(Span::parse("14:00 bis 15:00 Uhr"), Some(Span::Range(t(14, 0), t(15, 0))));
        assert_eq!(Span::parse("Angebote ansehen"), None);
        assert_eq!(Span::parse("27"), None);
    }

    #[test]
    fn places_spans_across_midnight() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        assert_eq!(
            Span::parse("bis 00:15").unwrap().place(day, hour()),
            (dt(2026, 12, 28, 23, 15), dt(2026, 12, 29, 0, 15))
        );
        assert_eq!(
            Span::parse("ab 01:30").unwrap().place(day, hour()),
            (dt(2026, 12, 29, 1, 30), dt(2026, 12, 29, 2, 30))
        );
        assert_eq!(
            Span::parse("22:00 bis 23:00").unwrap().place(day, hour()),
            (dt(2026, 12, 28, 22, 0), dt(2026, 12, 28, 23, 0))
        );
    }

    #[test]
    fn resolves_years_around_new_year() {
        let r = YearResolver {
            camp: Some((
                NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
                NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
            )),
            fallback_year: 2000,
        };
        assert_eq!(r.resolve(28, 12, None, ""), NaiveDate::from_ymd_opt(2026, 12, 28));
        assert_eq!(r.resolve(1, 1, None, ""), NaiveDate::from_ymd_opt(2027, 1, 1));
        let r = YearResolver { camp: None, fallback_year: 2026 };
        assert_eq!(r.resolve(1, 1, None, ""), NaiveDate::from_ymd_opt(2027, 1, 1));
        assert_eq!(r.resolve(31, 12, None, ""), NaiveDate::from_ymd_opt(2026, 12, 31));
    }

    const DAY_HTML: &str = r#"
      <a class="elementor-cta" href="https://x/27-12/"><div class="elementor-cta__content">
        <div class="elementor-cta__title"> So </div><h2 class="elementor-cta__description"> 27 </h2></div></a>
      <a class="elementor-cta" href="https://x/essen/"><div class="elementor-cta__content">
        <h2 class="elementor-cta__title"> Frühstück </h2><div class="elementor-cta__description"> 7:15 bis 8:30 </div></div></a>
      <a class="elementor-cta" href="https://x/seminare-und-workshops?a=1&#038;b=2"><div class="elementor-cta__content">
        <h2 class="elementor-cta__title">Seminare</h2><div class="elementor-cta__description">11:00 bis 11:50</div></div></a>
      <a class="elementor-cta" href="https://x/seminare-und-workshops?c=3"><div class="elementor-cta__content">
        <h2 class="elementor-cta__title">Seminare</h2><div class="elementor-cta__description">ab 14:00</div></div></a>
      <a class="elementor-cta" href="https://x/workshop-seminar/outreach-4/"><div class="elementor-cta__content">
        <h2 class="elementor-cta__title">Outreach</h2><div class="elementor-cta__description">ab 14:00</div></div></a>
      <a class="elementor-cta" href="https://x/seminare-und-workshops?d=4"><div class="elementor-cta__content">
        <h2 class="elementor-cta__title">Workshops &amp; Speeddating</h2><div class="elementor-cta__description">ab 16:00</div></div></a>
      <div class="elementor-cta"><div class="elementor-cta__content">
        <h2 class="elementor-cta__title">Nachtruhe</h2><div class="elementor-cta__description">ab 23:30</div></div></div>
      <a class="elementor-cta" href="https://x/freizeit/"><div class="elementor-cta__content">
        <h2 class="elementor-cta__title">Freizeit</h2><div class="elementor-cta__description">Angebote ansehen</div></div></a>"#;

    #[test]
    fn extracts_programme_tiles() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let tiles = day_tiles(day, DAY_HTML);
        let keys: Vec<_> = tiles.iter().map(|t| (t.title.as_str(), t.uid_key.as_str())).collect();
        assert_eq!(
            keys,
            [
                ("Frühstück", "20261228-fruehstueck"),
                ("Seminare", "20261228-seminare"),
                ("Seminare", "20261228-seminare-2"),
                ("Outreach", "20261228-outreach"),
                ("Workshops & Speeddating", "20261228-workshops-speeddating"),
                ("Nachtruhe", "20261228-nachtruhe"),
            ]
        );
        assert_eq!(tiles[1].href.as_deref(), Some("https://x/seminare-und-workshops?a=1&b=2"));
        assert_eq!(tiles[5].href, None);

        let ev = tiles[0].to_event(None, "x", hour());
        assert_eq!((ev.start, ev.end), (dt(2026, 12, 28, 7, 15), dt(2026, 12, 28, 8, 30)));
        assert_eq!(ev.uid, "programm-20261228-fruehstueck@x");
        assert_eq!(ev.description, "https://x/essen/");
        let ev = tiles[3].to_event(None, "x", hour());
        assert!(ev.description.starts_with("Zeit laut App: ab 14:00 (Ende nicht angegeben)"));
    }

    #[test]
    fn drops_tiles_replaced_by_workshops() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let tiles = day_tiles(day, DAY_HTML);
        let links: HashSet<&str> = ["https://x/workshop-seminar/outreach-4"].into();
        let starts: HashSet<NaiveDateTime> = [dt(2026, 12, 28, 11, 0), dt(2026, 12, 28, 16, 0)].into();
        let kept: Vec<_> = tiles
            .iter()
            .filter(|t| !t.superseded(&links, &starts, hour()))
            .map(|t| t.uid_key.as_str())
            .collect();
        // 11:00 "Seminare" has individual seminars; 14:00 has none yet; "Workshops &
        // Speeddating" says more than the workshops alone; Outreach is a workshop post.
        assert_eq!(
            kept,
            [
                "20261228-fruehstueck",
                "20261228-seminare-2",
                "20261228-workshops-speeddating",
                "20261228-nachtruhe",
            ]
        );
    }

    #[test]
    fn extracts_linked_page_details() {
        let html = r#"<html><body><div class="customheader"><a href="https://x/help/">?</a></div>
          <div data-elementor-type="single-page">
            <h1 class="elementor-heading-title">Staff Celebration</h1>
            <a href="https://x/location/halle-1-eg-galerie-nord/"><div class="elementor-widget-icon-list"><ul>
              <li><span class="elementor-icon-list-text">Halle 1 | EG | Galerie Nord</span></li></ul></div></a>
            <div class="elementor-widget-theme-post-content"><div class="elementor-widget-container">
              <p>Dein Ort zum Auftanken! <br>In einem kurzen Gottesdienst.</p>
              <h2>Jeweils 09:45 Uhr – 10:15 Uhr</h2>
              <p><strong>28.12: </strong>JAHWE<br><strong>29.12:</strong> BARMHERZIG</p>
              <p></p>
            </div></div>
          </div></body></html>"#;
        let d = PageDetails::parse(html);
        assert_eq!(d.location.as_deref(), Some("Halle 1 | EG | Galerie Nord"));
        assert_eq!(
            d.description,
            "Dein Ort zum Auftanken!\nIn einem kurzen Gottesdienst.\n\n\
             Jeweils 09:45 Uhr – 10:15 Uhr\n\n28.12: JAHWE\n29.12: BARMHERZIG"
        );
    }

    const WORKSHOP_HTML: &str = r#"<html><body><div class="customheader"><a href="/help/">?</a></div>
          <div data-elementor-type="single-post">
            <h1 class="elementor-heading-title">HOW TO FRIEND &#8211; Freundschaft</h1>
            <a href="https://x/?post_type=location&#038;p=11508"><div class="elementor-widget-icon-list"><ul>
              <li><span class="elementor-icon-list-text">Halle 2 | 2. OG | Bereich D</span></li></ul></div></a>
            <a href="https://x/speaker/dan/"><div class="elementor-widget-icon-list"><ul>
              <li><span class="elementor-icon-list-text">Dan Nüesch</span></li></ul></div></a>
            <div class="elementor-widget-icon-list"><ul><li><span class="elementor-icon-list-text">Hochdeutsch</span></li></ul></div>
            <div class="elementor-widget-icon-list"><ul><li><span class="elementor-icon-list-text">28.12. </span></li></ul></div>
            <div class="elementor-widget-icon-list"><ul>
              <li><span class="elementor-icon-list-text">14:00 bis</span></li>
              <li><span class="elementor-icon-list-text">15:00 Uhr</span></li></ul></div>
          </div></body></html>"#;

    #[test]
    fn extracts_workshop_details() {
        let d = WorkshopDetails::parse(WORKSHOP_HTML);
        assert_eq!(d.title.as_deref(), Some("HOW TO FRIEND – Freundschaft"));
        assert_eq!(d.location.as_deref(), Some("Halle 2 | 2. OG | Bereich D"));
        assert_eq!(d.speakers, ["Dan Nüesch"]);
        assert_eq!(d.extras, ["Hochdeutsch"]);
        assert_eq!(d.date, Some((28, 12, None)));
        assert_eq!(Span::parse(&d.times), Some(Span::Range(t(14, 0), t(15, 0))));
    }

    #[test]
    fn workshops_in_one_slot_are_separate_and_survive_a_failed_page() {
        let post = |id: u64| WpPost {
            id,
            link: format!("https://x/workshop-seminar/{id}/"),
            title: Rendered { rendered: format!("Workshop {id}") },
            content: None,
            format_workshop_seminare: vec![103],
        };
        let posts = [post(1), post(2)];
        let terms: HashMap<u64, String> = [(103, "Seminar".to_owned())].into();
        let years = YearResolver { camp: None, fallback_year: 2026 };
        let ctx = WorkshopContext { terms: &terms, years: &years, host: "x", default_len: hour() };
        let ok = || Ok(WORKSHOP_HTML.to_owned());
        let failed = || Err(anyhow::anyhow!("GET https://x/workshop-seminar/2/: 520"));
        let uids = |events: &[Event]| events.iter().map(|e| e.uid.clone()).collect::<Vec<_>>();

        // Two posts in the same slot (same page content here) are two events.
        let (first, problems) = collect_workshops(&posts, vec![ok(), ok()], &ctx, &HashMap::new()).unwrap();
        assert_eq!(uids(&first), ["workshop-1@x", "workshop-2@x"]);
        assert!(first.iter().all(|e| e.start == dt(2026, 12, 28, 14, 0)));
        assert!(problems.is_empty());

        // Page 2 fails: its event from the previous refresh stays.
        let previous: HashMap<String, Event> = first.iter().map(|e| (e.uid.clone(), e.clone())).collect();
        let (second, problems) = collect_workshops(&posts, vec![ok(), failed()], &ctx, &previous).unwrap();
        assert_eq!(uids(&second), ["workshop-1@x", "workshop-2@x"]);
        assert_eq!(problems, ["GET https://x/workshop-seminar/2/: 520; kept the previous version"]);

        // Nothing to fall back on (e.g. right after a restart): left out for now.
        let (third, problems) = collect_workshops(&posts, vec![ok(), failed()], &ctx, &HashMap::new()).unwrap();
        assert_eq!(uids(&third), ["workshop-1@x"]);
        assert!(problems[0].ends_with("left out until it loads"));

        // No page loads at all: the refresh fails and the cached calendar is served.
        assert!(collect_workshops(&posts, vec![failed(), failed()], &ctx, &previous).is_err());
    }

    #[test]
    fn slugs_are_ascii() {
        assert_eq!(slug("Ü18 Lounge"), "ue18-lounge");
        assert_eq!(slug("Workshops & Speeddating"), "workshops-speeddating");
        assert_eq!(slug("Speaker's Heart"), "speaker-s-heart");
    }

    #[test]
    fn compares_links_without_query_or_slash() {
        assert_eq!(url_key("https://x/a/?b=1#c"), "https://x/a");
        assert_eq!(url_key("https://x/a"), "https://x/a");
    }
}
