//! `dreamd report`: repeat failures per cluster, before and after a lesson
//! (DMD-127).
//!
//! Read only. Takes no project writer lock, needs no daemon and makes no
//! network call, so it runs while `dreamd watch` serves the project. The one
//! file it can write is the `--share` salt under `.agent/.dreamd/report/`,
//! on the first `--share`. The metric is in `docs/report.md`; the numbers come
//! from [`dreamd_core::report`].

use std::io::{self, Write};
use std::path::Path;

use chrono::{DateTime, NaiveDate, Utc};
use dreamd_core::report::{self, Pool, Report, Row, Settings};
use dreamd_core::{AgentRoot, LayoutError};

use crate::commands::recall::escape_controls;

/// Why a `dreamd report` run failed.
#[derive(Debug)]
pub enum ReportError {
    /// No `.agent/` store found walking up from `cwd`.
    NotFound,
    /// A store file, or the salt, could not be read or written.
    Io(io::Error),
}

impl From<io::Error> for ReportError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for ReportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found. Run `dreamd init` first."),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReportError {}

/// How to print the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    /// JSON with hashed cluster keys and no project name.
    Share,
}

/// `--window`: `28d`, `4w` or a bare number of days, 1 to 365.
pub fn parse_window(s: &str) -> Result<u32, String> {
    let s = s.trim();
    let (digits, mult) = if let Some(d) = s.strip_suffix('d') {
        (d, 1)
    } else if let Some(w) = s.strip_suffix('w') {
        (w, 7)
    } else {
        (s, 1)
    };
    let n: u32 = digits
        .parse()
        .map_err(|_| format!("`{s}` is not a window; use a number of days such as 28d"))?;
    let days = n.saturating_mul(mult);
    if (1..=365).contains(&days) {
        Ok(days)
    } else {
        Err(format!("window must be 1 to 365 days, got {days}"))
    }
}

/// `--since`: `YYYY-MM-DD` (midnight UTC) or an RFC 3339 time.
pub fn parse_since(s: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map(|d| d.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc())
        .map_err(|_| format!("`{s}` is not a date; use YYYY-MM-DD"))
}

/// `--min-pain`: 0 to 10.
pub fn parse_min_pain(s: &str) -> Result<f32, String> {
    match s.parse::<f32>() {
        Ok(v) if (0.0..=10.0).contains(&v) => Ok(v),
        _ => Err(format!("`{s}` is not a pain level from 0 to 10")),
    }
}

/// `dreamd report` entry point.
pub fn run(
    cwd: &Path,
    settings: &Settings,
    format: Format,
    now: DateTime<Utc>,
    out: &mut dyn Write,
) -> Result<(), ReportError> {
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => return Err(ReportError::NotFound),
    };
    let report = report::build(&root, settings, now)?;
    match format {
        Format::Text => out.write_all(render_text(&report).as_bytes())?,
        Format::Json => writeln!(out, "{}", to_json(&report)?)?,
        Format::Share => {
            let salt = report::load_or_create_salt(&root, |buf| {
                getrandom::getrandom(buf).map_err(|e| io::Error::other(e.to_string()))
            })?;
            writeln!(out, "{}", to_json(&report::to_share(&report, &salt))?)?;
        }
    }
    Ok(())
}

fn to_json(report: &Report) -> io::Result<String> {
    serde_json::to_string_pretty(report).map_err(io::Error::other)
}

fn pct(v: Option<f64>) -> String {
    match v {
        Some(v) => format!("{v:+.0}%"),
        None => "n/a".to_string(),
    }
}

fn rate(per_week: f64, count: u64) -> String {
    format!("{per_week:.1} ({count})")
}

