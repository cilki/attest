//! Rewriting test files from what a run measured: `--update-decorators`
//! loosens the `#attest(...)` bounds a run broke, `--add-decorators` writes a
//! block above each test that has none.
//!
//! Both are planned from the [`TestResult`]s a run returns and applied once
//! the run is over, so an interrupted run never writes anything. An edit is
//! as small as it can be: an update replaces the one number that was wrong
//! (`10ms` in `cpu < 10ms, pids <= 3`), an addition inserts one line. Lines
//! are never removed and never changed in length by anything but an update's
//! own number, so every edit's position stays what the parse said it was —
//! as long as the file is still the one that was parsed, which `apply` checks
//! before touching it.
//!
//! A new bound is the measurement with headroom: ×1.25 rounded up to two
//! significant figures for an upper bound, ×0.8 rounded down for a lower one,
//! so ordinary jitter does not break the bound on the next run. A count
//! (`pids`) gets no headroom: how many processes a test starts is not noisy.
//! With `--repeat`, the samples of one condition are folded first — an upper
//! bound from the largest, a lower from the smallest.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::decorator::{
    Bound, Condition, Detail, Kind, Literal, Metric, Unit, Violation, first_difference,
    snapshot_path,
};
use crate::output::{errln, outln};
use crate::parser::TestFile;
use crate::runner::TestResult;

/// One change to one file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Edit {
    pub path: PathBuf,
    pub kind: EditKind,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum EditKind {
    /// Replace the number `literal` was parsed as with `new`.
    Replace {
        literal: Literal,
        new: String,
        /// The condition as it was and as it will be, for the summary.
        summary: String,
    },
    /// Insert `text` as a new line above `line` (1-based).
    Insert { line: usize, text: String },
}

impl EditKind {
    /// The 1-based line the edit is at, in the file as it was parsed.
    fn line(&self) -> usize {
        match self {
            EditKind::Replace { literal, .. } => literal.line,
            EditKind::Insert { line, .. } => *line,
        }
    }
}

/// The bound that admits every one of `samples` with headroom, in the base
/// unit of `unit`.
///
/// Headroom is multiplicative and then rounded *away* from the samples to
/// two significant figures, so the number reads as a chosen one (`16ms`, not
/// `15.25ms`) and never lands back on a sample. A count is exact: the bound
/// is the extreme sample itself (inclusive) or one past it. `None` only for
/// the one bound no value satisfies — a strict lower bound under a sample of
/// zero, since nothing is less than nothing.
pub fn bound_for(unit: Unit, upper: bool, inclusive: bool, samples: &[u64]) -> Option<u64> {
    let extreme = if upper {
        samples.iter().copied().max()
    } else {
        samples.iter().copied().min()
    }
    .expect("at least one sample");

    // The tightest bound on `extreme`: itself when inclusive, one base unit
    // beyond it when not.
    let exact = match (inclusive, upper) {
        (true, _) => extreme,
        (false, true) => extreme + 1,
        (false, false) => extreme.saturating_sub(1),
    };
    let candidate = match (unit, upper) {
        (Unit::Count, _) => exact,
        (_, true) => round_sig(extreme as f64 * 1.25, true),
        (_, false) => round_sig(extreme as f64 * 0.8, false),
    };

    // Rounding cannot move a bound back onto the samples, and headroom on
    // zero is still zero: whatever came out, every sample has to pass it.
    let admits = |&value: &u64| {
        let b = Bound {
            value,
            inclusive,
            literal: Default::default(),
        };
        samples.iter().all(|&s| b.admits(s, upper))
    };
    [candidate, exact].into_iter().find(admits)
}

/// `value` rounded to two significant figures, up or down.
fn round_sig(value: f64, up: bool) -> u64 {
    if value < 10.0 {
        return if up { value.ceil() } else { value.floor() } as u64;
    }
    let magnitude = 10f64.powi(value.log10().floor() as i32 - 1);
    let scaled = value / magnitude;
    let rounded = if up { scaled.ceil() } else { scaled.floor() };
    (rounded * magnitude).round() as u64
}

