//! Minimal RFC 5545 writer: escaping, 75-octet line folding, CRLF line endings.
//! Times are converted from Europe/Zurich to UTC so no VTIMEZONE block is needed.

use chrono::{DateTime, NaiveDateTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Europe::Zurich;

use crate::{scrape::Event, Config};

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
    prop(&mut out, "X-WR-TIMEZONE", "Europe/Zurich");
    prop(&mut out, "REFRESH-INTERVAL;VALUE=DURATION", &refresh);
    prop(&mut out, "X-PUBLISHED-TTL", &refresh);
    for ev in events {
        prop(&mut out, "BEGIN", "VEVENT");
        prop(&mut out, "UID", &escape(&ev.uid));
        prop(&mut out, "DTSTAMP", &dtstamp);
        prop(&mut out, "DTSTART", &utc(ev.start));
        prop(&mut out, "DTEND", &utc(ev.end));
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

/// Local Zurich time as an iCalendar UTC timestamp.
fn utc(local: NaiveDateTime) -> String {
    Zurich
        .from_local_datetime(&local)
        .earliest()
        // Inside the spring DST gap the wall-clock time does not exist; use the hour after.
        .or_else(|| Zurich.from_local_datetime(&(local + TimeDelta::hours(1))).earliest())
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&local))
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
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
    fn converts_zurich_to_utc() {
        let winter = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap().and_hms_opt(14, 0, 0).unwrap();
        assert_eq!(utc(winter), "20261228T130000Z");
        let summer = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap().and_hms_opt(14, 0, 0).unwrap();
        assert_eq!(utc(summer), "20260701T120000Z");
    }
}
