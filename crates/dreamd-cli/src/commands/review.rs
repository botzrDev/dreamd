//! `dreamd review`: the opt-in lesson review (DMD-129).
//!
//! `list` prints whether the review is on, its threshold, and each lesson
//! held for review now: its id, the label it reads, the label it was held
//! at, when, and its file under `.agent/held/`. Read only.
//!
//! Releasing and rejecting a held lesson are later work in DMD-129.

use std::io::{self, Write};
use std::path::Path;

use dreamd_core::{AgentRoot, LayoutError};

#[derive(Debug)]
pub enum ReviewCliError {
    NotFound,
    Io(io::Error),
}

impl From<io::Error> for ReviewCliError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for ReviewCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ found here or above; run `dreamd init` first"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// `dreamd review list`.
pub fn list(cwd: &Path, out: &mut dyn Write) -> Result<(), ReviewCliError> {
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => return Err(ReviewCliError::NotFound),
    };
    let trust = dreamd_core::config::load_config(root.project_root())
        .map(|c| c.trust)
        .unwrap_or_default();
    let state = dreamd_core::review::read_state(&root)?;
    writeln!(
        out,
        "review: {} review_min={} held={}",
        if trust.review_on() { "on" } else { "off" },
        trust.review_min.0.as_str(),
        state.open.len()
    )?;
    for held in state.open.values() {
        let file = dreamd_core::review::held_path(&root, &held.lesson_id);
        let file = file
            .strip_prefix(root.project_root())
            .unwrap_or(&file)
            .display()
            .to_string()
            .replace('\\', "/");
        writeln!(
            out,
            "held lesson={} label={} held_at={} review_min={} since={} cluster={} file={}",
            held.lesson_id,
            held.label.as_str(),
            held.held_label.as_str(),
            held.review_min.as_str(),
            held.at,
            held.cluster_key,
            file
        )?;
    }
    if state.open.is_empty() && !trust.review_on() {
        writeln!(
            out,
            "review: off; set trust.review = \"on\" in .agent/.dreamd/config.toml to hold lessons below trust.review_min"
        )?;
    }
    Ok(())
}