/// Whether `--update-decorators` can rewrite the condition `v` broke so that
/// it admits what was measured — the test that broke it is only excused from
/// failing if so.
///
/// A set condition has no number to loosen, and a quantity has none when no
/// value satisfies its bound for this measurement. The latter is decided on
/// this one sample, which agrees with what [`plan_updates`] decides over all
/// of a `--repeat`'s: folding only moves the extreme further from the bound,
/// so a sample nothing admits leaves the fold with nothing either.
pub fn updatable(v: &Violation) -> bool {
    match &v.detail {
        Detail::Quantity {
            metric,
            measured,
            bound,
            upper,
        } => bound_for(metric.unit(), *upper, bound.inclusive, &[*measured]).is_some(),
        Detail::Set { .. } | Detail::Snapshot { .. } => false,
    }
}

/// The edits `--update-decorators` makes: one per bound a run broke, loosened
/// to admit every measurement of it.
pub fn plan_updates(results: &[TestResult]) -> Vec<Edit> {
    // Keyed by where the literal is — path, line, start column — so the same
    // condition of the same file collects every sample `--repeat` took of it.
    // The first violation of each literal stands for all of them: they are
    // the same condition of the same file, so they differ only in `measured`.
    type Broken<'a> = (&'a Condition, Metric, &'a Bound, bool, Vec<u64>);
    let mut by_literal: BTreeMap<(PathBuf, usize, usize), Broken> = BTreeMap::new();
    let mut unwritable: BTreeSet<(PathBuf, usize, &str)> = BTreeSet::new();
    for result in results {
        for v in &result.violations {
            // A snapshot is `--update-snapshots`' to record, not this flag's.
            if matches!(v.detail, Detail::Snapshot { .. }) {
                continue;
            }
            // A set condition has no number to loosen: which syscalls or
            // paths a test may use is a decision, not a measurement, so the
            // violation is reported and the condition left as written.
            let Detail::Quantity {
                metric,
                measured,
                bound,
                upper,
            } = v.detail
            else {
                unwritable.insert((
                    result.file.canonical_path.clone(),
                    v.condition.line,
                    &v.condition.text,
                ));
                continue;
            };
            let key = (
                result.file.canonical_path.clone(),
                bound.literal.line,
                bound.literal.span.start,
            );
            by_literal
                .entry(key)
                .or_insert_with(|| (v.condition, metric, bound, upper, Vec::new()))
                .4
                .push(measured);
        }
    }
    for (path, line, condition) in unwritable {
        errln!(
            "warning: {}:{}: `{}` did not hold, and has no number to update",
            path.display(),
            line,
            one_line(condition)
        );
    }

    by_literal
        .into_iter()
        .filter_map(|((path, line, _), (condition, metric, bound, upper, samples))| {
            let unit = metric.unit();
            let Some(new_value) = bound_for(unit, upper, bound.inclusive, &samples) else {
                errln!(
                    "warning: {}:{}: no value satisfies `{}` for what was measured; not updated",
                    path.display(),
                    line,
                    condition.text
                );
                return None;
            };
            let new = unit.literal(new_value);
            let before = one_line(&condition.text);
            let after = before.replacen(&bound.literal.text, &new, 1);
            Some(Edit {
                path,
                kind: EditKind::Replace {
                    literal: bound.literal.clone(),
                    new,
                    summary: format!("{before}  ->  {after}"),
                },
            })
        })
        .collect()
}

