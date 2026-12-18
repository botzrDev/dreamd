//! `dreamd recall <query>` — BM25 × salience recall as a markdown table (WEG-51).
//!
//! One-shot, read-only. Discovers the project `.agent/` store, opens the
//! per-project Tantivy index **read-only** with [`tantivy::Index::open_in_dir`]
//! (never the writer-spawning `TantivyIndexHandle` open constructor, which
//! starts an indexer task that would race a live daemon), runs the shared
//! [`dreamd_core::recall`] collector, and prints the top-k hits with a
//! score-breakdown column layout. `--explain` appends the per-hit salience
//! factor arithmetic.
//!
//! Modeled on [`crate::commands::archive`]: a typed error enum, [`AgentRoot::discover`]
//! for root resolution, and injectable `out`/`err` writers for testability. The
//! CLI default `-k` is **10** (a screencast-friendly demo default); the HTTP/MCP
//! wire default stays at `DEFAULT_RECALL_K = 5` — this command does not touch it.
//!
//! **Daemon lag caveat (correctness, not scope):** appends still buffered inside
//! a live daemon may not yet be committed to the on-disk index, so a
//! back-to-back append→recall can miss the newest event (the gap `dreamd
//! doctor`'s `index_freshness` line reports). This command reads the committed index
//! directly; it does not proxy live recall over the daemon UDS.

use std::io::Write;
use std::path::Path;

use dreamd_core::collector::RecallExclusion;
use dreamd_core::salience::{clamp_score, dampen_recurrence};
use dreamd_core::server::INDEX_DIR_NAME;
use dreamd_core::sources::Resolved;
use dreamd_core::{AgentRoot, LayoutError, RecallReader, RecallResult};
use tantivy::{Index, ReloadPolicy};

/// Max width of the rendered `content` cell, in characters. Longer text is
/// truncated with a trailing `…` so the table stays screencast-readable.
const CONTENT_WIDTH: usize = 60;

/// Why a `dreamd recall` run failed.
#[derive(Debug)]
pub enum RecallError {
    /// No `.agent/` store found walking up from `cwd`.
    NotFound,
    /// The index directory is missing / empty / failed to open. Carries a
    /// user-facing hint (append learnings or run the daemon once).
    IndexUnavailable(String),
    /// Search failure from the recall collector.
    Search(tantivy::TantivyError),
    /// Failure writing to the `out`/`err` sinks.
    Io(std::io::Error),
}

impl From<std::io::Error> for RecallError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for RecallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found"),
            Self::IndexUnavailable(hint) => write!(f, "{hint}"),
            Self::Search(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RecallError {}

/// The age and four salience factors for one hit, plus the two products the
/// `--explain` block prints. `salience_product` equals `RecallResult::salience`
/// bit-for-bit; `score` equals `RecallResult::score`.
///
/// The arithmetic mirrors [`dreamd_core::salience::salience`] verbatim, including
/// its input clamp (the `/ 10.0` shape is intentionally not factored out) so
/// `--explain` reads the same as ARCHITECTURE.md decision #2.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExplainFactors {
    /// Age in days, floored at 0.
    pub age_days: f64,
    /// `exp(-age_days / 14)`
    pub decay: f64,
    /// `pain / 10`, pain clamped to 0–10
    pub pain_factor: f64,
    /// `importance / 10`, importance clamped to 0–10
    pub importance_factor: f64,
    /// `d(recurrence)` ([`dampen_recurrence`]): the value the next factor uses.
    /// It is not a factor itself. The raw count is `RecallResult::recurrence`.
    pub dampened_recurrence: f64,
    /// `1 + ln(1 + d(recurrence))`
    pub recurrence_factor: f64,
    /// `decay × pain_factor × importance_factor × recurrence_factor` (= `salience`).
    pub salience_product: f64,
    /// `bm25 × salience` (= `score`).
    pub score: f64,
}

/// Header row of the markdown table. The column order is a fixed output
/// contract (WEG-51):
/// `rank, id, score, bm25, salience, age_days, pain, recurrence, content`.
/// `importance` is deliberately absent — it appears only under `--explain`.
/// `tier` was appended by DMD-11.
const HEADER_LINE: &str =
    "| rank | id | score | bm25 | salience | age_days | pain | recurrence | content | tier |";
