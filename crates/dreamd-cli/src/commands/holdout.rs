//! `dreamd holdout`: start and inspect a holdout pilot (DMD-146).
//!
//! `start` writes `.agent/.dreamd/holdout/pilot.json` and prints the seed's
//! SHA-256, the commitment a partner records before the pilot starts.
//! `status` prints the pilot's dates and how many clusters each arm holds,
//! never which. The comparison itself is in `dreamd report`.

use std::io::{self, Write};
use std::path::Path;

use chrono::{DateTime, Utc};
use dreamd_core::holdout::{self, Arm, HoldoutError};
use dreamd_core::{AgentRoot, LayoutError};

#[derive(Debug)]
pub enum HoldoutCliError {
    NotFound,
    Holdout(HoldoutError),
    Io(io::Error),
}

impl From<io::Error> for HoldoutCliError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<HoldoutError> for HoldoutCliError {
    fn from(e: HoldoutError) -> Self {
        Self::Holdout(e)
    }
}

impl std::fmt::Display for HoldoutCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ found here or above; run `dreamd init` first"),
            Self::Holdout(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

fn root(cwd: &Path) -> Result<AgentRoot, HoldoutCliError> {
    match AgentRoot::discover(cwd) {
        Ok(r) => Ok(r),
        Err(LayoutError::NotFound) => Err(HoldoutCliError::NotFound),
    }
}

/// `dreamd holdout start`. `seed` is the 32 bytes to use; the caller draws
/// them from the OS when `--seed` is not given.
pub fn start(
    cwd: &Path,
    days: u32,
    seed: [u8; 32],
    now: DateTime<Utc>,
    out: &mut dyn Write,
) -> Result<(), HoldoutCliError> {
    let root = root(cwd)?;
    let pilot = holdout::start(&root, now, days, seed)?;
    writeln!(
        out,
        "holdout pilot started {}, ends {} ({} days)",
        pilot.started_at.format("%Y-%m-%d %H:%M UTC"),
        pilot.ends_at().format("%Y-%m-%d %H:%M UTC"),
        pilot.days
    )?;
    writeln!(out, "seed_sha256: {}", pilot.seed_sha256)?;
    writeln!(
        out,
        "Record seed_sha256 somewhere dated before the first dream cycle, so the assignment can be checked later."
    )?;
    if !pilot.prior_lesson_clusters.is_empty() {
        let n = pilot.prior_lesson_clusters.len();
        let noun = if n == 1 { "cluster" } else { "clusters" };
        writeln!(
            out,
            "{n} {noun} already had a lesson; they keep it and are not assigned."
        )?;
    }
    Ok(())
}

/// `dreamd holdout status`.
pub fn status(cwd: &Path, now: DateTime<Utc>, out: &mut dyn Write) -> Result<(), HoldoutCliError> {
    let root = root(cwd)?;
    let Some(pilot) = holdout::read_pilot(&root)? else {
        writeln!(
            out,
            "no holdout pilot; start one with `dreamd holdout start`"
        )?;
        return Ok(());
    };
    let state = if pilot.is_active(now) {
        "running"
    } else if now < pilot.started_at {
        "not started"
    } else {
        "ended"
    };
    writeln!(
        out,
        "holdout pilot {state}: {} to {}",
        pilot.started_at.format("%Y-%m-%d %H:%M UTC"),
        pilot.ends_at().format("%Y-%m-%d %H:%M UTC"),
    )?;
    writeln!(out, "seed_sha256: {}", pilot.seed_sha256)?;
    let assignments = holdout::read_assignments(&root)?;
    let on = assignments.iter().filter(|a| a.arm == Arm::On).count();
    let held = assignments.iter().filter(|a| a.arm == Arm::Held).count();
    writeln!(
        out,
        "assigned: {} clusters (on {on}, held {held})",
        on + held
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent/episodic")).unwrap();
        std::fs::create_dir_all(dir.path().join(".agent/semantic")).unwrap();
        dir
    }

    #[test]
    fn start_prints_the_commitment_and_refuses_a_second_pilot() {
        let dir = project();
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 9, 0, 0).unwrap();
        let mut out = Vec::new();
        start(dir.path(), 28, [7u8; 32], now, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("ends 2026-12-29 09:00 UTC (28 days)"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "seed_sha256: {}",
                holdout::seed_commitment(&[7u8; 32])
            )),
            "{text}"
        );

        let mut out = Vec::new();
        let err = start(dir.path(), 28, [8u8; 32], now, &mut out).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        let mut out = Vec::new();
        status(dir.path(), now, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("holdout pilot running"), "{text}");
        assert!(
            text.contains("assigned: 0 clusters (on 0, held 0)"),
            "{text}"
        );
    }

    #[test]
    fn status_without_a_pilot_says_how_to_start_one() {
        let dir = project();
        let mut out = Vec::new();
        status(dir.path(), Utc::now(), &mut out).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("dreamd holdout start"));
    }
}