/// The human output: settings, lesson clusters, the comparison group pooled,
/// the headline, and what was left out. Every rate is followed by its raw
/// count in parentheses.
#[must_use]
pub fn render_text(report: &Report) -> String {
    let s = &report.settings;
    let harnesses = if s.harnesses.is_empty() {
        "all".to_string()
    } else {
        s.harnesses
            .iter()
            .map(|h| escape_controls(h))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut out = format!(
        "dreamd report  project={}  window={}d  min_pain={}  harnesses={harnesses}",
        escape_controls(report.project.as_deref().unwrap_or("-")),
        s.window_days,
        s.min_pain,
    );
    if let Some(since) = s.since {
        out.push_str(&format!("  since={}", since.format("%Y-%m-%d")));
    }
    out.push('\n');

    if report.lesson_clusters.is_empty() {
        out.push_str("no lessons yet\n");
    } else {
        out.push_str(&format!(
            "lesson clusters ({})\n",
            report.lesson_clusters.len()
        ));
        let width = report
            .lesson_clusters
            .iter()
            .map(|r| escape_controls(&r.cluster_key).chars().count())
            .max()
            .unwrap_or(0)
            .max("pooled".len());
        out.push_str(&format!(
            "  {:<width$}  {:<10}  {:<10}  {:<10}  {:<6}  after_days\n",
            "cluster", "T0", "before/wk", "after/wk", "change"
        ));
        for row in &report.lesson_clusters {
            out.push_str(&row_line(row, width));
        }
        if !report.comparison_clusters.is_empty() {
            out.push_str(&format!(
                "comparison clusters ({})\n",
                report.comparison_clusters.len()
            ));
            out.push_str(&pool_line(&report.pooled_comparison, width));
        }
        out.push_str(&headline_line(report));
        if report
            .lesson_clusters
            .iter()
            .chain(report.comparison_clusters.iter())
            .any(|r| !r.in_headline)
        {
            out.push_str(&format!(
                "* after window under {} days: listed, not in the headline\n",
                report::MIN_AFTER_DAYS.min(s.window_days)
            ));
        }
    }
    if !report.excluded.is_empty() {
        let mut reasons: std::collections::BTreeMap<_, usize> = Default::default();
        for ex in &report.excluded {
            *reasons.entry(ex.reason).or_default() += 1;
        }
        let parts: Vec<String> = reasons
            .iter()
            .map(|(reason, n)| {
                let noun = if *n == 1 { "cluster" } else { "clusters" };
                format!("{n} {noun} ({})", reason.as_words())
            })
            .collect();
        out.push_str(&format!("excluded: {}\n", parts.join(", ")));
    }
    if !report.history_file && !report.lesson_clusters.is_empty() {
        out.push_str("history: rebuilt from git (no .agent/.dreamd/report/lessons.jsonl yet)\n");
    }
    if let Some(h) = &report.holdout {
        out.push_str(&holdout_text(h));
    }
    out
}

/// The holdout section (DMD-146): each arm's totals, raw counts next to every
/// rate, and, once the pilot has ended, each cluster.
fn holdout_text(h: &report::HoldoutReport) -> String {
    let state = if h.running { "running" } else { "ended" };
    let mut out = format!(
        "holdout pilot ({state})  {} to {}  seed_sha256={}\n",
        h.started_at.format("%Y-%m-%d"),
        h.ends_at.format("%Y-%m-%d"),
        h.seed_sha256,
    );
    out.push_str(
        "  arm   clusters  repeats  cluster_days  repeats/cluster-wk  at_risk_sessions  served_lesson_tokens\n",
    );
    for arm in [&h.on, &h.held] {
        out.push_str(&format!(
            "  {:<4}  {:<8}  {:<7}  {:<12}  {:<18}  {:<16}  {}\n",
            arm.arm.as_str(),
            arm.clusters,
            arm.repeats,
            format!("{:.1}", arm.cluster_days),
            rate(arm.repeats_per_cluster_week, arm.repeats),
            arm.at_risk_sessions
                .map_or_else(|| "not recorded".to_string(), |n| n.to_string()),
            arm.served_lesson_tokens,
        ));
    }
    match h.rate_ratio {
        Some(r) => out.push_str(&format!(
            "  rate ratio, on over held, per cluster-week: {r:.2} ({} / {} repeats)\n",
            h.on.repeats, h.held.repeats
        )),
        None => out.push_str("  rate ratio: n/a (no held repeats yet)\n"),
    }
    out.push_str(&format!(
        "  whole store during the pilot: {} events, {} new clusters\n",
        h.pilot_events, h.pilot_new_clusters
    ));
    if h.held_unlisted > 0 {
        let noun = if h.held_unlisted == 1 {
            "cluster is"
        } else {
            "clusters are"
        };
        out.push_str(&format!(
            "  {} held-back {noun} left out of the comparison group until the pilot ends\n",
            h.held_unlisted
        ));
    }
    if !h.clusters.is_empty() {
        let width = h
            .clusters
            .iter()
            .map(|c| escape_controls(&c.cluster_key).chars().count())
            .max()
            .unwrap_or(0)
            .max("cluster".len());
        out.push_str(&format!(
            "  {:<width$}  arm   {:<8}  assigned    repeats  cluster_days\n",
            "cluster", "stratum"
        ));
        for c in &h.clusters {
            out.push_str(&format!(
                "  {:<width$}  {:<4}  {:<8}  {}  {:<7}  {:.1}\n",
                escape_controls(&c.cluster_key),
                c.arm.as_str(),
                c.stratum,
                c.assigned_at.format("%Y-%m-%d"),
                c.repeats,
                c.cluster_days,
            ));
        }
    }
    out.push_str(
        "  a repeat is a new event in the cluster after assignment; rates per at-risk session need session capture (DMD-105, DMD-87)\n",
    );
    out
}

fn row_line(row: &Row, width: usize) -> String {
    let mark = if row.in_headline { "" } else { "*" };
    format!(
        "  {:<width$}  {:<10}  {:<10}  {:<10}  {:<6}  {}{mark}\n",
        escape_controls(&row.cluster_key),
        row.t0.format("%Y-%m-%d").to_string(),
        rate(row.before_per_week, row.before_count),
        rate(row.after_per_week, row.after_count),
        pct(row.change_pct),
        row.after_days.floor() as i64,
    )
}

fn pool_line(pool: &Pool, width: usize) -> String {
    format!(
        "  {:<width$}  {:<10}  {:<10}  {:<10}  {}\n",
        "pooled",
        "",
        rate(pool.before_per_week, pool.before_count),
        rate(pool.after_per_week, pool.after_count),
        pct(pool.change_pct),
    )
}

fn headline_line(report: &Report) -> String {
    let h = &report.headline;
    let lesson = pct(h.lesson_change_pct);
    match (h.comparison_change_pct, h.difference_points) {
        (Some(c), Some(d)) => format!(
            "headline: lesson clusters {lesson}, comparison {}, difference {d:+.0} points\n",
            pct(Some(c))
        ),
        _ => format!("headline: lesson clusters {lesson}, comparison n/a\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use dreamd_core::report::{Exclusion, ExclusionReason, Group, Headline, HistorySource};

    fn t(day: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_798_761_600 + day * 86_400, 0).unwrap()
    }

    fn row(key: &str, group: Group, b: (f64, u64), a: (f64, u64), change: f64, days: f64) -> Row {
        Row {
            cluster_key: key.to_string(),
            group,
            t0: t(0),
            history: HistorySource::LessonsFile,
            before_count: b.1,
            after_count: a.1,
            before_days: 28.0,
            after_days: days,
            before_per_week: b.0,
            after_per_week: a.0,
            change_pct: Some(change),
            in_headline: days >= 14.0,
        }
    }

    fn sample() -> Report {
        Report {
            schema_version: report::REPORT_SCHEMA_VERSION.to_string(),
            generated_at: t(30),
            dreamd_version: "1.4.1".to_string(),
            project: Some("api-server".to_string()),
            settings: Settings::default(),
            lesson_clusters: vec![
                row(
                    "rust::clippy",
                    Group::Lesson,
                    (3.0, 12),
                    (1.0, 4),
                    -66.67,
                    28.0,
                ),
                row(
                    "sql::migrations",
                    Group::Lesson,
                    (2.5, 10),
                    (1.5, 2),
                    -40.0,
                    9.5,
                ),
            ],
            comparison_clusters: vec![row(
                "go::fmt",
                Group::Comparison,
                (2.2, 9),
                (1.8, 7),
                -18.0,
                28.0,
            )],
            pooled_lesson: Pool::default(),
            pooled_comparison: Pool {
                clusters: 1,
                before_count: 9,
                after_count: 7,
                before_days: 28.0,
                after_days: 28.0,
                before_per_week: 2.2,
                after_per_week: 1.8,
                change_pct: Some(-18.0),
            },
            headline: Headline {
                lesson_change_pct: Some(-56.0),
                comparison_change_pct: Some(-18.0),
                difference_points: Some(-38.0),
            },
            excluded: vec![Exclusion {
                cluster_key: "py::imports".to_string(),
                reason: ExclusionReason::HistoryUnknown,
            }],
            history_file: true,
            history_git: false,
            holdout: None,
        }
    }

    #[test]
    fn text_matches_the_spec_layout() {
        let text = render_text(&sample());
        let want = "\
dreamd report  project=api-server  window=28d  min_pain=0  harnesses=all
lesson clusters (2)
  cluster          T0          before/wk   after/wk    change  after_days
  rust::clippy     2027-01-01  3.0 (12)    1.0 (4)     -67%    28
  sql::migrations  2027-01-01  2.5 (10)    1.5 (2)     -40%    9*
comparison clusters (1)
  pooled                       2.2 (9)     1.8 (7)     -18%
headline: lesson clusters -56%, comparison -18%, difference -38 points
* after window under 14 days: listed, not in the headline
excluded: 1 cluster (history unknown)
";
        assert_eq!(text, want);
    }

    #[test]
    fn a_new_store_says_no_lessons_yet() {
        let mut r = sample();
        r.lesson_clusters.clear();
        r.comparison_clusters.clear();
        r.excluded.clear();
        let text = render_text(&r);
        assert!(text.ends_with("harnesses=all\nno lessons yet\n"), "{text}");
    }

    #[test]
    fn flags_parse() {
        assert_eq!(parse_window("28d"), Ok(28));
        assert_eq!(parse_window("4w"), Ok(28));
        assert_eq!(parse_window("14"), Ok(14));
        assert!(parse_window("0d").is_err());
        assert!(parse_window("1y").is_err());
        assert!(parse_window("400").is_err());
        assert_eq!(parse_since("2027-01-01"), Ok(t(0)));
        assert_eq!(parse_since("2027-01-01T00:00:00Z"), Ok(t(0)));
        assert!(parse_since("Jan 1").is_err());
        assert_eq!(parse_min_pain("3"), Ok(3.0));
        assert!(parse_min_pain("11").is_err());
        assert!(parse_min_pain("x").is_err());
    }

    fn files_under(dir: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).unwrap() {
                let p = entry.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.insert(
                        p.strip_prefix(dir).unwrap().to_path_buf(),
                        std::fs::read(&p).unwrap(),
                    );
                }
            }
        }
        out
    }

    #[test]
    fn the_report_changes_nothing_and_share_writes_only_its_salt() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join(".agent");
        std::fs::create_dir_all(agent.join("episodic")).unwrap();
        std::fs::create_dir_all(agent.join("semantic")).unwrap();
        std::fs::write(agent.join("episodic/AGENT_LEARNINGS.jsonl"), b"").unwrap();
        let before = files_under(tmp.path());

        for format in [Format::Text, Format::Json] {
            let mut out = Vec::new();
            run(tmp.path(), &Settings::default(), format, t(30), &mut out).unwrap();
            assert_eq!(files_under(tmp.path()), before);
        }

        let mut out = Vec::new();
        run(
            tmp.path(),
            &Settings::default(),
            Format::Share,
            t(30),
            &mut out,
        )
        .unwrap();
        let mut after = files_under(tmp.path());
        let salt = after
            .remove(Path::new(".agent/.dreamd/report/salt"))
            .expect("share writes the salt");
        assert_eq!(salt.len(), 32);
        assert_eq!(after, before);
        let json = String::from_utf8(out).unwrap();
        assert!(json.contains("dreamd-report/1.0"));
        assert!(!json.contains("\"project\": \""));
    }
}
