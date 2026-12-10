//! Minimal RFC 5545 writer: escaping, 75-octet line folding, CRLF line endings.
//! Event times are written in Europe/Zurich local time (`DTSTART;TZID=Europe/Zurich:…`),
//! as on the site, with the matching VTIMEZONE definition.

use chrono::{DateTime, NaiveDateTime, Utc};

use crate::{scrape::Event, Config};

const TZID: &str = "Europe/Zurich";

/// Europe/Zurich since 1996 (EU rules): CEST from the last Sunday in March 02:00,
/// CET from the last Sunday in October 03:00.
const VTIMEZONE: &[(&str, &str)] = &[
    ("BEGIN", "VTIMEZONE"),
    ("TZID", TZID),
    ("X-LIC-LOCATION", TZID),
    ("BEGIN", "DAYLIGHT"),
    ("TZOFFSETFROM", "+0100"),
    ("TZOFFSETTO", "+0200"),
    ("TZNAME", "CEST"),
    ("DTSTART", "19700329T020000"),
    ("RRULE", "FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU"),
    ("END", "DAYLIGHT"),
    ("BEGIN", "STANDARD"),
    ("TZOFFSETFROM", "+0200"),
    ("TZOFFSETTO", "+0100"),
    ("TZNAME", "CET"),
    ("DTSTART", "19701025T030000"),
    ("RRULE", "FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU"),
    ("END", "STANDARD"),
    ("END", "VTIMEZONE"),
];

pub fn render(events: &[Event], cfg: &Config, stamp: DateTime<Utc>) -> String {
    let mut out = String::with_capacity(512 + events.len() * 700);
    let refresh = format!("PT{}M", (cfg.ttl.as_secs() / 60).max(1));
    let dtstamp = stamp.format("%Y%m%dT%H%M%SZ").to_string();

    prop(&mut out, "BEGIN", "VCALENDAR");
    prop(&mut out, "VERSION", "2.0");
    prop(&mut out, "PRODID", "-//praisecamp-ics//DE");
    prop(&mut out, "CALSCALE", "GREGORIAN");
    prop(&mut out, "METHOD", "PUBLISH");
    prop(&mut out, "X-WR-CALNAME", &escape(&cfg.calendar_name));
    prop(&mut out, "X-WR-CALDESC", &escape(&format!("Programm, Seminare und Workshops von {}", cfg.site)));
    prop(&mut out, "X-WR-TIMEZONE", TZID);
    prop(&mut out, "REFRESH-INTERVAL;VALUE=DURATION", &refresh);
    prop(&mut out, "X-PUBLISHED-TTL", &refresh);
    for (name, value) in VTIMEZONE {
        prop(&mut out, name, value);
    }
    let start_name = format!("DTSTART;TZID={TZID}");
    let end_name = format!("DTEND;TZID={TZID}");
    for ev in events {
        prop(&mut out, "BEGIN", "VEVENT");
        prop(&mut out, "UID", &escape(&ev.uid));
        // DTSTAMP is always UTC (RFC 5545 3.8.7.2).
        prop(&mut out, "DTSTAMP", &dtstamp);
        prop(&mut out, &start_name, &local(ev.start));
        prop(&mut out, &end_name, &local(ev.end));
        prop(&mut out, "SUMMARY", &escape(&ev.summary));
        if let Some(location) = &ev.location {
            prop(&mut out, "LOCATION", &escape(location));
        }
        if !ev.description.is_empty() {
            prop(&mut out, "DESCRIPTION", &escape(&ev.description));
        }
        if let Some(url) = &ev.url {
            prop(&mut out, "URL", &url.replace(['\r', '\n'], ""));
        }
        if !ev.categories.is_empty() {
            let cats: Vec<String> = ev.categories.iter().map(|c| escape(c)).collect();
            prop(&mut out, "CATEGORIES", &cats.join(","));
        }
        prop(&mut out, "END", "VEVENT");
    }
    prop(&mut out, "END", "VCALENDAR");
    out
}

/// Zurich wall-clock time as an iCalendar local date-time (used with `TZID`).
fn local(time: NaiveDateTime) -> String {
    time.format("%Y%m%dT%H%M%S").to_string()
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Writes `NAME:value`, folded so that no line exceeds 75 octets.
fn prop(out: &mut String, name: &str, value: &str) {
    let mut width = 0;
    for c in name.chars().chain([':']).chain(value.chars()) {
        let len = c.len_utf8();
        if width + len > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(c);
        width += len;
    }
    out.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn folds_long_lines_on_char_boundaries() {
        let mut out = String::new();
        let value = "Grüezi mitenand, ".repeat(20);
        prop(&mut out, "DESCRIPTION", &escape(&value));
        let lines: Vec<&str> = out.trim_end_matches("\r\n").split("\r\n").collect();
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| l.len() <= 75));
        assert!(lines[1..].iter().all(|l| l.starts_with(' ')));
        let unfolded: String = lines.iter().enumerate().map(|(i, l)| if i == 0 { *l } else { &l[1..] }).collect();
        assert_eq!(unfolded, format!("DESCRIPTION:{}", escape(&value)));
    }

    #[test]
    fn escapes_text() {
        assert_eq!(escape("a,b;c\\d\ne"), "a\\,b\\;c\\\\d\\ne");
    }

    #[test]
    fn writes_zurich_local_times() {
        let at = |h| NaiveDate::from_ymd_opt(2026, 12, 28).unwrap().and_hms_opt(h, 0, 0).unwrap();
        let event = |uid: &str| Event {
            uid: uid.to_owned(),
            summary: "Seminar: HOW TO FRIEND".to_owned(),
            start: at(14),
            end: at(15),
            location: None,
            description: String::new(),
            url: None,
            categories: vec![],
        };
        let cfg = Config {
            listen: "127.0.0.1:1234".parse().unwrap(),
            site: "https://x".to_owned(),
            ttl: std::time::Duration::from_secs(900),
            retry_after: std::time::Duration::from_secs(120),
            max_wait: std::time::Duration::from_secs(10),
            default_duration_min: 60,
            cache_file: None,
            camp_year: None,
            calendar_name: "PraiseCamp".to_owned(),
        };
        let stamp = DateTime::parse_from_rfc3339("2026-12-10T17:00:00Z").unwrap().with_timezone(&Utc);
        let ics = render(&[event("a@x"), event("b@x")], &cfg, stamp);
        let lines: Vec<&str> = ics.split("\r\n").collect();

        assert_eq!(lines.iter().filter(|l| **l == "BEGIN:VTIMEZONE").count(), 1);
        assert!(lines.contains(&"TZID:Europe/Zurich"));
        // Both events in the same slot, at 14:00 Zurich time, not 13:00 UTC.
        assert_eq!(lines.iter().filter(|l| **l == "DTSTART;TZID=Europe/Zurich:20261228T140000").count(), 2);
        assert_eq!(lines.iter().filter(|l| **l == "DTEND;TZID=Europe/Zurich:20261228T150000").count(), 2);
        assert!(lines.contains(&"DTSTAMP:20261210T170000Z"));
        // The time zone is defined before the first event uses it.
        let tz = lines.iter().position(|l| *l == "END:VTIMEZONE").unwrap();
        assert!(tz < lines.iter().position(|l| *l == "BEGIN:VEVENT").unwrap());
    }
}
