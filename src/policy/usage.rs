//! How long each directory had a normal slot in the last hour, from log rows and running jobs.

use std::collections::HashMap;

use crate::model::DirKey;

pub const WINDOW_SECONDS: f64 = 3600.0;

/// One stretch of one job in a slot, in seconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub start: f64,
    pub end: f64,
    pub dir: DirKey,
    pub slot: i64,
}

impl Span {
    /// The span of a finished normal job, from its log line. Any other line, whole or half, gives `None`.
    ///
    /// ```
    /// let line = br#"{"at": 1000, "lane": "normal", "dir": "app", "ran": 40.5, "slot": 1}"#;
    /// let span = heavy::policy::usage::Span::from_log_line(line).unwrap();
    /// assert_eq!((span.start, span.end, span.slot), (959.5, 1000.0, 1));
    /// ```
    pub fn from_log_line(line: &[u8]) -> Option<Self> {
        // Most lines are of the short lane, and reading them as JSON is the slow part.
        if !line.windows(6).any(|window| window == b"normal") {
            return None;
        }
        let row: serde_json::Value = serde_json::from_slice(line).ok()?;
        if row.get("lane")?.as_str()? != "normal" {
            return None;
        }
        let end = row.get("at")?.as_f64()?;
        let ran = row.get("ran")?.as_f64()?;
        let slot = row.get("slot")?;
        Some(Self {
            start: end - ran,
            end,
            dir: DirKey::of(row.get("dir")?.as_str()?.as_bytes()),
            slot: slot.as_i64().or_else(|| slot.as_f64().map(|number| number as i64))?,
        })
    }
}

/// Sums the spans per directory, inside the last hour, counting a moment of one slot once per directory:
/// a nested job's time is also its outer job's.
pub fn seconds_per_directory(mut spans: Vec<Span>, now: f64) -> HashMap<DirKey, f64> {
    for span in &mut spans {
        let end = span.end.min(now);
        (span.start, span.end) = (span.start + (end - span.end), end);
    }
    spans.sort_by(|a, b| {
        a.start.total_cmp(&b.start).then(a.end.total_cmp(&b.end)).then(a.dir.cmp(&b.dir)).then(a.slot.cmp(&b.slot))
    });
    let mut used: HashMap<DirKey, f64> = HashMap::new();
    let mut counted_until: HashMap<(DirKey, i64), f64> = HashMap::new();
    for span in spans {
        let counted = counted_until.get(&(span.dir, span.slot)).copied().unwrap_or(0.0);
        let start = span.start.max(now - WINDOW_SECONDS).max(counted);
        if span.end > start {
            *used.entry(span.dir).or_default() += span.end - start;
            counted_until.insert((span.dir, span.slot), span.end);
        }
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 100_000.0;

    fn span(dir: &str, ended_ago: f64, ran: f64, slot: i64) -> Span {
        Span { start: NOW - ended_ago - ran, end: NOW - ended_ago, dir: DirKey::of(dir.as_bytes()), slot }
    }

    fn used(spans: Vec<Span>, dir: &str) -> f64 {
        seconds_per_directory(spans, NOW).get(&DirKey::of(dir.as_bytes())).copied().unwrap_or(0.0)
    }

    #[test]
    fn only_the_last_hour_counts() {
        let spans = vec![span("a", 0.0, 900.0, 0), span("b", 3000.0, 900.0, 0), span("c", 3700.0, 9000.0, 0)];
        assert_eq!(used(spans.clone(), "a"), 900.0);
        assert_eq!(used(spans.clone(), "b"), 600.0);
        assert_eq!(used(spans, "c"), 0.0);
    }

    #[test]
    fn a_nested_jobs_time_counts_once_per_slot() {
        let spans = vec![span("nests", 0.0, 500.0, 0), span("nests", 1.0, 490.0, 0), span("nests", 0.0, 100.0, 1)];
        assert_eq!(used(spans, "nests"), 600.0);
    }

    #[test]
    fn a_row_from_the_future_ends_now() {
        let spans = vec![Span { start: NOW + 50.0, end: NOW + 60.0, dir: DirKey::of(b"a"), slot: 0 }];
        assert_eq!(used(spans, "a"), 10.0);
    }

    #[test]
    fn odd_log_lines_give_no_span() {
        let deep = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
        for line in [
            "half a line",
            "[]",
            "7",
            r#"{"lane": "normal", "at": 5, "ran": 1, "dir": null, "slot": 0}"#,
            r#"{"lane": "normal", "at": 5, "ran": 1, "dir": "a", "slot": []}"#,
            r#"{"lane": "normal", "at": 5, "ran": null, "dir": "a", "slot": 0}"#,
            r#"{"lane": "normal", "at": 1e999, "ran": 1, "dir": "a", "slot": 0}"#,
            r#"{"lane": "short", "at": 5, "ran": 1, "dir": "normal", "slot": 0}"#,
            r#"{"lane": "lost", "at": 5, "dir": "normal", "slot": 0}"#,
            deep.as_str(),
        ] {
            assert_eq!(Span::from_log_line(line.as_bytes()), None, "{}", &line[..line.len().min(60)]);
        }
    }

    #[test]
    fn a_row_of_any_version_gives_its_span() {
        let old = br#"{"at": 1000, "lane": "normal", "job": "x", "dir": "a", "waited": 0, "ran": 30, "exit": 0, "cut": false, "slot": 2, "beside": 0}"#;
        let new = br#"{"at":1000,"lane":"normal","job":"x","key":"00000000","dir":"a","waited":0.0,"ran":30.0,"exit":0,"cut":false,"slot":2,"beside":0,"st":970.0,"v":1}"#;
        let expected = Span { start: 970.0, end: 1000.0, dir: DirKey::of(b"a"), slot: 2 };
        assert_eq!(Span::from_log_line(old), Some(expected));
        assert_eq!(Span::from_log_line(new), Some(expected));
    }
}