/// GitHub-flavored-markdown separator row (ten columns).
const SEPARATOR_LINE: &str = "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |";

/// The `tier` cell (DMD-11): the hit's source tier, `-` when none could be
/// computed.
pub fn tier_cell(r: Option<&Resolved>) -> &'static str {
    r.map_or("-", |r| r.tier.as_str())
}

/// One line naming a source pointer: `code <path>:<lines> @<commit>` or
/// `blob <sha256>[:<lines>]`.
pub fn pointer_text(p: &dreamd_protocol::SourcePointer) -> String {
    match p {
        dreamd_protocol::SourcePointer::Code {
            commit,
            path,
            lines,
            ..
        } => format!("code {}:{lines} @{commit}", escape_controls(path)),
        dreamd_protocol::SourcePointer::Blob { sha256, lines } => match lines {
            Some(l) => format!("blob {sha256}:{l}"),
            None => format!("blob {sha256}"),
        },
    }
}

/// ` (partial: cut by <who>[, <n> bytes in full])` after an observation's
/// pointer whose record says only part of the output was stored (DMD-262);
/// empty otherwise.
pub fn truncated_note(t: Option<&dreamd_core::captures::Truncated>) -> String {
    match t {
        None => String::new(),
        Some(t) => match t.original_bytes {
            Some(n) => format!(
                " (partial: cut by {}, {n} bytes in full)",
                escape_controls(&t.by)
            ),
            None => format!(" (partial: cut by {})", escape_controls(&t.by)),
        },
    }
}

/// The `sources:` block after a table (DMD-11): one line per hit that has a
/// pointer, `[#rank] <id> <TIER> <pointer>`. Empty when no hit has one, so
/// a store with no pointers prints the table it always did.
pub fn sources_block(ids: &[&str], tiers: &[Option<Resolved>]) -> String {
    let mut out = String::new();
    for (i, id) in ids.iter().enumerate() {
        let Some(r) = tiers.get(i).and_then(Option::as_ref) else {
            continue;
        };
        let Some(p) = &r.pointer else {
            continue;
        };
        if out.is_empty() {
            out.push_str("\nsources:\n");
        }
        out.push_str(&format!(
            "[#{}] {id} {} {}{}\n",
            i + 1,
            r.tier.as_str(),
            pointer_text(p),
            truncated_note(r.truncated.as_ref())
        ));
    }
    out
}

/// Each hit's tier and pointer, computed now and never stored (DMD-11). A
/// tier never fails a recall: without its inputs every row shows `-`.
pub fn resolve_tiers(
    root: &AgentRoot,
    results: &[RecallResult],
    err: &mut (impl Write + ?Sized),
) -> std::io::Result<Vec<Option<Resolved>>> {
    Ok(match dreamd_core::sources::cached(root) {
        Ok(index) => index
            .resolve_hits(
                results
                    .iter()
                    .map(|r| (r.event_id.as_str(), r.lines.as_deref())),
            )
            .into_iter()
            .map(Some)
            .collect(),
        Err(e) => {
            writeln!(
                err,
                "dreamd: warning: source tiers could not be computed: {e}"
            )?;
            vec![None; results.len()]
        }
    })
}

/// Derive `age_days` for a hit with [`dreamd_core::salience::age_days`]:
/// `(now_sec - timestamp_sec) / 86_400`, floored at 0.
///
/// Kept as one helper so the table cell and the `--explain` block agree.
fn age_days(now_sec: i64, timestamp_sec: u64) -> f64 {
    dreamd_core::salience::age_days(now_sec, timestamp_sec as i64)
}