/// `condition` with every run of whitespace a single space: a condition
/// written across lines is shown on one in a warning or the summary.
fn one_line(condition: &str) -> String {
    condition.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The edits `--add-decorators` makes: a block above every test that has
/// none, with a condition for each of [`Metric::GENERATED`] the run measured.
///
/// A test is skipped if any run of it failed (its numbers are
/// not those of a complete run), if the parser gave it no line, if it has a
/// block already, or if nothing was measured.
pub fn plan_additions(results: &[TestResult]) -> Vec<Edit> {
    let mut unmeasured = 0usize;
    struct Measured<'a> {
        file: &'a TestFile,
        samples: [Vec<u64>; Metric::GENERATED.len()],
        complete: bool,
    }
    let mut by_test: BTreeMap<(PathBuf, &str), Measured> = BTreeMap::new();
    for result in results {
        let key = (result.file.canonical_path.clone(), result.test);
        let entry = by_test.entry(key).or_insert_with(|| Measured {
            file: result.file,
            samples: Default::default(),
            complete: true,
        });
        if !result.commands_succeeded() {
            entry.complete = false;
            continue;
        }
        for (i, metric) in Metric::GENERATED.iter().enumerate() {
            if let Some(value) = metric.measure(result.duration, result.resources.as_ref()) {
                entry.samples[i].push(value);
            }
        }
    }

    let mut edits = Vec::new();
    for ((path, test), measured) in by_test {
        if !measured.complete {
            continue;
        }
        let file = measured.file;
        if file.has_decorator(test) {
            continue;
        }
        let Some(&line) = file.test_lines.get(test) else {
            continue;
        };
        let conditions: Vec<String> = Metric::GENERATED
            .iter()
            .zip(&measured.samples)
            .filter(|(_, samples)| !samples.is_empty())
            .filter_map(|(metric, samples)| {
                let inclusive = metric.generated_inclusive();
                // An upper bound always has a value, so this cannot be `None`.
                let value = bound_for(metric.unit(), true, inclusive, samples)?;
                let op = if inclusive { "<=" } else { "<" };
                Some(format!(
                    "{} {op} {}",
                    metric.name(),
                    metric.unit().literal(value)
                ))
            })
            .collect();
        if conditions.is_empty() {
            unmeasured += 1;
            continue;
        }
        // Indented like the definition it sits above.
        let indent: String = file
            .script
            .lines()
            .nth(line - 1)
            .map(|l| l[..l.len() - l.trim_start().len()].to_string())
            .unwrap_or_default();
        edits.push(Edit {
            path,
            kind: EditKind::Insert {
                line,
                text: format!("{indent}# attest({})", conditions.join(", ")),
            },
        });
    }
    if unmeasured > 0 {
        // The per-metric "not checked" warning says why in the update case;
        // a test with no block has no condition to be warned about.
        errln!(
            "warning: no decorator added for {unmeasured} test{}: the run measured none of {} (cgroup v2 unavailable or the controllers are not enabled; -d says which)",
            plural(unmeasured),
            Metric::GENERATED
                .iter()
                .map(|m| m.name())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    edits
}

/// Write `edits` into their files and return the ones that were written,
/// top-down within each file. Every edit of a file is applied to one read of
/// it, bottom-up, and the file is written back once; a file whose text no
/// longer has an update's old literal where the parse put it has changed
/// since, and is left alone with a warning rather than guessed at.
pub fn apply(edits: Vec<Edit>) -> Vec<Edit> {
    let mut by_file: BTreeMap<PathBuf, Vec<EditKind>> = BTreeMap::new();
    for edit in edits {
        by_file.entry(edit.path).or_default().push(edit.kind);
    }

    let mut applied = Vec::new();
    for (path, mut kinds) in by_file {
        match apply_to_file(&path, &mut kinds) {
            Ok(()) => applied.extend(kinds.into_iter().map(|kind| Edit {
                path: path.clone(),
                kind,
            })),
            Err(e) => errln!("warning: {}: {e}; not updated", path.display()),
        }
    }
    applied
}

/// Apply `kinds` to the file at `path`, leaving them sorted top-down.
fn apply_to_file(path: &Path, kinds: &mut [EditKind]) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path)?;
    // Keep the file's own line endings out of the arithmetic: lines are
    // split on `\n` and joined back with it, so a `\r` stays on its line.
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();

    // Bottom-up, and right-to-left within a line, so no edit moves another.
    // Inserting above a line and replacing within it are ordered insert
    // first at the same line number: the replacement's line is then one
    // further down, which is where the already-inserted text put it... but
    // only if the insert went first. Do replaces first instead, so neither
    // has to account for the other.
    kinds.sort_by_key(|k| match k {
        EditKind::Replace { literal, .. } => (literal.line, 1, literal.span.start),
        EditKind::Insert { line, .. } => (*line, 0, 0),
    });

    // Validate every replace before writing anything.
    for kind in kinds.iter() {
        if let EditKind::Replace {
            literal: Literal { line, span, text },
            ..
        } = kind
        {
            let have = lines
                .get(line - 1)
                .and_then(|l| l.get(span.clone()))
                .unwrap_or("");
            if have != text {
                anyhow::bail!(
                    "line {line} no longer reads `{text}` where it was parsed (the file changed during the run?)"
                );
            }
        }
    }

    for kind in kinds.iter().rev() {
        match kind {
            EditKind::Replace { literal, new, .. } => {
                lines[literal.line - 1].replace_range(literal.span.clone(), new);
            }
            EditKind::Insert { line, text } => lines.insert(line - 1, text.clone()),
        }
    }
    // `fs::write` truncates in place, so the file keeps its inode and mode
    // — an executable test file stays executable.
    std::fs::write(path, lines.join("\n"))?;
    Ok(())
}

