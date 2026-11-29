//! Time helpers. Timestamps are unix seconds (UTC); the business has a fixed UTC offset in minutes.

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, TimeZone, Utc};
use serde::Deserialize;

pub fn now() -> i64 {
    Utc::now().timestamp()
}

fn offset(tz_min: i64) -> FixedOffset {
    FixedOffset::east_opt((tz_min * 60) as i32).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
}

pub fn to_local(ts: i64, tz_min: i64) -> DateTime<FixedOffset> {
    offset(tz_min).timestamp_opt(ts, 0).single().unwrap_or_else(|| offset(0).timestamp_opt(0, 0).unwrap())
}

/// "29 Nov 2026 14:05" (month in the current request's language)
pub fn fmt_dt(ts: i64, tz_min: i64) -> String {
    localize(to_local(ts, tz_min).format("%d %b %Y %H:%M").to_string(), &crate::i18n::current())
}
/// Month and weekday abbreviations in the given language ("ms" turns "Nov"/"Mon" into "Nov"/"Isn").
pub fn localize(s: String, lang: &str) -> String {
    if lang != "ms" {
        return s;
    }
    const MAP: &[(&str, &str)] = &[
        ("Mar", "Mac"), ("May", "Mei"), ("Aug", "Ogo"), ("Oct", "Okt"), ("Dec", "Dis"),
        ("Mon", "Isn"), ("Tue", "Sel"), ("Wed", "Rab"), ("Thu", "Kha"), ("Fri", "Jum"), ("Sat", "Sab"), ("Sun", "Ahd"),
        ("Week of", "Minggu bermula"),
    ];
    MAP.iter().fold(s, |acc, (en, ms)| acc.replace(en, ms))
}


/// "2026-11-29"
pub fn fmt_date(ts: i64, tz_min: i64) -> String {
    to_local(ts, tz_min).format("%Y-%m-%d").to_string()
}

pub fn local_date(ts: i64, tz_min: i64) -> NaiveDate {
    to_local(ts, tz_min).date_naive()
}

/// Unix timestamp of local midnight at the start of `d`.
pub fn day_start(d: NaiveDate, tz_min: i64) -> i64 {
    let naive = d.and_hms_opt(0, 0, 0).unwrap();
    naive.and_utc().timestamp() - tz_min * 60
}

/// Hours and minutes from seconds: "7:05"
pub fn fmt_duration(secs: i64) -> String {
    let m = secs.max(0) / 60;
    format!("{}:{:02}", m / 60, m % 60)
}

/// Query parameters shared by reports and history screens.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RangeQuery {
    pub from: Option<String>,
    pub to: Option<String>,
    pub store: Option<String>,
    pub employee: Option<String>,
    /// day | week | month (grouping for summary reports)
    pub period: Option<String>,
    pub search: Option<String>,
    pub page: Option<i64>,
}

impl RangeQuery {
    pub fn store_id(&self) -> Option<i64> {
        self.store.as_deref().and_then(|s| s.parse().ok())
    }
    pub fn employee_id(&self) -> Option<i64> {
        self.employee.as_deref().and_then(|s| s.parse().ok())
    }
    pub fn period(&self) -> &str {
        match self.period.as_deref() {
            Some("week") => "week",
            Some("month") => "month",
            _ => "day",
        }
    }
    pub fn search(&self) -> &str {
        self.search.as_deref().map(str::trim).unwrap_or("")
    }
    pub fn page(&self) -> i64 {
        self.page.unwrap_or(0).max(0)
    }
}

/// An inclusive local-date range and the matching [start, end) unix interval.
#[derive(Debug, Clone, Copy)]
pub struct Range {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub start: i64,
    pub end: i64,
}

impl Range {
    /// Defaults to the last 7 days including today.
    pub fn from_query(q: &RangeQuery, tz_min: i64) -> Range {
        let today = local_date(now(), tz_min);
        let parse = |s: &Option<String>| s.as_deref().and_then(|v| NaiveDate::parse_from_str(v, "%Y-%m-%d").ok());
        let to = parse(&q.to).unwrap_or(today);
        let from = parse(&q.from).unwrap_or(to - Duration::days(6));
        let (from, to) = if from > to { (to, from) } else { (from, to) };
        Range { from, to, start: day_start(from, tz_min), end: day_start(to + Duration::days(1), tz_min) }
    }

    pub fn from_str(&self) -> String {
        self.from.format("%Y-%m-%d").to_string()
    }
    pub fn to_str(&self) -> String {
        self.to.format("%Y-%m-%d").to_string()
    }
}

/// Start date of the period bucket that `d` falls in (weeks start on Monday).
pub fn bucket_start(d: NaiveDate, period: &str) -> NaiveDate {
    match period {
        "week" => d - Duration::days(d.weekday().num_days_from_monday() as i64),
        "month" => NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap(),
        _ => d,
    }
}

/// Label for a bucket: "29 Nov", "Week of 23 Nov", "Nov 2026"
pub fn bucket_label(d: NaiveDate, period: &str) -> String {
    let s = match period {
        "week" => format!("Week of {}", d.format("%d %b")),
        "month" => d.format("%b %Y").to_string(),
        _ => d.format("%a %d %b").to_string(),
    };
    localize(s, &crate::i18n::current())
}