/// Derive the salience factor breakdown for one recall hit.
///
/// The arithmetic mirrors [`dreamd_core::salience::salience`] verbatim (same
/// input clamp, same factor order, `/ 10.0` not factored out) so the printed
/// product equals the stored `RecallResult::salience` bit-for-bit.
pub fn explain_factors(r: &RecallResult, now_sec: i64) -> ExplainFactors {
    let age_days = age_days(now_sec, r.timestamp_sec);
    let decay = (-age_days / 14.0).exp();
    let pain_factor = clamp_score(r.pain) / 10.0;
    let importance_factor = clamp_score(r.importance) / 10.0;
    let dampened_recurrence = dampen_recurrence(r.recurrence);
    let recurrence_factor = 1.0 + (1.0 + dampened_recurrence).ln();
    let salience_product = decay * pain_factor * importance_factor * recurrence_factor;
    let score = r.bm25 * salience_product;
    ExplainFactors {
        age_days,
        decay,
        pain_factor,
        importance_factor,
        dampened_recurrence,
        recurrence_factor,
        salience_product,
        score,
    }
}

/// Collapse whitespace and truncate `s` to at most `max` characters, appending
/// `…` when clipped. Embedded `|` is escaped afterward so it cannot split the
/// markdown row (the escape is not counted against `max`).
///
/// Table cells call [`content_cell`], which escapes control characters after
/// this; `blame --json` calls this alone, so its JSON is unchanged (BZR-1303).
pub fn truncate_content(s: &str, max: usize) -> String {
    // Collapse any run of whitespace (incl. newlines) to a single space so the
    // cell stays on one row.
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped = if collapsed.chars().count() <= max {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    };
    // Escape after truncation so a `\|` pair is never split, leaving no dangling
    // backslash.
    clipped.replace('|', "\\|")
}

/// Replace each ASCII control character in `s` (U+0000–U+001F and U+007F)
/// with its Unicode control picture: C0 becomes U+2400 plus its code point
/// (`␀` for NUL, `␛` for ESC, `␟` for U+001F) and DEL becomes U+2421 (`␡`).
/// Every other character is kept. One character in, one out, so the
/// character count does not change.
///
/// The one control-character rule for CLI text output (BZR-1303). No JSON
/// path calls it; serde escapes U+0000–U+001F itself.
pub fn escape_controls(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{7f}' => '\u{2421}',
            // Control Pictures line up with C0: U+2400 + the code point.
            c if c.is_ascii_control() => {
                char::from_u32(0x2400 + u32::from(c)).expect("U+2400..=U+241F are chars")
            }
            c => c,
        })
        .collect()
}

/// One stored-content cell of a CLI markdown table: [`truncate_content`]
/// (collapse whitespace, clip to `max` characters with `…`, escape `|`), then
/// [`escape_controls`]. A control character counts as one character against
/// `max`, the width of the picture it becomes, so it is never cut in half.
/// `dreamd recall`, `dreamd score` and `dreamd blame` print `content` through
/// this; `blame --json` calls `truncate_content` alone.
pub fn content_cell(s: &str, max: usize) -> String {
    escape_controls(&truncate_content(s, max))
}

/// Render the markdown table (and, when `explain`, the per-hit factor blocks)
/// for `results`. Pure and deterministic given `now_sec`; unit-tested directly.
///
/// The header + separator always print (even for zero hits) so the columns stay
/// visible; the caller still exits 0 on an empty result set.
pub fn render_report(
    results: &[RecallResult],
    tiers: &[Option<Resolved>],
    now_sec: i64,
    explain: bool,
) -> String {
    let mut out = String::new();
    out.push_str(HEADER_LINE);
    out.push('\n');
    out.push_str(SEPARATOR_LINE);
    out.push('\n');

    for (i, r) in results.iter().enumerate() {
        let rank = i + 1;
        let age = age_days(now_sec, r.timestamp_sec);
        let content = content_cell(&r.content, CONTENT_WIDTH);
        out.push_str(&format!(
            "| {rank} | {id}{mark} | {score:.4} | {bm25:.4} | {sal:.4} | {age:.1} | {pain:.1} | {rec} | {content} | {tier} |\n",
            id = r.event_id,
            // DMD-10: only exact recall returns archived hits.
            mark = if r.archived { " (archived)" } else { "" },
            score = r.score,
            bm25 = r.bm25,
            sal = r.salience,
            pain = r.pain,
            rec = r.recurrence,
            tier = tier_cell(tiers.get(i).and_then(Option::as_ref)),
        ));
    }

    if results.is_empty() {
        out.push_str("(0 hits)\n");
    }
    let ids: Vec<&str> = results.iter().map(|r| r.event_id.as_str()).collect();
    out.push_str(&sources_block(&ids, tiers));

    if explain {
        out.push('\n');
        out.push_str("explain (salience factors):\n");
        for (i, r) in results.iter().enumerate() {
            let rank = i + 1;
            let f = explain_factors(r, now_sec);
            out.push_str(&format!("[#{rank}] id={}\n", r.event_id));
            out.push_str(&format!("  age_days               = {:.4}\n", f.age_days));
            out.push_str(&format!("  exp(-age_days/14)      = {:.6}\n", f.decay));
            out.push_str(&format!(
                "  pain/10                = {:.6}\n",
                f.pain_factor
            ));
            out.push_str(&format!(
                "  importance/10          = {:.6}\n",
                f.importance_factor
            ));
            out.push_str(&format!(
                "  d(recurrence)          = {:.6}\n",
                f.dampened_recurrence
            ));
            out.push_str(&format!(
                "  (1 + ln(1+d))          = {:.6}\n",
                f.recurrence_factor
            ));
            out.push_str(&format!(
                "  salience (product)     = {:.6}\n",
                f.salience_product
            ));
            out.push_str(&format!("  score = bm25 × salience = {:.6}\n", f.score));
        }
    }

    out
}