/// Report what was written. On stdout, where the run's own summary went, or
/// on stderr under `--json` so the JSONL stays parseable.
pub fn print_summary(applied: &[Edit], json: bool) {
    let added = applied
        .iter()
        .filter(|a| matches!(a.kind, EditKind::Insert { .. }))
        .count();
    let updated = applied.len() - added;
    let files = applied
        .iter()
        .map(|a| &a.path)
        .collect::<std::collections::HashSet<_>>()
        .len();
    let headline = match (updated, added) {
        (0, 0) => "No decorators changed".to_string(),
        (u, 0) => format!(
            "Updated {u} condition{} in {files} file{}:",
            plural(u),
            plural(files)
        ),
        (0, a) => format!(
            "Added {a} decorator{} in {files} file{}:",
            plural(a),
            plural(files)
        ),
        (u, a) => format!(
            "Updated {u} condition{}, added {a} decorator{} in {files} file{}:",
            plural(u),
            plural(a),
            plural(files)
        ),
    };
    let cwd = std::env::current_dir().ok();
    let mut out = format!("\n{headline}");
    for a in applied {
        let what = match &a.kind {
            EditKind::Replace { summary, .. } => summary.clone(),
            EditKind::Insert { text, .. } => format!("+ {}", text.trim_start()),
        };
        out.push_str(&format!(
            "\n  {}:{}  {what}",
            shown(&a.path, cwd.as_deref()),
            a.kind.line()
        ));
    }
    emit_summary(&out, json);
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// One snapshot `--update-snapshots` writes: the file, and the copy of the
/// output the runner kept for it (see `RunConfig::update_snapshots`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SnapshotWrite {
    pub snapshot: PathBuf,
    pub from: PathBuf,
}

/// What [`plan_snapshots`] decided: the snapshots to write, and how many
/// broken ones it refused to. A refused snapshot is a `stdout` condition the
/// run excused that still does not hold in the file, so the run must not exit
/// as though it did.
#[derive(Debug, Default)]
pub struct SnapshotPlan {
    pub writes: Vec<SnapshotWrite>,
    pub refused: usize,
}

/// The snapshots `--update-snapshots` writes: each one a `stdout` condition
/// was broken on, from what the test printed.
///
/// Every run whose commands succeeded counts, keyed by the snapshot file, so
/// `--repeat` — or two tests naming the same file — has to agree on what goes
/// in it: a run that matched the snapshot beside one that did not, or two
/// runs that printed different things, are a flaky output that is not to be
/// enshrined, and the snapshot is left as it is with a warning and counted in
/// `refused`. So is one whose output a run could not keep (it is not under
/// `staging`).
pub fn plan_snapshots(results: &[TestResult], staging: &Path) -> SnapshotPlan {
    // Each snapshot's kept outputs, and whether a run matched it or could not
    // keep its output: either way, the outputs are not to be written.
    let mut by_snapshot: BTreeMap<PathBuf, (Vec<&PathBuf>, bool)> = BTreeMap::new();
    for result in results {
        if !result.commands_succeeded() {
            continue;
        }
        for condition in result.file.conditions_of(result.test) {
            let Kind::Stdout(item) = &condition.kind else {
                continue;
            };
            let (outputs, spoiled) = by_snapshot
                .entry(snapshot_path(item, result.file.dir()))
                .or_default();
            let broken = result
                .violations
                .iter()
                .find(|v| std::ptr::eq(v.condition, condition));
            match broken.map(|v| &v.detail) {
                Some(Detail::Snapshot { actual, .. }) if actual.starts_with(staging) => {
                    outputs.push(actual)
                }
                _ => *spoiled = true,
            }
        }
    }

    let mut plan = SnapshotPlan::default();
    for (snapshot, (outputs, spoiled)) in by_snapshot {
        let Some(first) = outputs.first() else {
            continue;
        };
        let agree = !spoiled
            && outputs[1..]
                .iter()
                .all(|other| same_contents(first, other).unwrap_or(false));
        if !agree {
            errln!(
                "warning: {}: the runs printed different output; snapshot not recorded",
                snapshot.display()
            );
            plan.refused += 1;
            continue;
        }
        plan.writes.push(SnapshotWrite {
            snapshot,
            from: first.to_path_buf(),
        });
    }
    plan
}

fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    Ok(first_difference(std::fs::File::open(a)?, std::fs::File::open(b)?)?.is_none())
}

/// Write each snapshot from its kept output, creating the directories it is
/// in, and return the ones written. A failure is a warning: the rest are
/// still written.
pub fn write_snapshots(writes: Vec<SnapshotWrite>) -> Vec<PathBuf> {
    let mut written = Vec::new();
    for w in writes {
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = w.snapshot.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut from = std::fs::File::open(&w.from)?;
            let mut to = std::fs::File::create(&w.snapshot)?;
            std::io::copy(&mut from, &mut to)?;
            Ok(())
        })();
        match result {
            Ok(()) => written.push(w.snapshot),
            Err(e) => errln!(
                "warning: {}: {e}; snapshot not recorded",
                w.snapshot.display()
            ),
        }
    }
    written
}

/// Report the snapshots written, where [`print_summary`] reports its edits.
pub fn print_snapshot_summary(written: &[PathBuf], json: bool) {
    let mut out = String::from("\n");
    if written.is_empty() {
        out.push_str("No snapshots changed");
    } else {
        out.push_str(&format!(
            "Recorded {} snapshot{}:",
            written.len(),
            plural(written.len())
        ));
    }
    let cwd = std::env::current_dir().ok();
    for path in written {
        out.push_str(&format!("\n  {}", shown(path, cwd.as_deref())));
    }
    emit_summary(&out, json);
}

/// A path the results carry, as a summary names it. Paths are the canonical
/// ones; under the current directory they read better the way the run itself
/// names the file.
fn shown(path: &Path, cwd: Option<&Path>) -> String {
    let path = cwd
        .and_then(|cwd| path.strip_prefix(cwd).ok())
        .unwrap_or(path);
    crate::output::escape_label(&path.to_string_lossy()).into_owned()
}