/// `dreamd recall <query>` entry point.
///
/// Discovers the store, opens the index read-only, runs the salience-scored
/// recall, and writes the rendered report to `out`. Documents matching
/// `exclusion` (`--without` / `--without-cluster`, BZR-194) are dropped before
/// top-k. `mode` is [`dreamd_core::RecallMode::Exact`] under `--exact`
/// (DMD-10). `now_sec` is the query
/// instant (wall clock at the call site) used to derive `age_days` and the
/// salience decay. Errors are written to `err` as `dreamd: error — …` and
/// returned typed for exit-code mapping in `cli::run`.
#[allow(clippy::too_many_arguments)] // CLI entry: cwd, query, flags, now_sec, out, err
pub fn run(
    cwd: &Path,
    query: &str,
    k: usize,
    explain: bool,
    exclusion: &RecallExclusion,
    min_trust: Option<dreamd_core::labels::Label>,
    mode: dreamd_core::RecallMode,
    now_sec: i64,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), RecallError> {
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => {
            writeln!(
                err,
                "dreamd: error — no .agent/ directory found. Run `dreamd init` first."
            )?;
            return Err(RecallError::NotFound);
        }
    };

    let index_dir = root.dreamd_dir().join(INDEX_DIR_NAME);
    // DMD-101: a store that has only captures, and no index yet, still
    // answers an exact recall: the live side is an empty index in memory.
    if !index_dir.exists() && mode == dreamd_core::RecallMode::Exact {
        let (schema, _) = dreamd_core::index::build_schema();
        let index = Index::create_in_ram(schema);
        return finish(
            &root, &index, query, k, explain, exclusion, min_trust, mode, now_sec, out, err,
        );
    }
    if !index_dir.exists() {
        let hint = format!(
            "index not found at {} — append some learnings (or run the daemon once) so \
             the index exists, then retry.",
            index_dir.display()
        );
        writeln!(err, "dreamd: error — {hint}")?;
        return Err(RecallError::IndexUnavailable(hint));
    }

    // Read-only open. Never the daemon's writer-spawning `TantivyIndexHandle`
    // constructor — that starts a writer + indexer task that would race a live
    // daemon holding the same index.
    let index = match Index::open_in_dir(&index_dir) {
        Ok(i) => i,
        Err(e) => {
            let hint = format!(
                "could not open index at {} ({e}) — the index may be empty or not yet \
                 built; append some learnings (or run the daemon once), then retry.",
                index_dir.display()
            );
            writeln!(err, "dreamd: error — {hint}")?;
            return Err(RecallError::IndexUnavailable(hint));
        }
    };
    finish(
        &root, &index, query, k, explain, exclusion, min_trust, mode, now_sec, out, err,
    )
}

/// Search `index` and print the report: the part of [`run`] after the index
/// is open.
#[allow(clippy::too_many_arguments)]
fn finish(
    root: &AgentRoot,
    index: &Index,
    query: &str,
    k: usize,
    explain: bool,
    exclusion: &RecallExclusion,
    min_trust: Option<dreamd_core::labels::Label>,
    mode: dreamd_core::RecallMode,
    now_sec: i64,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), RecallError> {
    let root = root.clone();
    let reader =
        RecallReader::open(index, ReloadPolicy::OnCommitWithDelay).map_err(RecallError::Search)?;

    let (_schema, fields) = dreamd_core::index::build_schema();
    let search_k = dreamd_core::trust::filter::search_k(k, min_trust);
    // DMD-10: `--exact` ranks by BM25 alone and also searches the decay
    // archive; the default is the recall it always was.
    let results = dreamd_core::collector::recall_in_mode(
        &reader, &root, &fields, query, search_k, exclusion, now_sec, mode,
    )
    .map_err(RecallError::Search)?;
    // DMD-130: with `--min-trust`, keep the first `k` hits at or above it.
    // Without the label inputs every hit is left out, with a warning.
    let (results, filtered) = match min_trust {
        Some(min) => {
            let index = match dreamd_core::trust::cached(&root, now_sec) {
                Ok(index) => Some(index),
                Err(e) => {
                    writeln!(
                        err,
                        "dreamd: warning — trust labels could not be computed ({e}); \
                         --min-trust leaves out every hit"
                    )?;
                    None
                }
            };
            let (kept, filtered) =
                dreamd_core::trust::filter::apply(results, k, index.as_deref(), min);
            (kept, Some(filtered))
        }
        None => (results, None),
    };

    let tiers = resolve_tiers(&root, &results, err)?;
    write!(out, "{}", render_report(&results, &tiers, now_sec, explain))?;
    // DMD-130: on stderr, so the table stays as it was.
    if let Some(f) = filtered.filter(|f| f.count > 0) {
        writeln!(
            err,
            "dreamd: filtered={} reason={} min_trust={}",
            f.count, f.reason, f.min_trust
        )?;
    }
    // DMD-129: held lessons are never served; say how many, on stderr so the
    // table stays as it was.
    if let Some(w) = dreamd_core::review::withheld(&root) {
        if w.count > 0 {
            writeln!(
                err,
                "dreamd: withheld={} reason={}: lessons held for review are not served; \
                 `dreamd review list` shows them",
                w.count, w.reason
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dreamd_core::index::Layer;
    use dreamd_core::salience::salience;

    const NOW_SEC: i64 = 1_750_000_000;
    const DAY: i64 = 86_400;

    /// Build a synthetic `RecallResult` with `salience`/`score` set consistently
    /// with the salience formula, so `--explain` products can be checked against
    /// the stored fields.
    fn result(
        content: &str,
        event_id: &str,
        ts: i64,
        pain: f64,
        importance: f64,
        recurrence: u64,
        bm25: f64,
    ) -> RecallResult {
        let sal = salience(NOW_SEC, ts, pain, importance, recurrence);
        RecallResult {
            archived: false,
            lines: None,
            score: bm25 * sal,
            content: content.to_string(),
            timestamp_sec: ts as u64,
            pain,
            importance,
            recurrence,
            layer: Layer::Episodic,
            skill_action: "rust::axum::error_handling".to_string(),
            source_harness: "claude-code".to_string(),
            bm25,
            salience: sal,
            event_id: event_id.to_string(),
        }
    }

    const HEADER: &str =
        "| rank | id | score | bm25 | salience | age_days | pain | recurrence | content | tier |";

    #[test]
    fn table_header_has_nine_columns_in_order() {
        let out = render_report(&[], &[], NOW_SEC, false);
        let header = out.lines().next().expect("at least a header line");
        assert_eq!(
            header, HEADER,
            "the recall table must have these nine columns, in this order"
        );
        // `importance` is an --explain-only factor, never a table column.
        assert!(
            !header.contains("importance"),
            "importance must not be a table column; got: {header}"
        );
    }

    #[test]
    fn empty_results_render_header_and_separator_no_panic() {
        let out = render_report(&[], &[], NOW_SEC, false);
        let mut lines = out.lines();
        assert_eq!(lines.next(), Some(HEADER));
        let sep = lines.next().expect("separator row");
        assert!(
            sep.starts_with("| ---"),
            "second line is the md separator; got: {sep}"
        );
    }

    #[test]
    fn rows_are_rank_one_based_with_event_id_in_id_column() {
        let results = [
            result(
                "first hit",
                "evt_01ARZ3NDEKTSV4RRFFQ69G5FAA",
                NOW_SEC - DAY,
                8.0,
                9.0,
                3,
                2.0,
            ),
            result(
                "second hit",
                "evt_01ARZ3NDEKTSV4RRFFQ69G5FAB",
                NOW_SEC - 7 * DAY,
                6.0,
                7.0,
                3,
                1.0,
            ),
        ];
        let out = render_report(&results, &[], NOW_SEC, false);
        let rows: Vec<&str> = out.lines().skip(2).collect();
        assert_eq!(rows.len(), 2, "two hits → two data rows; got: {out}");
        assert!(
            rows[0].starts_with("| 1 |"),
            "first row rank 1; got: {}",
            rows[0]
        );
        assert!(
            rows[1].starts_with("| 2 |"),
            "second row rank 2; got: {}",
            rows[1]
        );
        assert!(
            rows[0].contains("evt_01ARZ3NDEKTSV4RRFFQ69G5FAA"),
            "id column carries event_id; got: {}",
            rows[0]
        );
    }

    #[test]
    fn long_content_is_truncated_with_ellipsis() {
        let long = "a".repeat(200);
        let results = [result(
            &long,
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAC",
            NOW_SEC - DAY,
            5.0,
            5.0,
            3,
            1.0,
        )];
        let out = render_report(&results, &[], NOW_SEC, false);
        assert!(
            out.contains('…'),
            "clipped content must show an ellipsis; got: {out}"
        );
        assert!(
            !out.contains(&long),
            "the full 200-char content must not appear verbatim"
        );
    }

    #[test]
    fn truncate_content_escapes_pipe_and_collapses_whitespace() {
        let got = truncate_content("has | pipe\nand newline", CONTENT_WIDTH);
        assert!(!got.contains('\n'), "newlines collapsed; got: {got}");
        assert!(
            !got.contains(" | "),
            "raw ` | ` would split the row; got: {got}"
        );
    }

    /// BZR-1303: stored content holding NUL, ESC, U+001F, DEL, a tab and a `|`.
    const CONTROL_CONTENT: &str =
        "needle NUL\u{0} ESC\u{1b}[31mred US\u{1f} DEL\u{7f} tab\there pipe | end";
    /// [`CONTROL_CONTENT`] as a table cell: whitespace collapsed, `|` escaped,
    /// each control character as its control picture.
    const CONTROL_CELL: &str =
        "needle NUL\u{2400} ESC\u{241b}[31mred US\u{241f} DEL\u{2421} tab here pipe \\| end";

    #[test]
    fn escape_controls_maps_every_c0_to_its_control_picture() {
        for cp in 0u32..=0x1f {
            let c = char::from_u32(cp).unwrap();
            let want = char::from_u32(0x2400 + cp).unwrap().to_string();
            assert_eq!(escape_controls(&c.to_string()), want, "U+{cp:04X}");
        }
        assert_eq!(escape_controls("\u{0}"), "\u{2400}");
        assert_eq!(escape_controls("\u{1b}"), "\u{241b}");
        assert_eq!(escape_controls("\u{1f}"), "\u{241f}");
    }

    #[test]
    fn escape_controls_maps_del_to_symbol_for_delete() {
        assert_eq!(escape_controls("\u{7f}"), "\u{2421}");
    }

    /// C1 and bidi controls are out of scope (BZR-1303 D3), and text that only
    /// looks like an escape is not one.
    #[test]
    fn escape_controls_leaves_every_other_char_alone() {
        let mut s: String = (0x20u8..=0x7e).map(char::from).collect();
        s.push_str("\u{80}\u{85}\u{9b}\u{9f}\u{a0}\u{202e}\u{2066}\u{200b}…\u{2400}\\u0000|\\|é🦀");
        assert_eq!(escape_controls(&s), s);
    }

    #[test]
    fn escape_controls_keeps_the_char_count() {
        let s = format!("{CONTROL_CONTENT}\u{2}\u{1c}");
        assert_eq!(escape_controls(&s).chars().count(), s.chars().count());
    }

    #[test]
    fn content_cell_collapses_whitespace_and_escapes_the_rest() {
        assert_eq!(
            content_cell("a\tb\nc\u{b}d\u{c}e\rf  g\u{85}h", CONTENT_WIDTH),
            "a b c d e f g h"
        );
        assert_eq!(
            content_cell("a\u{1c}b\u{1d}c\u{1e}d\u{1f}e", CONTENT_WIDTH),
            "a\u{241c}b\u{241d}c\u{241e}d\u{241f}e"
        );
    }

    #[test]
    fn content_cell_escapes_pipe_then_controls() {
        assert_eq!(content_cell(CONTROL_CONTENT, CONTENT_WIDTH), CONTROL_CELL);
    }

    /// A control character counts as one character against the width, the
    /// width of its picture; the `|` escape is still not counted.
    #[test]
    fn content_cell_counts_a_control_as_one_char() {
        assert_eq!(CONTENT_WIDTH, 60);
        let a = |n: usize| "a".repeat(n);
        let cases = [
            (format!("{}\u{0}", a(59)), format!("{}\u{2400}", a(59)), 60),
            (
                format!("{}\u{0}bc", a(58)),
                format!("{}\u{2400}…", a(58)),
                60,
            ),
            (format!("{}\u{0}b", a(59)), format!("{}…", a(59)), 60),
            (format!("{}|bc", a(58)), format!("{}\\|…", a(58)), 61),
        ];
        for (input, want, chars) in cases {
            let got = content_cell(&input, CONTENT_WIDTH);
            assert_eq!(got, want, "input {input:?}");
            assert_eq!(got.chars().count(), chars, "input {input:?}");
        }
    }

    #[test]
    fn recall_table_prints_control_pictures() {
        let r = result(
            CONTROL_CONTENT,
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAH",
            NOW_SEC,
            10.0,
            10.0,
            0,
            1.0,
        );
        let want = concat!(
            "| rank | id | score | bm25 | salience | age_days | pain | recurrence | content | tier |\n",
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
            "| 1 | evt_01ARZ3NDEKTSV4RRFFQ69G5FAH | 1.0000 | 1.0000 | 1.0000 | 0.0 | 10.0 | 0 | needle NUL\u{2400} ESC\u{241b}[31mred US\u{241f} DEL\u{2421} tab here pipe \\| end | - |\n",
        );
        assert_eq!(
            render_report(std::slice::from_ref(&r), &[], NOW_SEC, false),
            want
        );

        let explained = render_report(&[r], &[], NOW_SEC, true);
        assert!(explained.starts_with(want), "got: {explained:?}");
        assert!(
            explained
                .chars()
                .all(|c| c == '\n' || !c.is_ascii_control()),
            "got: {explained:?}"
        );
    }

    #[test]
    fn explain_factors_product_matches_salience_and_score() {
        let ts = NOW_SEC - 3 * DAY;
        let r = result(
            "axum error handling",
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAD",
            ts,
            8.0,
            9.0,
            3,
            1.7,
        );
        let f = explain_factors(&r, NOW_SEC);

        // The four factors multiply to the stored salience...
        let product = f.decay * f.pain_factor * f.importance_factor * f.recurrence_factor;
        assert!(
            (product - f.salience_product).abs() < 1e-12,
            "product wiring: {product} vs {}",
            f.salience_product
        );
        // ...which equals the canonical salience() and the stored field.
        let canonical = salience(NOW_SEC, ts, 8.0, 9.0, 3);
        assert!(
            (f.salience_product - canonical).abs() < 1e-12,
            "salience vs salience(): {} vs {canonical}",
            f.salience_product
        );
        assert!(
            (f.salience_product - r.salience).abs() < 1e-9,
            "salience vs result.salience"
        );
        // score = bm25 × salience matches the stored score.
        assert!(
            (f.score - r.score).abs() < 1e-9,
            "score vs result.score: {} vs {}",
            f.score,
            r.score
        );
    }

    /// BZR-1237: `--explain` prints the clamped inputs the score used, so its
    /// product still equals the stored salience exactly.
    #[test]
    fn explain_factors_report_the_clamped_inputs() {
        let r = result(
            "axum error handling",
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAG",
            NOW_SEC + 365 * DAY,
            50.0,
            8.0,
            2,
            1.5,
        );
        let f = explain_factors(&r, NOW_SEC);
        assert_eq!(f.age_days, 0.0);
        assert_eq!(f.decay, 1.0);
        assert_eq!(f.pain_factor, 1.0);
        assert_eq!(f.salience_product, r.salience);
        assert_eq!(f.score, r.score);
    }

    #[test]
    fn explain_factors_use_dr204_literal_shape() {
        let ts = NOW_SEC - 14 * DAY; // age_days == 14 → decay == e^-1
        let r = result(
            "x",
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAE",
            ts,
            10.0,
            10.0,
            0,
            1.0,
        );
        let f = explain_factors(&r, NOW_SEC);
        assert!((f.age_days - 14.0).abs() < 1e-9);
        assert!((f.decay - (-1.0_f64).exp()).abs() < 1e-12);
        assert!((f.pain_factor - 1.0).abs() < 1e-12);
        assert!((f.importance_factor - 1.0).abs() < 1e-12);
        assert!(
            (f.recurrence_factor - 1.0).abs() < 1e-12,
            "1 + ln(1+0) == 1"
        );
    }

    #[test]
    fn explain_section_renders_factor_labels_per_hit() {
        let results = [result(
            "axum",
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAF",
            NOW_SEC - DAY,
            8.0,
            9.0,
            3,
            1.5,
        )];
        let out = render_report(&results, &[], NOW_SEC, true);
        // The table still comes first...
        assert!(
            out.starts_with(HEADER),
            "explain output still leads with the table"
        );
        // ...then a per-hit factor block naming the id and the salience factors.
        assert!(
            out.contains("evt_01ARZ3NDEKTSV4RRFFQ69G5FAF"),
            "explain names the hit id"
        );
        assert!(
            out.contains("exp(-age_days/14)"),
            "explain shows the decay factor"
        );
        assert!(
            out.contains("importance/10"),
            "explain shows importance/10 (only here)"
        );
        assert!(
            out.contains("(1 + ln(1+d))"),
            "explain shows the recurrence factor"
        );
        assert!(
            out.contains("salience (product)"),
            "explain shows the salience product"
        );
        assert!(
            out.contains("score = bm25"),
            "explain shows score = bm25 × salience"
        );
    }

    /// BZR-1523 test 12: the table's `recurrence` column stays the count, and the
    /// factor block shows `d` of it.
    #[test]
    fn table_keeps_the_count_and_explain_shows_the_dampened_value() {
        let r = result(
            "axum error handling",
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAJ",
            NOW_SEC - DAY,
            8.0,
            9.0,
            3,
            1.5,
        );
        let f = explain_factors(&r, NOW_SEC);
        assert_eq!(f.dampened_recurrence, dampen_recurrence(3));

        let out = render_report(&[r], &[], NOW_SEC, true);
        assert!(out.contains("| 3 | axum error handling |"), "got: {out}");
        assert!(
            out.contains("  d(recurrence)          = 1.333333\n"),
            "got: {out}"
        );
        assert!(
            out.contains("  (1 + ln(1+d))          = 1.847298\n"),
            "got: {out}"
        );
    }

    #[test]
    fn no_explain_section_when_flag_off() {
        let results = [result(
            "axum",
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAG",
            NOW_SEC - DAY,
            8.0,
            9.0,
            3,
            1.5,
        )];
        let out = render_report(&results, &[], NOW_SEC, false);
        assert!(
            !out.contains("exp(-age_days/14)"),
            "no explain block without --explain"
        );
        assert!(
            !out.contains("importance"),
            "importance never leaks without --explain"
        );
    }

    #[test]
    fn recall_error_display_covers_variants() {
        assert_eq!(
            RecallError::NotFound.to_string(),
            "no .agent/ directory found"
        );
        assert_eq!(
            RecallError::IndexUnavailable("build the index".to_string()).to_string(),
            "build the index"
        );
        let io = RecallError::from(std::io::Error::other("disk full"));
        assert_eq!(io.to_string(), "disk full");
    }
}