/// A summary goes on stdout, where the run's own summary went, or on stderr
/// under `--json` so the JSONL stays parseable.
fn emit_summary(out: &str, json: bool) {
    if json {
        errln!("{out}");
    } else {
        outln!("{out}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroup::ResourceStats;
    use crate::runner::Outcome;
    use std::time::Duration;

    #[test]
    fn upper_bounds_get_headroom_rounded_to_two_figures() {
        // 12.2ms × 1.25 = 15.25ms, up to 16ms.
        assert_eq!(
            bound_for(Unit::Duration, true, false, &[12_200]),
            Some(16_000)
        );
        // Across repeats the largest sample sets it: 9ms × 1.25 = 11.25, 12ms.
        assert_eq!(
            bound_for(Unit::Duration, true, false, &[4_000, 9_000, 7_000]),
            Some(12_000)
        );
        // Rounding is on the base unit: 4.3MiB × 1.25 = 5,636,096B, up to
        // 5,700,000.
        assert_eq!(
            bound_for(Unit::Bytes, true, false, &[4_508_877]),
            Some(5_700_000)
        );
        // Small values round at the integer.
        assert_eq!(bound_for(Unit::Duration, true, false, &[3]), Some(4));
    }

    #[test]
    fn lower_bounds_get_headroom_the_other_way() {
        // 12.2ms × 0.8 = 9.76ms, down to 9.7ms.
        assert_eq!(
            bound_for(Unit::Duration, false, false, &[12_200]),
            Some(9_700)
        );
        // The smallest sample sets it.
        assert_eq!(
            bound_for(Unit::Duration, false, true, &[12_200, 5_000, 8_000]),
            Some(4_000)
        );
    }

    #[test]
    fn counts_are_exact() {
        assert_eq!(bound_for(Unit::Count, true, true, &[3, 5, 4]), Some(5));
        assert_eq!(bound_for(Unit::Count, true, false, &[3, 5, 4]), Some(6));
        assert_eq!(bound_for(Unit::Count, false, true, &[3, 5, 4]), Some(3));
        assert_eq!(bound_for(Unit::Count, false, false, &[3, 5, 4]), Some(2));
    }

    #[test]
    fn a_bound_always_admits_every_sample() {
        // Headroom on zero is zero, which `< 0` cannot admit: fall back to
        // the exact bound past it.
        assert_eq!(bound_for(Unit::Duration, true, false, &[0]), Some(1));
        assert_eq!(bound_for(Unit::Bytes, true, true, &[0]), Some(0));
        // A lower bound that would round to the sample itself under `>`.
        assert_eq!(bound_for(Unit::Duration, false, false, &[1]), Some(0));
        // And the one bound nothing satisfies.
        assert_eq!(bound_for(Unit::Duration, false, false, &[0]), None);
        for samples in [&[0u64][..], &[1], &[9], &[10], &[99], &[100], &[123_456]] {
            for (upper, inclusive) in [(true, true), (true, false), (false, true), (false, false)] {
                let Some(value) = bound_for(Unit::Duration, upper, inclusive, samples) else {
                    assert_eq!((samples, upper, inclusive), (&[0u64][..], false, false));
                    continue;
                };
                let b = Bound {
                    value,
                    inclusive,
                    literal: Literal::default(),
                };
                for &s in samples {
                    assert!(
                        b.admits(s, upper),
                        "{samples:?} {upper} {inclusive} -> {value}"
                    );
                }
            }
        }
    }

    #[test]
    fn round_sig_rounds_to_two_figures() {
        assert_eq!(round_sig(15_250.0, true), 16_000);
        assert_eq!(round_sig(15_250.0, false), 15_000);
        assert_eq!(round_sig(9.76, true), 10);
        assert_eq!(round_sig(9.76, false), 9);
        assert_eq!(round_sig(100.0, true), 100);
        assert_eq!(round_sig(101.0, true), 110);
        assert_eq!(round_sig(99.0, false), 99);
    }

    /// A passed result for `test` in `path` with one violation of `condition`
    /// (`cpu < 10ms` style, the literal being the last token) that measured
    /// `measured`.
    fn violated<'a>(
        file: &'a TestFile,
        test: &'a str,
        line: usize,
        condition: &str,
        measured: u64,
    ) -> TestResult<'a> {
        // Parsed at `line`, and leaked so the violation can borrow it for as
        // long as the result does, as a real one borrows its file's parse.
        let source = format!("{}# attest({condition})", "\n".repeat(line - 1));
        let parsed = crate::decorator::scan(&source)
            .unwrap()
            .pop()
            .unwrap()
            .conditions
            .pop()
            .unwrap();
        let condition: &'a Condition = Box::leak(Box::new(parsed));
        let crate::decorator::Kind::Quantity { metric, bounds } = &condition.kind else {
            unreachable!()
        };
        let upper = bounds.upper.is_some();
        let bound = if upper { &bounds.upper } else { &bounds.lower };
        let mut r = result(file, test);
        r.violations.push(Violation {
            condition,
            message: String::new(),
            detail: Detail::Quantity {
                metric: *metric,
                measured,
                bound: bound.as_ref().unwrap(),
                upper,
            },
        });
        r
    }

    /// A [`EditKind::Replace`] of `old` at `span` of `line` with `new`.
    fn replace(line: usize, span: std::ops::Range<usize>, old: &str, new: &str) -> EditKind {
        EditKind::Replace {
            literal: Literal {
                line,
                span,
                text: old.into(),
            },
            new: new.into(),
            summary: format!("cpu < {old}  ->  cpu < {new}"),
        }
    }

    fn result<'a>(file: &'a TestFile, test: &'a str) -> TestResult<'a> {
        TestResult {
            name: test.to_string(),
            test,
            file,
            outcome: Outcome::Pass,
            duration: Duration::from_millis(1),
            context: PathBuf::from("/nonexistent"),
            resources: None,
            syscalls: None,
            violations: Vec::new(),
            killed_at_bound: false,
        }
    }

    #[test]
    fn updates_fold_repeats_and_replace_only_the_literal() {
        let tf = TestFile {
            path: "a.test".into(),
            ..Default::default()
        };
        let results = vec![
            violated(&tf, "test_x", 3, "cpu < 10ms", 12_200),
            violated(&tf, "test_x", 3, "cpu < 10ms", 14_000),
            violated(&tf, "test_x", 3, "cpu < 10ms", 11_000),
        ];
        let edits = plan_updates(&results);
        assert_eq!(edits.len(), 1);
        let EditKind::Replace {
            literal,
            new,
            summary,
        } = &edits[0].kind
        else {
            panic!()
        };
        assert_eq!((literal.line, literal.span.clone()), (3, 15..19));
        assert_eq!(literal.text, "10ms");
        // max 14ms × 1.25 = 17.5ms → 18ms.
        assert_eq!(new, "18ms");
        assert_eq!(summary, "cpu < 10ms  ->  cpu < 18ms");
    }

    #[test]
    fn only_a_violation_with_a_number_to_rewrite_is_updatable() {
        let tf = TestFile::default();
        let quantity = |condition, measured| {
            violated(&tf, "test_x", 1, condition, measured)
                .violations
                .pop()
                .unwrap()
        };
        assert!(updatable(&quantity("cpu < 10ms", 12_200)));
        assert!(updatable(&quantity("cpu > 10ms", 5)));
        // Nothing is less than nothing: `> x` under a sample of 0 has no
        // rewrite, and `plan_updates` skips it.
        assert!(!updatable(&quantity("cpu > 10ms", 0)));
        let mut set = quantity("cpu < 10ms", 12_200);
        set.detail = Detail::Set {
            offenders: vec!["/tmp/zzz".into()],
        };
        assert!(!updatable(&set));
    }

    #[test]
    fn apply_rewrites_in_place_and_keeps_the_rest_of_the_line() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("a.test");
        let source = "#!/bin/sh\n\n# attest(cpu < 10ms, 2 <= pids)\ntest_x() {\n\ttrue\n}\n";
        std::fs::write(&path, source).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let p = path.to_str().unwrap();
        let edits = vec![
            // Two replacements on one line: right-to-left keeps the left
            // one's span valid.
            Edit {
                path: path.clone(),
                kind: replace(3, 15..19, "10ms", "16ms"),
            },
            Edit {
                path: path.clone(),
                kind: replace(3, 21..22, "2", "1"),
            },
        ];
        let applied = apply(edits);
        assert_eq!(applied.len(), 2, "{p}");
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            after,
            "#!/bin/sh\n\n# attest(cpu < 16ms, 1 <= pids)\ntest_x() {\n\ttrue\n}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[test]
    fn apply_leaves_a_file_that_changed_alone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("a.test");
        let source = "# attest(cpu < 99ms)\ntest_x() {\n\ttrue\n}\n";
        std::fs::write(&path, source).unwrap();
        let edits = vec![Edit {
            path: path.clone(),
            kind: replace(1, 15..19, "10ms", "16ms"),
        }];
        assert!(apply(edits).is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }

    #[test]
    fn inserts_and_replaces_in_one_file_do_not_move_each_other() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("a.test");
        let source = "test_a() {\n\ttrue\n}\n\n# attest(cpu < 10ms)\ntest_b() {\n\ttrue\n}\n\n  test_c() {\n\ttrue\n}\n";
        std::fs::write(&path, source).unwrap();
        let edits = vec![
            Edit {
                path: path.clone(),
                kind: EditKind::Insert {
                    line: 10,
                    text: "  # attest(pids <= 2)".into(),
                },
            },
            Edit {
                path: path.clone(),
                kind: replace(5, 15..19, "10ms", "16ms"),
            },
            Edit {
                path: path.clone(),
                kind: EditKind::Insert {
                    line: 1,
                    text: "# attest(cpu < 2ms)".into(),
                },
            },
        ];
        let applied = apply(edits);
        assert_eq!(applied.len(), 3);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# attest(cpu < 2ms)\ntest_a() {\n\ttrue\n}\n\n# attest(cpu < 16ms)\ntest_b() {\n\ttrue\n}\n\n  # attest(pids <= 2)\n  test_c() {\n\ttrue\n}\n"
        );
        // Reported top-down, at the line numbers of the file as it was.
        let lines: Vec<usize> = applied.iter().map(|a| a.kind.line()).collect();
        assert_eq!(lines, [1, 5, 10]);
    }

    fn parsed(dir: &Path, name: &str, source: &str) -> TestFile {
        let path = dir.join(name);
        std::fs::write(&path, source).unwrap();
        crate::parser::parse_test_file(&path, &crate::parser::Prescan::default()).unwrap()
    }

    #[test]
    fn additions_cover_tests_without_a_block_from_what_was_measured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tf = parsed(
            tmp.path(),
            "a.test",
            "#!/bin/sh\n\n# attest(cpu < 10ms)\ntest_has() {\n\ttrue\n}\n\n## documented\ntest_none() {\n\ttrue\n}\n\ntest_failed() {\n\tfalse\n}\n\ntest_unmeasured() {\n\ttrue\n}\n",
        );
        let stats = ResourceStats {
            cpu_user_usec: Some(8_000),
            cpu_system_usec: Some(4_000),
            memory_peak: Some(3 * 1024 * 1024),
            pids_peak: Some(4),
            ..Default::default()
        };
        let with = |test: &'static str, pids: u64| {
            let mut r = result(&tf, test);
            r.resources = Some(ResourceStats {
                pids_peak: Some(pids),
                ..stats.clone()
            });
            r
        };
        let mut failed = with("test_failed", 1);
        failed.outcome = Outcome::Fail;
        let results = vec![
            with("test_has", 1),
            with("test_none", 4),
            with("test_none", 6),
            failed,
            result(&tf, "test_unmeasured"),
        ];
        let edits = plan_additions(&results);
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(
            edits[0].kind,
            EditKind::Insert {
                line: 9,
                // cpu 12ms × 1.25 = 15ms; mem 3MiB × 1.25 = 3.75MiB → 4,000,000B
                // = 3.81MiB; pids max 6.
                text: "# attest(cpu < 15ms, mem < 3.81MiB, pids <= 6)".into(),
            }
        );
    }

    /// What is written has to be what the parser reads back: a block above
    /// the right test, through a doc comment, at the test's own indentation.
    #[test]
    fn an_added_block_parses_back_onto_its_test() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tf = parsed(
            tmp.path(),
            "a.test",
            "#!/bin/sh\n\n## documented\ntest_a() {\n\ttrue\n}\n\nif true; then\n  test_b() {\n    true\n  }\nfi\n",
        );
        let stats = ResourceStats {
            cpu_user_usec: Some(1_000),
            cpu_system_usec: Some(1_000),
            pids_peak: Some(2),
            ..Default::default()
        };
        let results: Vec<TestResult> = ["test_a", "test_b"]
            .into_iter()
            .map(|t| {
                let mut r = result(&tf, t);
                r.resources = Some(stats.clone());
                r
            })
            .collect();
        let edits = plan_additions(&results);
        assert_eq!(edits.len(), 2);
        let applied = apply(edits);
        assert_eq!(applied.len(), 2);

        // The block goes directly above the definition, under a doc comment
        // rather than over it: the line above a definition is known to be
        // the definition's, while a comment further up may belong to
        // whatever came before.
        let after = std::fs::read_to_string(&tf.path).unwrap();
        assert_eq!(
            after,
            "#!/bin/sh\n\n## documented\n# attest(cpu < 2.5ms, pids <= 2)\ntest_a() {\n\ttrue\n}\n\nif true; then\n  # attest(cpu < 2.5ms, pids <= 2)\n  test_b() {\n    true\n  }\nfi\n"
        );
        let reparsed =
            crate::parser::parse_test_file(&tf.path, &crate::parser::Prescan::default()).unwrap();
        for test in ["test_a", "test_b"] {
            let texts: Vec<&str> = reparsed
                .conditions_of(test)
                .map(|c| c.text.as_str())
                .collect();
            assert_eq!(texts, ["cpu < 2.5ms", "pids <= 2"], "{test}");
        }
    }

    #[test]
    fn additions_skip_metrics_the_run_did_not_measure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tf = parsed(tmp.path(), "a.test", "test_x() {\n\ttrue\n}\n");
        let mut r = result(&tf, "test_x");
        r.resources = Some(ResourceStats {
            pids_peak: Some(2),
            ..Default::default()
        });
        let edits = plan_additions(&[r]);
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].kind,
            EditKind::Insert {
                line: 1,
                text: "# attest(pids <= 2)".into(),
            }
        );
    }
}
