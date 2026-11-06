use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::Context;
use brush_parser::ast::{
    Command, CommandPrefixOrSuffixItem, CompoundCommand, CompoundList, CompoundListItem,
    FunctionDefinition, IoFileRedirectTarget, IoRedirect, Pipeline, Program, SeparatorOperator,
    SourceLocation,
};
use brush_parser::{Parser, ParserOptions};

use crate::decorator::{self, Decorator};

/// File containing tests.
#[derive(Default)]
pub struct TestFile {
    /// The file this was parsed from. Every test in it shares it, so it is kept
    /// here rather than repeated per test.
    pub path: PathBuf,
    /// [`TestFile::path`] canonicalized, where it can be: the `$0` a test sees
    /// (it runs in a fresh working directory) and the `file` `--json` reports.
    /// Empty, like the script and the shell, for a file the scan ruled out.
    pub canonical_path: PathBuf,
    /// Names of the test functions, in source order — one per name the shell
    /// would actually run (see [`parse_test_file`]).
    pub tests: Vec<String>,
    /// Test names defined more than once in the file, each once, in source
    /// order of their second definition. Every earlier body is dead code —
    /// the shell runs the last one — which is almost always a copy-paste
    /// whose author believes both run, so the caller warns about it. Kept
    /// here rather than logged by the parse: the log is silent at the
    /// default level, and completion parses files too, where a warning on
    /// stderr would land in the middle of the user's command line.
    pub shadowed: Vec<String>,
    /// The shell source that defines this file's functions, which the runner
    /// carries into the script it runs a test with (see
    /// [`build_functions_source`]). It is the same text for every test in the
    /// file, so it is rendered once here instead of per test: rendering it
    /// walks each function's AST to find its source span, which cost more than
    /// reading the file it is built from — and a file holding 25 tests paid it
    /// 25 times over, once more for every `--repeat`. Keeping the text rather
    /// than the AST it came from is also what lets the parse be thrown away:
    /// nothing downstream needs the nodes.
    ///
    /// Empty when [`TestFile::tests`] is: the definitions exist to be run by a
    /// run of one of this file's tests, so a file with no test in it has
    /// nothing to run them (see [`parse_test_file`]).
    pub script: String,
    /// The 0-based inclusive line range each function definition occupies in
    /// [`TestFile::script`], in source order.
    ///
    /// Recorded as the script is rendered, because that is the one place the
    /// answer is certain: a located function sits at its source lines, and one
    /// the parser gave no span for sits wherever the fallback rendering put
    /// it. The failure snippet clamps its window to the function around the
    /// failing line, and it used to re-read the file and parse it a second time
    /// to find these — bounds for the *source*, which are only the bounds of
    /// the script the shell ran when every function was located.
    pub functions: Vec<(usize, usize)>,
    /// The 0-based lines of [`TestFile::script`], ascending, that lie inside
    /// one of [`TestFile::functions`] but in front of its first command: the
    /// `test_x() {` a body starts under. The shell never traces such a line
    /// as part of the body, so a trace line numbered there is not the test's
    /// own — it is an `EXIT` trap action, whose `$LINENO` restarts at 1 and
    /// lands on a file's first line (see
    /// [`crate::diagnostics::parse_xtrace_failure`]). Only functions copied
    /// from their source lines have any, since only those have positions.
    pub headers: Vec<usize>,
    /// Byte offsets into [`TestFile::script`], ascending, right after each
    /// negated statement (`! cmd`) of a function body. The runner inserts
    /// [`NEGATION_GUARD`] at each of them in the script it runs (see
    /// [`negated_statements`]); the script itself stays as written, because
    /// it is also the text a failure snippet shows.
    pub negations: Vec<usize>,
    /// The shell the runner execs to define [`TestFile::script`] and call one
    /// of [`TestFile::tests`] (see [`crate::discovery::script_shell`]).
    ///
    /// Kept here for the same reason the script is: it depends only on the
    /// file, and deriving it needs the file's first line — which the runner
    /// used to reopen and re-read on every spawn, and so once more for every
    /// `--repeat`. The text this parse read is already the first line.
    pub shell: String,
    /// The options the file's shebang gives [`TestFile::shell`]
    /// (`#!/usr/bin/env -S bash -euo pipefail`), which the runner passes in
    /// front of its `-c`.
    pub shell_options: Vec<String>,
    /// The `#attest(...)` blocks in the file, each with the name of the test
    /// it sits above (see [`attach_decorators`]). A test may have several.
    pub decorators: Vec<(String, Decorator)>,
    /// The 1-based line each test's definition starts on, for the tests the
    /// parser located. `--add-decorators` writes a block directly above it;
    /// a test with no entry (no span from the parser) gets none.
    pub test_lines: HashMap<String, usize>,
}

impl TestFile {
    /// A file with nothing in it, for a unit test that needs a result but not
    /// the parse behind it.
    #[cfg(test)]
    pub fn empty() -> &'static TestFile {
        static EMPTY: std::sync::LazyLock<TestFile> = std::sync::LazyLock::new(TestFile::default);
        &EMPTY
    }

    /// The directory the file is in, which a `stdout` snapshot spelled `./x`
    /// is relative to.
    pub fn dir(&self) -> &Path {
        self.canonical_path.parent().unwrap_or(Path::new("/"))
    }

    /// Does `test` have an `#attest(...)` block above it?
    pub fn has_decorator(&self, test: &str) -> bool {
        self.decorators.iter().any(|(name, _)| name == test)
    }

    /// Every condition asserted on `test`, across all of its blocks, in
    /// source order.
    pub fn conditions_of<'a>(
        &'a self,
        test: &'a str,
    ) -> impl Iterator<Item = &'a crate::decorator::Condition> + 'a {
        self.decorators
            .iter()
            .filter(move |(name, _)| name == test)
            .flat_map(|(_, d)| d.conditions.iter())
    }

    /// Line range of the function definition enclosing `line` (0-based, a
    /// line of [`TestFile::script`]), or `None` if the line is inside none.
    pub fn enclosing_function(&self, line: usize) -> Option<(usize, usize)> {
        self.functions
            .iter()
            .copied()
            .find(|&(start, end)| (start..=end).contains(&line))
    }

    /// [`TestFile::enclosing_function`] for a line the shell reports having
    /// run: `None` as well for one of [`TestFile::headers`], which holds no
    /// command a function body could have run.
    pub fn running_function(&self, line: usize) -> Option<(usize, usize)> {
        if self.headers.binary_search(&line).is_ok() {
            return None;
        }
        self.enclosing_function(line)
    }
}

/// A pattern for selecting tests, parsed from `[<file>/]<name-pattern>`.
///
/// - `file`: if present, the test's file must end with this path
/// - `name`: if present, matches the test function name; `*` is a wildcard;
///   a pattern without `*` matches any name that starts with the pattern
///
/// A leading `./` marks the argument as a path: all of it is the `file` half
/// and `name` is left unconstrained, so `./a/x.test` == `a/x.test/`.
pub struct TestPattern {
    pub file: Option<PathBuf>,
    pub name: Option<String>,
}

impl TestPattern {
    pub fn parse(s: &str) -> Self {
        // A leading `./` marks the argument as a path, so all of it is the file
        // half and there is no name to split off: `./a/x.test` == `a/x.test/`.
        // The marker has to win over the split however many components follow
        // it — honouring it only for a bare name (`./x.test`) made the whole
        // thing collapse back into a file/name split the moment a directory was
        // put in front, which is where a `./` comes from in the first place.
        //
        // Without the marker the last `/` splits file from name, and an
        // argument with no `/` at all is a bare test name. Either side may come
        // out empty (`foo.sh/`, `/test_x`), which means "unconstrained"; a name
        // is attached to a path by spelling the selector out without the `./`
        // (`a/x.test/test_foo`), which is the form `list` prints.
        let (file_part, name_part) = match strip_dot_slash(s) {
            Some(path) => (path, ""),
            None => s.rsplit_once('/').unwrap_or(("", s)),
        };
        Self {
            file: (!file_part.is_empty()).then(|| PathBuf::from(file_part)),
            name: (!name_part.is_empty()).then(|| name_part.to_string()),
        }
    }

    pub fn matches(&self, file: &Path, name: &str) -> bool {
        if let Some(ref file_pat) = self.file
            && !file.ends_with(file_pat)
        {
            return false;
        }
        if let Some(ref name_pat) = self.name
            && !wildcard_match(name_pat, name)
        {
            return false;
        }
        true
    }
}

/// The file half of a selector: the path a test was discovered at, with a
/// leading `./` dropped.
///
/// The path, not just the base name. Two things need it that way: the file half
/// of a selector is matched as a path *suffix*, so a bare `x.test/test_foo`
/// names every `x.test` in the tree while `a/x.test/test_foo` names exactly
/// one; and a positional target has to have a real path on its left
/// (`split_path_arg` only splits where the left side is an existing file), so
/// only a selector carrying the directories it was found under can be pasted
/// back as `attest <selector>` from the directory it was printed in.
///
/// Dropping the `./` is not cosmetic. Behind one, [`TestPattern::parse`] takes
/// the *whole* argument as a path, so `./a/x.test/test_foo` as a `--filter`
/// asks for a file named `a/x.test/test_foo` and matches nothing. A walk
/// rooted at `.` yields `./a/x.test`, so the marker is exactly what discovery
/// hands over.
pub(crate) fn selector_path(file: &Path) -> String {
    let path = file.to_string_lossy();
    strip_dot_slash(&path).unwrap_or(&path).to_string()
}

/// What follows the `./` marker that opens `s`, or `None` when it has none.
///
/// A run of markers and the slashes behind them is one marker: `.//a/x.test`
/// and `././a/x.test` are the same path as `./a/x.test` to the filesystem, and
/// they are what `"$dir/x.test"` spells when `$dir` is `./` or `./.`. Stripping
/// only the first `./` left the rest in front of the selector — `.//a`
/// became `/a`, an absolute path that names nothing and that no discovered
/// path ends with, and `././a` became `./a`, which [`TestPattern::parse`] then
/// read as all path — so such a target selected nothing and `list` printed
/// selectors that pointed at `/a/x.test`.
pub(crate) fn strip_dot_slash(s: &str) -> Option<&str> {
    let mut rest = s.strip_prefix("./")?;
    loop {
        rest = rest.trim_start_matches('/');
        match rest.strip_prefix("./") {
            Some(next) => rest = next,
            None => return Some(rest),
        }
    }
}

/// Format a `(file, test name)` pair as the `<file>/<name>` selector that
/// `--filter` and the positional target accept.
///
/// The one spelling of the join, as `split_file_and_name` is the one spelling
/// of the split: `list` prints these, completion offers them, and
/// [`TestPattern::parse`] reads them back, so the three have to agree about
/// what a selector looks like — including the `./` rule above, which an
/// open-coded `format!("{file}/{name}")` quietly got wrong.
pub(crate) fn selector(file: &Path, name: &str) -> String {
    format!("{}/{name}", selector_path(file))
}

/// What a selection rules out about a file before the file is parsed: where it
/// sits, and what its text spells.
///
/// Parsing is nearly all of what a run does before it spawns anything —
/// `brush_parser` costs a few microseconds a line and the walk hands it every
/// script in the tree — and a `--filter` normally excludes almost all of it.
/// Both halves of a [`TestPattern`] narrow the candidates without a parse: the
/// file half is a path suffix, and the name half says what the name of the
/// definition in the text has to start with, which is the same question the
/// bare `test…` scan already answers.
///
/// It may only ever err towards the parse, exactly as that scan may: a file it
/// admits but that holds nothing selectable costs a parse that would have
/// happened anyway, while one it wrongly rejects loses a test. The price of a
/// rejection is that nothing is reported about the file either — an
/// unparseable script the filter excludes is no longer named on stderr, and
/// neither is a test such a file defines twice. That is the bargain the
/// `test…` scan already makes: a file no selected test can come out of is a
/// file the run has nothing to say about.
pub struct Prescan {
    /// The pattern's file half: the file's path must end with it (whole
    /// components, no wildcards — see [`TestPattern`]).
    file: Option<PathBuf>,
    /// The literal prefix a definition's name has to start with for this
    /// selection to be able to pick it.
    ///
    /// `None` when the filter's name half and the `test…` rule exclude one
    /// another (`--filter overlay`): no name satisfies both, so no file in the
    /// tree is worth parsing.
    name_prefix: Option<String>,
}

impl Default for Prescan {
    /// Unconstrained — every test in every file is selectable, which is what
    /// `list` without a filter and shell completion ask for. The `test…` rule
    /// still applies: it is a property of what a test *is*, not of the
    /// selection.
    fn default() -> Self {
        Self {
            file: None,
            name_prefix: Some(TEST_PREFIX.to_string()),
        }
    }
}

impl Prescan {
    /// What `pattern` rules out.
    pub fn of(pattern: &TestPattern) -> Self {
        // [`wildcard_match`] requires a matching name to start with
        // everything in front of the pattern's first `*`, and a pattern with
        // no `*` at all matches as a prefix, so the whole of it is literal.
        let literal = pattern
            .name
            .as_deref()
            .map_or("", |n| n.split('*').next().unwrap_or(""));
        // That prefix and `test` are both prefixes of the same name, so one
        // has to contain the other and the longer of the two is the whole
        // constraint. If neither extends the other, no name can carry both.
        let name_prefix = if literal.starts_with(TEST_PREFIX) {
            Some(literal.to_string())
        } else if TEST_PREFIX.starts_with(literal) {
            Some(TEST_PREFIX.to_string())
        } else {
            None
        };
        Self {
            file: pattern.file.clone(),
            name_prefix,
        }
    }

    /// Could a test this selection picks be defined in the file at `path`?
    ///
    /// Settled from the path alone, so a file it rejects is never even read.
    /// The same `Path::ends_with` suffix [`TestPattern::matches`] applies, so
    /// the two cannot disagree about which files a filter names.
    pub fn admits(&self, path: &Path) -> bool {
        self.file
            .as_ref()
            .is_none_or(|suffix| path.ends_with(suffix))
    }

    /// Could `source` define a function this selection picks?
    ///
    /// A full parse is the only thing that *answers* that, but it costs
    /// roughly a microsecond per line of script, and a directory walk would
    /// otherwise parse every shell script it turns up — the vast majority of
    /// which, in a repository of any size, define no test at all, and under a
    /// filter none that is wanted. So the text is scanned first for the one
    /// shape a definition can have: the literal prefix at the head of a word,
    /// the rest of a name, then (across any blanks or newlines) the `(` of
    /// `test_foo()` or the `{` of `function test_foo {`.
    ///
    /// The scan only ever has to agree with the parser about what *cannot* be
    /// there. Hence the deliberate crudeness — the name bytes are "not a
    /// blank, not a metacharacter", the word head is "not preceded by a name
    /// byte", and anything may sit between the name and its brace. A name the
    /// shell only spells `test…` after quote removal (`te'st'_foo`) is not a
    /// false negative: brush keeps the quotes in the name, so such a function
    /// is not a test today either.
    fn may_define(&self, source: &str) -> bool {
        let Some(prefix) = self.name_prefix.as_deref() else {
            return false;
        };
        let b = source.as_bytes();
        for (i, _) in source.match_indices(prefix) {
            // The tail of a longer word, as in `latest_release() {`.
            if i > 0 && is_name_byte(b[i - 1]) {
                continue;
            }
            let mut j = i + prefix.len();
            while j < b.len() && is_name_byte(b[j]) {
                j += 1;
            }
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if matches!(b.get(j), Some(b'(' | b'{')) {
                return true;
            }
        }
        false
    }
}

/// Match `text` against `pattern`.  `*` matches any sequence of characters.
/// A pattern with no `*` is treated as a prefix (implicit trailing `*`).
fn wildcard_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return text.starts_with(pattern);
    }
    let segments: Vec<&str> = pattern.split('*').collect();
    if !text.starts_with(segments[0]) {
        return false;
    }
    let mut remaining = &text[segments[0].len()..];
    for seg in &segments[1..segments.len() - 1] {
        if seg.is_empty() {
            continue;
        }
        match remaining.find(seg) {
            Some(i) => remaining = &remaining[i + seg.len()..],
            None => return false,
        }
    }
    remaining.ends_with(segments[segments.len() - 1])
}

/// Parse shell source and return every function definition it contains, in
/// source order.
fn parse_functions(source: &str) -> anyhow::Result<Vec<FunctionDefinition>> {
    let reader = BufReader::new(source.as_bytes());
    let options = ParserOptions::default();
    let mut parser = Parser::new(reader, &options);
    let program = parser.parse_program().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(extract_functions(&program))
}

/// What a function's name has to start with for it to be a test. One
/// spelling, shared by the scan that decides whether a file is worth parsing
/// and by the walk over what the parse found.
const TEST_PREFIX: &str = "test";

/// Is `b` a byte a function name can be spelled with?
///
/// Everything that is not a blank and not one of the shell's own
/// metacharacters: a shell takes almost anything else as a function name
/// (`test-dash`, `test.dot`, `tëst` — and brush parses all three), so the set
/// is defined by what it excludes rather than by what it allows.
fn is_name_byte(b: u8) -> bool {
    !b.is_ascii_whitespace()
        && !matches!(
            b,
            b'(' | b')'
                | b'{'
                | b'}'
                | b'|'
                | b'&'
                | b';'
                | b'<'
                | b'>'
                | b'#'
                | b'\''
                | b'"'
                | b'`'
                | b'$'
                | b'\\'
        )
}

/// A malformed `#attest(...)` block in the file at `path`.
///
/// Its own type, where a shell syntax error is only a message, because the
/// two are not equally likely to be somebody else's file: a script the
/// parser cannot read may be zsh, or generated, or unrelated to the tests,
/// but `#attest(` is attest's own syntax, written above a function by
/// someone who meant it to be a test. So a directory walk skips the first
/// and stops at this one (see `parse_discovered` in `main.rs`): skipped, the
/// file's tests would all go unrun behind a green run, which is a worse
/// outcome than the unchecked assertion that makes a malformed block an
/// error in the first place.
#[derive(Debug)]
pub struct DecoratorError {
    path: PathBuf,
    error: decorator::Error,
}

impl std::fmt::Display for DecoratorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "parse error in {}: {}", self.path.display(), self.error)
    }
}

impl std::error::Error for DecoratorError {}

/// Parse `path` for the tests `scan` can select out of it.
///
/// `scan` decides only whether the parse happens at all, never what it finds:
/// a file it admits is parsed whole and reports every test in it, since the
/// pattern still has the final say (see [`Prescan`]).
pub fn parse_test_file(path: &Path, scan: &Prescan) -> anyhow::Result<TestFile> {
    let contents =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;

    // Nothing in this file can be selected, so there is nothing a parse of it
    // could tell a run: the tests are the names it does not hold, and the
    // definitions are only ever run to call one of them.
    if !scan.may_define(&contents) {
        return Ok(TestFile {
            path: path.to_path_buf(),
            ..Default::default()
        });
    }

    let parse_error =
        |e: &dyn std::fmt::Display| anyhow::anyhow!("parse error in {}: {e}", path.display());

    // A decorator is a comment, and the shell parse drops every comment on its
    // way to the functions: the blocks come from the text, and are tied to the
    // function the parse puts directly below each. A malformed block is a
    // parse error of the file — the alternative, an assertion the run silently
    // never checks, is the one thing a decorator must not become. The blocks
    // are scanned before the shell parse because the likeliest mistake, a
    // multi-line block whose continuation lines lack their `#`, is a shell
    // syntax error too, and "`#attest(` is not closed" names it better than
    // "syntax error at line 3" does.
    let decorator_error = |error| DecoratorError {
        path: path.to_path_buf(),
        error,
    };
    let blocks = decorator::scan(&contents).map_err(decorator_error)?;

    let functions = parse_functions(&contents).map_err(|e| parse_error(&e))?;

    // Where each located function starts, 1-based. `location()` is the name's
    // span joined with the body's, and the name is on the definition's first
    // line whether or not a `function` keyword precedes it.
    let starts: HashMap<usize, &str> = functions
        .iter()
        .filter_map(|f| Some((f.location()?.start.line, f.fname.value.as_str())))
        .collect();

    let mut keep = HashSet::new();
    let decorators =
        attach_decorators(blocks, &starts, &contents, &mut keep).map_err(decorator_error)?;

    // A shell function defined more than once in the same file is shadowed:
    // when the runner defines them all and calls the name, only the last
    // definition runs. Emit a single test per name (matching what the shell
    // actually executes) rather than one phantom test per definition — every
    // one of which would run the same, last body. `functions` still carries
    // all definitions so the rendered script is unchanged.
    let mut tests = Vec::new();
    let mut shadowed = Vec::new();
    let mut seen = HashSet::new();
    // Where each test's definition starts, for `--add-decorators`. `functions`
    // is in source order, so a test defined twice ends up at its last
    // definition — the one the shell runs, and so the one a decorator is for.
    let mut test_lines = HashMap::new();
    for f in &functions {
        let name = &f.fname.value;
        if !name.starts_with(TEST_PREFIX) {
            continue;
        }
        if let Some(span) = f.location() {
            test_lines.insert(name.clone(), span.start.line);
        }
        if seen.insert(name.as_str()) {
            tests.push(name.clone());
        } else if !shadowed.contains(name) {
            shadowed.push(name.clone());
        }
    }

    // All built here, from the text this parse came from, so the script, the
    // spans it is cut with, the bounds a snippet clamps to and the shell that
    // runs it can never be out of step: the file is read once and all of them
    // come from that one read.
    let (shell, shell_options) = crate::discovery::script_shell(&contents);
    Ok(TestFile {
        path: path.to_path_buf(),
        canonical_path: path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
        tests,
        shadowed,
        shell,
        shell_options,
        decorators,
        test_lines,
        ..build_functions_source(&functions, &contents, &keep)
    })
}

/// Tie each `#attest(...)` block to the test it decorates: the function whose
/// definition starts below it, with nothing but comment lines in between.
///
/// Comments may sit between the two because a doc comment usually does
/// (`## Checks the help flag` is the README's own convention for describing a
/// test). A blank line or a line of code there is a block that decorates
/// nothing, and that is an error rather than a block quietly dropped — as is
/// one above a function that is not a test, which no run would ever check it
/// against.
///
/// `starts` maps the 1-based line each located function starts on to its
/// name. `keep` collects the 1-based lines from each block down to its
/// function: the block itself and the comments under it, which the script
/// carries verbatim so that a violation's snippet shows the file as written
/// (see [`build_functions_source`]).
fn attach_decorators(
    blocks: Vec<Decorator>,
    starts: &HashMap<usize, &str>,
    source: &str,
    keep: &mut HashSet<usize>,
) -> Result<Vec<(String, Decorator)>, decorator::Error> {
    if blocks.is_empty() {
        return Ok(Vec::new());
    }
    let lines: Vec<&str> = source.lines().collect();

    let mut attached = Vec::with_capacity(blocks.len());
    for block in blocks {
        keep.extend(block.lines());
        let mut line = block.last_line + 1;
        let name = loop {
            if let Some(name) = starts.get(&line) {
                break *name;
            }
            match lines.get(line - 1) {
                Some(text) if decorator::is_comment_line(text) => {
                    keep.insert(line);
                    line += 1;
                }
                _ => {
                    return Err(decorator::Error {
                        line: block.first_line,
                        message: "`#attest(...)` is not directly above a test function".to_string(),
                    });
                }
            }
        };
        if !name.starts_with(TEST_PREFIX) {
            return Err(decorator::Error {
                line: block.first_line,
                message: format!(
                    "`#attest(...)` decorates `{name}`, which is not a test (its name does not start with `test`)"
                ),
            });
        }
        attached.push((name.to_string(), block));
    }
    Ok(attached)
}

/// Build the definitions the runner puts at the head of a test's script.
///
/// Each function is emitted verbatim at the same line number it occupies in the
/// original source, with the gaps between them blanked out. Because the shell's
/// `$LINENO` (used by our xtrace `PS4`) reports the line within the script it
/// is running, and the runner puts these definitions at the head of that
/// script, keeping functions at their original offsets makes xtrace line
/// numbers match the source exactly — so a failing command's trace points
/// straight at its source line, with no reconstruction or line-mapping
/// heuristics needed on the diagnostics side.
///
/// Only function definitions are emitted (top-level code is dropped), so
/// running the script never runs a test file's top-level statements. The one
/// exception is `keep`: the 1-based source lines of the file's `#attest(...)`
/// blocks, which are copied through at their own line numbers instead of
/// being blanked. They are comments, so the shell runs nothing more for them
/// — but they are also what a violation's snippet has to show, and the
/// snippet renders the script, not the file (see
/// [`crate::diagnostics::print_violations`]).
///
/// A function the parser gave no location for — and every function when
/// `source` is empty — falls back to the reformatted AST rendering: line
/// alignment is lost, but the script still defines and runs the same
/// functions.
///
/// Returns a [`TestFile`] with only the fields laid out here set: the
/// [`TestFile::script`]; for each function, the 0-based inclusive range of
/// lines it occupies *in that script* ([`TestFile::functions`]) — exact
/// whichever way the function was rendered, since this is where it was put;
/// the lines of each in front of its first command ([`TestFile::headers`]);
/// and the byte offsets in the script that end a negated statement
/// ([`TestFile::negations`]). Only a function
/// copied from its source lines has headers or negations: both are found from
/// source positions, and a re-rendered function is not where the source has
/// it.
pub(crate) fn build_functions_source(
    functions: &[FunctionDefinition],
    source: &str,
    keep: &HashSet<usize>,
) -> TestFile {
    let src_lines: Vec<&str> = source.lines().collect();
    let mut out = String::new();
    let mut bounds = Vec::with_capacity(functions.len());
    let mut headers = Vec::new();
    let mut negations = Vec::new();
    // 1-based line number of the next line to be written to `out`.
    let mut line = 1usize;

    for func in functions {
        let located = if src_lines.is_empty() {
            None
        } else {
            func.location()
        };
        // Where each negated statement of this function ends: the 1-based
        // line it ends on and the byte offset into that line, in source order.
        let mut ends = match located {
            Some(_) => negated_statements(func, &src_lines),
            None => Vec::new(),
        };
        ends.sort_unstable();
        let mut ends = ends.into_iter().peekable();
        // Where this function's first line lands, whichever way it is rendered.
        let first = match located {
            None => {
                let first = line;
                for l in func.to_string().lines() {
                    out.push_str(l);
                    out.push('\n');
                    line += 1;
                }
                first
            }
            Some(span) => {
                // Functions are yielded in source order, so this only pads
                // forward. A decorator line in the gap is copied, not blanked.
                while line < span.start.line {
                    if keep.contains(&line)
                        && let Some(text) = src_lines.get(line - 1)
                    {
                        out.push_str(text);
                    }
                    out.push('\n');
                    line += 1;
                }

                let first = line;
                // The lines from the definition's first down to its body's
                // first command hold no command of it. A body with nothing
                // located in it marks none, which is how this always was.
                if let Some(body) = first_command_line(func) {
                    headers.extend((span.start.line..body.min(span.end.line + 1)).map(|l| l - 1));
                }
                // `end.line` is the line of the closing brace (inclusive here).
                let last = span.end.line.min(src_lines.len());
                for idx in span.start.line..=last {
                    while let Some((_, column)) = ends.next_if(|&(end_line, _)| end_line == idx) {
                        negations.push(out.len() + column);
                    }
                    if let Some(text) = src_lines.get(idx - 1) {
                        out.push_str(text);
                    }
                    out.push('\n');
                    line += 1;
                }
                first
            }
        };
        if line > first {
            bounds.push((first - 1, line - 2));
        }
    }

    TestFile {
        script: out,
        functions: bounds,
        headers,
        negations,
        ..TestFile::default()
    }
}

/// The 1-based source line the first command of `func`'s body starts on, if
/// the parser located any of them.
fn first_command_line(func: &FunctionDefinition) -> Option<usize> {
    let mut first: Option<usize> = None;
    let walk = Walk {
        conditions: true,
        functions: true,
    };
    walk_compound(&func.body.0, walk, &mut |item| {
        if let Some(span) = item.0.first.location() {
            first = Some(first.map_or(span.start.line, |f| f.min(span.start.line)));
        }
    });
    first
}

/// What the runner puts after a negated statement: `! cmd` becomes
/// `! cmd || (exit 1) 2>/dev/null`.
///
/// `set -e` is what makes every command of a test an assertion, and POSIX
/// exempts a pipeline that starts with `!` from it — so `! grep -q error log`
/// in the middle of a test returns 1 and the test carries on to pass, unless
/// it happens to be the last statement. That is the one shape of assertion a
/// shell has for "this must fail", and the one the test author is least
/// likely to suspect. `||` binds looser than `!`, so the guard applies to the
/// whole negated pipeline, and the list it makes ends in a subshell exiting
/// 1, which `set -e` does not exempt. Its status is the negation's either
/// way, so where `set -e` is off — a condition, a non-final `&&` operand, a
/// caller's `if` — nothing changes.
///
/// The guard is instrumentation, so it must not show up in the trace the
/// user is shown: a plain `|| false` traced as a `false` the test never
/// wrote. A subshell is not itself traced (bash, dash and busybox `sh`
/// alike), and its `exit 1` traces into the subshell's own stderr, which the
/// redirection discards — so the trace ends on the negated command, which is
/// also the line the failure snippet blames. A subshell rather than a
/// `{ …; }` group because `set -e` would exit the shell from *inside* a
/// group, with the redirection still in force, and an `EXIT` trap would then
/// run with its stderr in `/dev/null`. The fork is only paid when the
/// negation has already failed.
pub(crate) const NEGATION_GUARD: &str = " || (exit 1) 2>/dev/null";

/// Where each negated statement in `func`'s body ends: the 1-based line and
/// the byte offset into that line (of `src_lines`) where [`NEGATION_GUARD`]
/// goes.
///
/// A statement is an and-or list of the one pipeline, started with `!` and
/// run in the foreground: `! a && b` already fails on `b`, and a background
/// job's status is nobody's assertion. The conditions of `if`, `while` and
/// `until` are left alone — `set -e` is off in them, so the guard would only
/// cost a fork. A statement holding a here-document is guarded where its
/// last word ends rather than where its span does ([`heredoc_statement_end`]),
/// and left to the shell's own behaviour where that cannot be told.
fn negated_statements(func: &FunctionDefinition, src_lines: &[&str]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let walk = Walk {
        conditions: false,
        functions: true,
    };
    walk_compound(&func.body.0, walk, &mut |item| {
        let and_or = &item.0;
        if and_or.first.bang
            && and_or.additional.is_empty()
            && matches!(item.1, SeparatorOperator::Sequence)
            && let Some(end) = statement_end(&and_or.first, src_lines)
        {
            found.push(end);
        }
    });
    found
}

/// What a walk over the AST descends into, beyond the bodies of the compound
/// commands it meets — which every walk does.
#[derive(Clone, Copy)]
struct Walk {
    /// The conditions of `if`, `elif`, `while` and `until`.
    conditions: bool,
    /// The bodies of the function definitions it meets.
    functions: bool,
}

/// Call `visit` on every statement under `list`, in source order: the items
/// of `list` itself, each followed by those of whatever its commands hold
/// that `walk` admits.
fn walk_items<'a>(list: &'a CompoundList, walk: Walk, visit: &mut dyn FnMut(&'a CompoundListItem)) {
    for item in &list.0 {
        visit(item);
        for (_, pipeline) in item.0.iter() {
            for cmd in &pipeline.seq {
                match cmd {
                    Command::Compound(compound, _) => walk_compound(compound, walk, visit),
                    Command::Function(f) if walk.functions => walk_compound(&f.body.0, walk, visit),
                    Command::Function(_) | Command::Simple(_) => {}
                }
            }
        }
    }
}

/// [`walk_items`] over the lists `compound` is made of.
fn walk_compound<'a>(
    compound: &'a CompoundCommand,
    walk: Walk,
    visit: &mut dyn FnMut(&'a CompoundListItem),
) {
    let mut list = |list: &'a CompoundList| walk_items(list, walk, visit);
    match compound {
        CompoundCommand::BraceGroup(b) => list(&b.list),
        CompoundCommand::Subshell(s) => list(&s.list),
        CompoundCommand::ForClause(f) => list(&f.body.list),
        CompoundCommand::ArithmeticForClause(a) => list(&a.body.list),
        CompoundCommand::WhileClause(w) | CompoundCommand::UntilClause(w) => {
            if walk.conditions {
                list(&w.0);
            }
            list(&w.1.list);
        }
        CompoundCommand::IfClause(i) => {
            if walk.conditions {
                list(&i.condition);
            }
            list(&i.then);
            for else_clause in i.elses.iter().flatten() {
                if walk.conditions
                    && let Some(condition) = &else_clause.condition
                {
                    list(condition);
                }
                list(&else_clause.body);
            }
        }
        CompoundCommand::CaseClause(c) => {
            for cmd in c.cases.iter().filter_map(|item| item.cmd.as_ref()) {
                list(cmd);
            }
        }
        CompoundCommand::Arithmetic(_)
        | CompoundCommand::Coprocess(_)
        | CompoundCommand::ExtendedTest(_) => {}
    }
}

/// Where the negated `pipeline` ends: the 1-based line and the byte offset
/// into it, or `None` where the guard cannot safely go there.
///
/// The parser's columns count characters, 1-based, and the end is exclusive.
/// A `<<` anywhere on the statement's lines that is not a `<<<` here-string
/// may be a here-document, whose body the span runs on into, so there the end
/// is taken from the words instead ([`heredoc_statement_end`]).
fn statement_end(pipeline: &Pipeline, src_lines: &[&str]) -> Option<(usize, usize)> {
    let span = pipeline.location()?;
    let lines = src_lines.get(span.start.line.checked_sub(1)?..span.end.line)?;
    let end = if lines.iter().any(|l| l.replace("<<<", "").contains("<<")) {
        heredoc_statement_end(pipeline)?
    } else {
        span.end
    };
    let text = src_lines.get(end.line.checked_sub(1)?)?;
    let column = end.column.checked_sub(1)?;
    let byte = match text.char_indices().nth(column) {
        Some((byte, _)) => byte,
        None if text.chars().count() == column => text.len(),
        None => return None,
    };
    Some((end.line, byte))
}

/// Where the text of a `pipeline` that may hold a here-document ends: the end
/// of its last word, here-document bodies aside.
///
/// The body of `! grep -q x <<EOF` starts on the line *after* the command, so
/// the guard has to go before it — `! grep -q x <<EOF || (exit 1)` — and the
/// span, which ends past the delimiter, cannot say where that is. Every word
/// of a simple command (its name, its arguments, the targets of its
/// redirections and a here-document's delimiter) knows where it ends, and the
/// last of them to end is where the statement does, whichever line the body
/// lands on. Anything whose end the parser does not record — a compound
/// command, a process substitution, a `2>&1` whose target is a bare
/// descriptor — gives `None`: a guard put in front of a redirection would
/// apply it to the guard instead of the command.
fn heredoc_statement_end(
    pipeline: &Pipeline,
) -> Option<std::sync::Arc<brush_parser::SourcePosition>> {
    let mut ends = Vec::new();
    for cmd in &pipeline.seq {
        let Command::Simple(simple) = cmd else {
            return None;
        };
        if let Some(name) = &simple.word_or_name {
            ends.push(name.location()?.end);
        }
        let prefix = simple.prefix.iter().flat_map(|p| &p.0);
        let suffix = simple.suffix.iter().flat_map(|s| &s.0);
        for item in prefix.chain(suffix) {
            let word = match item {
                CommandPrefixOrSuffixItem::Word(word)
                | CommandPrefixOrSuffixItem::AssignmentWord(_, word) => word,
                CommandPrefixOrSuffixItem::IoRedirect(redirect) => match redirect {
                    IoRedirect::File(
                        _,
                        _,
                        IoFileRedirectTarget::Filename(word)
                        | IoFileRedirectTarget::Duplicate(word),
                    )
                    | IoRedirect::HereString(_, word)
                    | IoRedirect::OutputAndError(word, _) => word,
                    IoRedirect::HereDocument(_, doc) => &doc.here_end,
                    IoRedirect::File(_, _, _) => return None,
                },
                CommandPrefixOrSuffixItem::ProcessSubstitution(..) => return None,
            };
            ends.push(word.location()?.end);
        }
    }
    ends.into_iter().max_by_key(|end| (end.line, end.column))
}

/// Every function definition in `program`, in source order, wherever it is
/// written — a condition included. A definition nested inside another is
/// not its own: it is rendered as part of the function that holds it.
fn extract_functions(program: &Program) -> Vec<FunctionDefinition> {
    let mut functions = Vec::new();
    let walk = Walk {
        conditions: true,
        functions: false,
    };
    for complete_command in &program.complete_commands {
        walk_items(complete_command, walk, &mut |item| {
            for (_, pipeline) in item.0.iter() {
                for cmd in &pipeline.seq {
                    if let Command::Function(func) = cmd {
                        functions.push(func.clone());
                    }
                }
            }
        });
    }
    functions
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn pattern_parse_name_only() {
        let p = TestPattern::parse("test_foo");
        assert!(p.file.is_none());
        assert_eq!(p.name.as_deref(), Some("test_foo"));
    }

    #[test]
    fn pattern_parse_file_and_name() {
        let p = TestPattern::parse("foo.sh/test_bar");
        assert_eq!(p.file.as_deref(), Some(Path::new("foo.sh")));
        assert_eq!(p.name.as_deref(), Some("test_bar"));
    }

    #[test]
    fn pattern_parse_file_only() {
        let p = TestPattern::parse("foo.sh/");
        assert_eq!(p.file.as_deref(), Some(Path::new("foo.sh")));
        assert!(p.name.is_none());

        let p = TestPattern::parse("./foo.sh");
        assert_eq!(p.file.as_deref(), Some(Path::new("foo.sh")));
        assert!(p.name.is_none());
    }

    #[test]
    fn pattern_dot_slash_marker_survives_a_directory() {
        // The `./` says "this is a path", so every component of it belongs to
        // the file half — a `./` in front of a multi-component path used to be
        // dropped and the path then split at its last `/`, which asked for a
        // test named `foo.sh` in a file called `tests` and matched nothing.
        let p = TestPattern::parse("./tests/foo.sh");
        assert_eq!(p.file.as_deref(), Some(Path::new("tests/foo.sh")));
        assert!(p.name.is_none());
        assert!(p.matches(Path::new("/repo/tests/foo.sh"), "test_bar"));
        assert!(!p.matches(Path::new("/repo/other/foo.sh"), "test_bar"));

        // Identical to the trailing-slash spelling of the same selector.
        let slash = TestPattern::parse("tests/foo.sh/");
        assert_eq!(p.file, slash.file);
        assert_eq!(p.name, slash.name);
    }

    #[test]
    fn pattern_dot_slash_takes_the_whole_path() {
        // Consequence of the marker winning: a name cannot be appended behind
        // a `./`. It is spelled without the marker instead, which is the form
        // `list` prints.
        let p = TestPattern::parse("./foo.sh/test_bar");
        assert_eq!(p.file.as_deref(), Some(Path::new("foo.sh/test_bar")));
        assert!(p.name.is_none());

        let p = TestPattern::parse("foo.sh/test_bar");
        assert_eq!(p.file.as_deref(), Some(Path::new("foo.sh")));
        assert_eq!(p.name.as_deref(), Some("test_bar"));
    }

    /// `.//x` and `././x` are `./x` spelled by a `"$dir/x"` whose `$dir` is
    /// `./` or `./.`; each used to keep what followed its first `./` — a root
    /// `/` that made the path absolute, or a second marker.
    #[test]
    fn repeated_dot_slash_is_one_marker() {
        for spelling in [
            "./tests/foo.sh",
            ".//tests/foo.sh",
            "././tests/foo.sh",
            "././/./tests/foo.sh",
        ] {
            let p = TestPattern::parse(spelling);
            assert_eq!(
                p.file.as_deref(),
                Some(Path::new("tests/foo.sh")),
                "{spelling}"
            );
            assert!(p.name.is_none(), "{spelling}");
            assert!(
                p.matches(Path::new("./tests/foo.sh"), "test_bar"),
                "{spelling}"
            );

            assert_eq!(
                selector(Path::new(spelling), "test_bar"),
                "tests/foo.sh/test_bar"
            );
        }
        // No marker, nothing stripped: an absolute path stays one.
        assert_eq!(strip_dot_slash("/tests/foo.sh"), None);
        assert_eq!(selector(Path::new("/tests/foo.sh"), "t"), "/tests/foo.sh/t");
        assert_eq!(strip_dot_slash(".//"), Some(""));
    }

    #[test]
    fn pattern_prefix_match() {
        let p = TestPattern::parse("test_foo");
        let file = Path::new("/any/file.sh");
        assert!(p.matches(file, "test_foo"));
        assert!(p.matches(file, "test_foo_bar"));
        assert!(!p.matches(file, "test_baz"));
    }

    #[test]
    fn pattern_wildcard_match() {
        let p = TestPattern::parse("test_*_end");
        assert!(p.matches(Path::new("f.sh"), "test_foo_end"));
        assert!(!p.matches(Path::new("f.sh"), "test_foo_end_extra"));
    }

    #[test]
    fn pattern_file_filter() {
        let p = TestPattern::parse("foo.sh/test_");
        assert!(p.matches(Path::new("/path/to/foo.sh"), "test_bar"));
        assert!(!p.matches(Path::new("/path/to/bar.sh"), "test_bar"));
    }

    #[test]
    fn pattern_file_subpath() {
        let p = TestPattern::parse("tests/foo.sh/test_");
        assert!(p.matches(Path::new("/repo/tests/foo.sh"), "test_bar"));
        assert!(!p.matches(Path::new("/repo/other/foo.sh"), "test_bar"));
    }

    fn write_script(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn functions_source_preserves_line_numbers() {
        // A helper, a blank line, then a test: every function line must land on
        // the same line number it has in the source, with the gaps blanked.
        let source = "helper() {\n  echo setup\n}\n\ntest_foo() {\n  echo a\n  false\n}\n";
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "lines.test", source);

        let tf = parse_test_file(&path, &Prescan::default()).unwrap();
        let gen_lines: Vec<&str> = tf.script.lines().collect();
        let src_lines: Vec<&str> = source.lines().collect();

        // Function lines match the source exactly; the separator line is blanked.
        for idx in [0, 1, 2, 4, 5, 6, 7] {
            assert_eq!(gen_lines[idx], src_lines[idx], "line {idx} differs");
        }
        assert_eq!(gen_lines[3], "", "top-level/gap line 3 should be blank");
    }

    /// The bounds of the function enclosing `line` (0-based) of the script
    /// rendered from `source` — what a failure snippet asks a [`TestFile`] for.
    fn enclosing_function_bounds(source: &str, line: usize) -> Option<(usize, usize)> {
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "bounds.test", source);
        parse_test_file(&path, &Prescan::default())
            .unwrap()
            .enclosing_function(line)
    }

    #[test]
    fn enclosing_bounds_finds_containing_function() {
        // 0-based lines: 0            1              2   3  4              5            6       7
        let source = "helper() {\n  echo setup\n}\n\ntest_foo() {\n  echo hello\n  false\n}\n";
        // Line 6 (`false`) is inside test_foo (lines 4..=7).
        assert_eq!(enclosing_function_bounds(source, 6), Some((4, 7)));
        // Line 1 (`echo setup`) is inside helper (lines 0..=2).
        assert_eq!(enclosing_function_bounds(source, 1), Some((0, 2)));
        // Line 3 (the blank separator) is inside no function.
        assert_eq!(enclosing_function_bounds(source, 3), None);
    }

    #[test]
    fn enclosing_bounds_handles_brace_on_next_line() {
        assert_eq!(
            enclosing_function_bounds("test_foo ()\n{\n  false\n}\n", 2),
            Some((0, 3))
        );
    }

    #[test]
    fn enclosing_bounds_ignores_braces_inside_words() {
        // Braces that are part of a string, a parameter expansion or a comment
        // are not block delimiters; a line-by-line brace count would close the
        // function early and lose the context window around the failing line.
        let source = "test_foo() {\n  echo \"}\"\n  echo \"${x}\"\n  # }\n  false\n}\n";
        assert_eq!(enclosing_function_bounds(source, 4), Some((0, 5)));
    }

    #[test]
    fn enclosing_bounds_ignores_non_function_blocks() {
        // A subshell or a brace group at top level is not a function, so a
        // failure inside one gets no function clamp.
        let source = "(\n  false\n)\n\ntest_foo() {\n  false\n}\n";
        assert_eq!(enclosing_function_bounds(source, 1), None);
        assert_eq!(enclosing_function_bounds(source, 5), Some((4, 6)));
    }

    fn headers_of(source: &str) -> Vec<usize> {
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "headers.test", source);
        parse_test_file(&path, &Prescan::default()).unwrap().headers
    }

    #[test]
    fn headers_are_the_lines_in_front_of_a_body() {
        // 0-based: `test_a() {` on 0, the brace-on-its-own-line `test_b` on 3
        // and 4, a subshell body on 8. The body lines are not headers, nor is
        // the line of a one-line function, whose header is also its body.
        let source = "test_a() {\n  true\n}\ntest_b()\n{\n  if true; then :; fi\n}\n\
                      test_c() { false; }\ntest_d() (\n  cd /\n)\n";
        assert_eq!(headers_of(source), [0, 3, 4, 8]);
    }

    #[test]
    fn running_function_skips_headers() {
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "r.test", "test_a() {\n  false\n}\n");
        let tf = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(tf.enclosing_function(0), Some((0, 2)));
        assert_eq!(tf.running_function(0), None);
        assert_eq!(tf.running_function(1), Some((0, 2)));
    }

    /// The text in front of each negation offset, up to the start of its line
    /// — what the guard is appended to.
    fn guarded(source: &str) -> Vec<String> {
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "neg.test", source);
        let tf = parse_test_file(&path, &Prescan::default()).unwrap();
        tf.negations
            .iter()
            .map(|&at| {
                let start = tf.script[..at].rfind('\n').map_or(0, |i| i + 1);
                tf.script[start..at].trim_start().to_string()
            })
            .collect()
    }

    #[test]
    fn negations_end_each_negated_statement() {
        let source = "\
test_x() {
  ! grep -q x f # a comment
  é; ! a | b; ! c
  ! e \\
    f
  ! { g; }
  case x in x) ! h;; esac
  ( ! [[ é == b ]] )
  for i in 1; do ! j; done
  if ! k; then ! l; else ! m; fi
  helper() { ! n; }
}
";
        assert_eq!(
            guarded(source),
            [
                "! grep -q x f",
                "é; ! a | b",
                "é; ! a | b; ! c",
                "f",
                "! { g; }",
                "case x in x) ! h",
                "( ! [[ é == b ]]",
                "for i in 1; do ! j",
                "if ! k; then ! l",
                "if ! k; then ! l; else ! m",
                "helper() { ! n",
            ]
        );
    }

    #[test]
    fn negations_leave_alone_what_set_e_already_judges() {
        // A condition has `set -e` off, an and-or list is judged by its last
        // pipeline, a background job by nobody.
        let source = "\
test_x() {
  if ! a; then :; fi
  while ! b; do :; done
  until ! c; do :; done
  ! d && e
  f || ! g
  ! h &
  ! i
}
";
        assert_eq!(guarded(source), ["! i"]);
    }

    /// A here-document's body starts on the line after its command, and its
    /// span ends past the delimiter: the guard goes where the command's last
    /// word ends, on whichever line that is, and never into the body.
    #[test]
    fn negations_with_a_here_document_end_at_their_last_word() {
        let source = "\
test_x() {
  ! grep x <<EOF
<<x
EOF
  ! grep -q x <<-'EOF' f > out; echo y
\tx
\tEOF
  ! cat <<A |
a
A
    grep b
  ! cat <<A <<B
a
A
b
B
  ! grep \"<<\" f 2>&1
}
";
        assert_eq!(
            guarded(source),
            [
                "! grep x <<EOF",
                "! grep -q x <<-'EOF' f > out",
                "grep b",
                "! cat <<A <<B",
                "! grep \"<<\" f 2>&1",
            ]
        );
    }

    /// Where the end of a here-document statement is not known, there is no
    /// guard rather than one in front of a redirection or past the body.
    #[test]
    fn negations_with_a_here_document_and_no_known_end_are_left_alone() {
        let source = "\
test_x() {
  ! { cat <<EOF; }
x
EOF
  ! diff - <(echo y) <<EOF
x
EOF
  ! i
}
";
        assert_eq!(guarded(source), ["! i"]);
    }

    #[test]
    fn functions_source_falls_back_when_the_source_is_unavailable() {
        // Without the original text there are no line numbers to preserve, so
        // every function is re-rendered from the AST. Line alignment is lost
        // (and with it the diagnostic snippet), but the script must still be
        // valid shell that defines and runs each function.
        let source = "helper() {\n  echo 42\n}\n\ntest_foo() {\n  test \"$(helper)\" = 42\n}\n";
        let functions = parse_functions(source).unwrap();

        let TestFile {
            script: generated,
            functions: bounds,
            ..
        } = build_functions_source(&functions, "", &HashSet::new());
        // Even so, where each function landed is known exactly: the two are
        // re-rendered back to back, `helper` as three lines and `test_foo` as
        // the three after it.
        assert_eq!(bounds.len(), 2, "{generated}");
        assert_eq!(bounds[0].0, 0);
        assert_eq!(bounds[1].0, bounds[0].1 + 1);
        assert_eq!(bounds[1].1 + 1, generated.lines().count());
        let tmp = TempDir::new().unwrap();
        let script = write_script(tmp.path(), "fallback.sh", &generated);

        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &format!(". '{}'\ntest_foo\n", script.display())])
            .status()
            .unwrap();
        assert!(status.success(), "generated script failed:\n{generated}");
    }

    #[test]
    fn parse_file_with_test_functions() {
        let tmp = TempDir::new().unwrap();
        let source = "test_hello() {\n  echo hello\n}\n\ntest_world() {\n  echo world\n}\n";
        let path = write_script(tmp.path(), "example.test", source);

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(result.tests, ["test_hello", "test_world"]);
        // Nothing but function definitions here, so the script the runner
        // sources is the file itself, line for line.
        assert_eq!(result.script, source);
    }

    #[test]
    fn parse_file_with_helpers_and_tests() {
        let tmp = TempDir::new().unwrap();
        let source = "setup() {\n  mkdir -p /tmp/test\n}\n\ntest_foo() {\n  setup\n  echo foo\n}\n";
        let path = write_script(tmp.path(), "example.test", source);

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(result.tests, ["test_foo"]);
        // The helper is not a test but is still defined for the tests to call.
        assert_eq!(result.script, source);
    }

    #[test]
    fn parse_file_with_no_functions() {
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "plain.sh", "echo hello\necho world\n");

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert!(result.tests.is_empty());
        // Top-level code is dropped, so sourcing the script runs nothing.
        assert!(result.script.is_empty());
    }

    #[test]
    fn parse_file_with_no_test_functions() {
        let tmp = TempDir::new().unwrap();
        let source = "helper_one() {\n  echo one\n}\n\nhelper_two() {\n  echo two\n}\n";
        let path = write_script(tmp.path(), "helpers.sh", source);

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert!(result.tests.is_empty());
        // Nothing in the file can be selected, so nothing will ever source its
        // functions: the script is not built (and the file is not even parsed).
        assert!(result.script.is_empty());
    }

    /// Every spelling of a function definition the parser recognizes has to
    /// survive the scan that decides whether the parser is worth running: a
    /// false negative there is a test that silently stops existing.
    #[test]
    fn the_scan_keeps_every_test_the_parser_would_find() {
        let spellings = [
            ("test_plain() {\n  true\n}\n", "test_plain"),
            ("test_spaced ( ) {\n  true\n}\n", "test_spaced"),
            ("function test_keyword {\n  true\n}\n", "test_keyword"),
            ("function test_both() {\n  true\n}\n", "test_both"),
            // The brace on the line after the name.
            ("function test_nextline\n{\n  true\n}\n", "test_nextline"),
            // A subshell body instead of a brace group.
            ("test_subshell() (\n  true\n)\n", "test_subshell"),
            // Shells take far more than `[A-Za-z0-9_]` in a function name.
            ("test-dash() {\n  true\n}\n", "test-dash"),
            ("test.dot() {\n  true\n}\n", "test.dot"),
            // Indented, and after another command on the same line.
            ("  test_indented() {\n  true\n}\n", "test_indented"),
            ("true; test_after() {\n  true\n}\n", "test_after"),
            // Nested inside a compound command.
            (
                "if true; then\n  test_nested() {\n    true\n  }\nfi\n",
                "test_nested",
            ),
        ];

        let tmp = TempDir::new().unwrap();
        for (source, name) in spellings {
            assert!(
                Prescan::default().may_define(source),
                "scan rejected {source:?}"
            );
            let path = write_script(tmp.path(), "spelling.test", source);
            let parsed = parse_test_file(&path, &Prescan::default()).unwrap();
            assert_eq!(parsed.tests, [name], "parse of {source:?}");
        }
    }

    /// The point of the scan: an ordinary script pays for a read, not for a
    /// shell parse. `test` as a command, and names that merely end in it,
    /// define nothing a run could select.
    #[test]
    fn the_scan_skips_what_cannot_define_a_test() {
        for source in [
            "",
            "#!/bin/sh\necho hello\n",
            "if test -f /etc/passwd; then echo yes; fi\n",
            "x=$(test -d /tmp && echo yes)\n",
            "latest_release() {\n  true\n}\n",
            "my_test() {\n  true\n}\n",
            "contest=1\n",
            "# the tests live in t/\n",
            // Quoting that only spells `test…` after the shell removes it is
            // not a test today either: brush keeps the quotes in the name, so
            // the scan and the parser agree about it.
            "te'st'_quoted() {\n  true\n}\n",
        ] {
            assert!(
                !Prescan::default().may_define(source),
                "scan accepted {source:?}"
            );
            // And the parser agrees: skipping the parse loses nothing, which
            // is the only thing the scan is allowed to be right about.
            let functions = parse_functions(source).expect(source);
            assert!(
                !functions
                    .iter()
                    .any(|f| f.fname.value.starts_with(TEST_PREFIX)),
                "parser found a test in {source:?}"
            );
        }
    }

    /// A filter's file half decides which files are worth reading at all, and
    /// it has to decide it the same way [`TestPattern::matches`] does: a whole
    /// path suffix, so a bare base name names every file of that name in the
    /// tree and a longer one narrows it.
    #[test]
    fn the_prescan_admits_exactly_the_files_the_filter_names() {
        let scan = Prescan::of(&TestPattern::parse("tests/foo.sh/test_x"));
        assert!(scan.admits(Path::new("/repo/tests/foo.sh")));
        // Same name, wrong directory; and the right directory is matched by
        // whole components, not by a string suffix.
        assert!(!scan.admits(Path::new("/repo/other/foo.sh")));
        assert!(!scan.admits(Path::new("/repo/mytests/foo.sh")));
        assert!(!scan.admits(Path::new("/repo/tests/bar.sh")));

        // No file half, so the path constrains nothing — every file is a
        // candidate, which is also what no filter at all means.
        for scan in [
            Prescan::of(&TestPattern::parse("test_x")),
            Prescan::default(),
        ] {
            assert!(scan.admits(Path::new("/repo/tests/foo.sh")));
            assert!(scan.admits(Path::new("anything")));
        }
    }

    /// A filter's name half is a prefix of whatever it matches, so it says
    /// what a definition in the file has to be called — and a file that
    /// spells no such name holds nothing the filter can select.
    #[test]
    fn the_prescan_reads_the_filter_as_a_name_prefix() {
        let scan = Prescan::of(&TestPattern::parse("test_alpha"));
        assert!(scan.may_define("test_alpha() {\n  true\n}\n"));
        // A longer name still starts with the pattern, since a pattern
        // without a `*` matches as a prefix.
        assert!(scan.may_define("test_alpha_and_more() {\n  true\n}\n"));
        // A test, but not one this filter can ever pick.
        assert!(!scan.may_define("test_beta() {\n  true\n}\n"));

        // Everything in front of the first `*` is literal; the rest cannot
        // narrow the prefix.
        let scan = Prescan::of(&TestPattern::parse("test_al*ha"));
        assert!(scan.may_define("test_alpha() {\n  true\n}\n"));
        assert!(!scan.may_define("test_beta() {\n  true\n}\n"));

        // A name half shorter than `test` leaves the `test…` rule in charge:
        // it is the stronger of the two constraints.
        let scan = Prescan::of(&TestPattern::parse("te"));
        assert!(scan.may_define("test_alpha() {\n  true\n}\n"));
        assert!(!scan.may_define("telescope() {\n  true\n}\n"));

        // A file-only filter constrains no name at all.
        let scan = Prescan::of(&TestPattern::parse("foo.sh/"));
        assert!(scan.may_define("test_anything() {\n  true\n}\n"));
        assert!(!scan.may_define("helper() {\n  true\n}\n"));
    }

    /// A name half that is not `test…` and is not a prefix of it selects
    /// nothing, whatever any file holds — so no file is worth parsing.
    #[test]
    fn the_prescan_rejects_everything_for_an_unsatisfiable_filter() {
        let scan = Prescan::of(&TestPattern::parse("overlay"));
        assert!(!scan.may_define("test_overlay() {\n  true\n}\n"));
        // And the pattern itself agrees that nothing was lost.
        let pattern = TestPattern::parse("overlay");
        assert!(!pattern.matches(Path::new("a.test"), "test_overlay"));
    }

    /// The scan is allowed to be wrong in the direction that only costs a
    /// parse: `test` followed by something brace-shaped is handed over, and
    /// the parser has the final say about whether it defines anything.
    #[test]
    fn a_false_positive_only_costs_the_parse() {
        let source = "test_like_this_but_not_a_definition=(a b)\n";
        assert!(Prescan::default().may_define(source));

        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "array.sh", source);
        assert!(
            parse_test_file(&path, &Prescan::default())
                .unwrap()
                .tests
                .is_empty()
        );
    }

    #[test]
    fn parse_file_preserves_path() {
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "my.test", "test_a() {\n  true\n}\n");

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(result.path, path);
    }

    #[test]
    fn parse_nonexistent_file_errors() {
        let result = parse_test_file(Path::new("/nonexistent/file.test"), &Prescan::default());
        assert!(result.is_err());
    }

    #[test]
    fn test_prefix_is_strict() {
        let tmp = TempDir::new().unwrap();
        let path = write_script(
            tmp.path(),
            "example.test",
            "testing() {\n  echo nope\n}\n\ntest_real() {\n  true\n}\n\nmy_test() {\n  echo no\n}\n",
        );

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        // "testing" starts with "test" so it is a test; "my_test" does not start with "test"
        let names: Vec<&str> = result.tests.iter().map(String::as_str).collect();
        assert!(names.contains(&"testing"));
        assert!(names.contains(&"test_real"));
        assert!(!names.contains(&"my_test"));
    }

    #[test]
    fn extract_functions_from_nested_blocks() {
        // A definition is found wherever it is written — in a block's body or
        // in a condition — but one nested in another function is part of that
        // function, not a definition of its own.
        let source = "\
if test_in_condition() { true; }; then
  test_inside_if() {
    true
  }
fi

for x in 1; do
  test_inside_for() {
    test_nested() { true; }
    test_nested
  }
done
";
        let functions = parse_functions(source).unwrap();
        let names: Vec<&str> = functions.iter().map(|f| f.fname.value.as_str()).collect();
        assert_eq!(
            names,
            ["test_in_condition", "test_inside_if", "test_inside_for"]
        );
    }

    #[test]
    fn duplicate_test_name_yields_single_test() {
        let tmp = TempDir::new().unwrap();
        // The same test name defined twice: the shell shadows the first, so
        // only the last definition can ever run. Exactly one test is emitted,
        // but both definitions stay in the sourced script, which is therefore
        // unchanged.
        let source = "test_dup() {\n  echo first\n}\n\ntest_dup() {\n  echo second\n}\n";
        let path = write_script(tmp.path(), "dup.test", source);

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(result.tests, ["test_dup"]);
        assert_eq!(result.shadowed, ["test_dup"]);
        assert_eq!(result.script, source);
    }

    #[test]
    fn shadowed_names_each_test_once_and_no_helper() {
        let tmp = TempDir::new().unwrap();
        // Three definitions are still one shadowed name, a helper defined
        // twice is not a test nobody runs, and a test defined once is fine.
        let source = "\
test_a() { :; }
helper() { :; }
test_b() { :; }
test_a() { :; }
helper() { :; }
test_a() { :; }
";
        let path = write_script(tmp.path(), "dup.test", source);

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(result.tests, ["test_a", "test_b"]);
        assert_eq!(result.shadowed, ["test_a"]);
    }

    /// The names each test's conditions were written against, in order.
    fn condition_texts(tf: &TestFile, test: &str) -> Vec<String> {
        tf.conditions_of(test).map(|c| c.text.clone()).collect()
    }

    #[test]
    fn decorator_attaches_to_the_function_below_it() {
        let tmp = TempDir::new().unwrap();
        let source = "\
#!/bin/sh

# attest(cpu < 10ms)
testA() {
  true
}

testB() {
  true
}

#attest(
#  pids <= 3,
#  wall < 1s,
#)
## And a doc comment in between is fine.
testC() {
  true
}
";
        let path = write_script(tmp.path(), "deco.test", source);
        let tf = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(tf.tests, ["testA", "testB", "testC"]);
        assert_eq!(condition_texts(&tf, "testA"), ["cpu < 10ms"]);
        assert!(condition_texts(&tf, "testB").is_empty());
        assert_eq!(condition_texts(&tf, "testC"), ["pids <= 3", "wall < 1s"]);

        // Every line of a block is in the script at its own line number, so
        // a snippet can point at it, and so is the doc comment between a
        // block and its function; every other top-level line is blanked.
        let script: Vec<&str> = tf.script.lines().collect();
        let src: Vec<&str> = source.lines().collect();
        for idx in [2, 11, 12, 13, 14, 15] {
            assert_eq!(script[idx], src[idx], "line {idx}");
        }
        assert_eq!(script[0], "");
        assert_eq!(script[1], "");
        // And the function bounds are what they were without the blocks.
        assert_eq!(tf.enclosing_function(3), Some((3, 5)));
        assert_eq!(tf.enclosing_function(11), None);
    }

    #[test]
    fn test_lines_say_where_each_definition_starts() {
        let tmp = TempDir::new().unwrap();
        let source = "#!/bin/sh\n\n# attest(cpu < 1s)\ntestA() {\n  true\n}\n\nhelper() {\n  true\n}\n\n## doc\nfunction testB {\n  true\n}\n\ntestA() {\n  echo shadowed\n}\n";
        let path = write_script(tmp.path(), "lines.test", source);
        let tf = parse_test_file(&path, &Prescan::default()).unwrap();
        // The last definition of a shadowed name is the one that runs, so it
        // is the one a generated block would sit above.
        assert_eq!(tf.test_lines["testA"], 17);
        assert_eq!(tf.test_lines["testB"], 13);
        assert!(!tf.test_lines.contains_key("helper"));
        assert!(tf.has_decorator("testA"));
        assert!(!tf.has_decorator("testB"));
    }

    #[test]
    fn several_blocks_on_one_test_add_up() {
        let tmp = TempDir::new().unwrap();
        let source = "#attest(cpu < 10ms)\n# attest(pids <= 2)\ntestA() {\n  true\n}\n";
        let path = write_script(tmp.path(), "stack.test", source);
        let tf = parse_test_file(&path, &Prescan::default()).unwrap();
        assert_eq!(condition_texts(&tf, "testA"), ["cpu < 10ms", "pids <= 2"]);
    }

    #[test]
    fn decorator_recognizes_every_spelling_of_a_definition() {
        let tmp = TempDir::new().unwrap();
        for source in [
            "#attest(cpu < 1s)\ntest_x() {\n  true\n}\n",
            "#attest(cpu < 1s)\nfunction test_x {\n  true\n}\n",
            "#attest(cpu < 1s)\nfunction test_x() {\n  true\n}\n",
            "#attest(cpu < 1s)\ntest_x ()\n{\n  true\n}\n",
            "#attest(cpu < 1s)\n  test_x() {\n  true\n}\n",
        ] {
            let path = write_script(tmp.path(), "spelling.test", source);
            let tf = parse_test_file(&path, &Prescan::default()).expect(source);
            assert_eq!(condition_texts(&tf, "test_x"), ["cpu < 1s"], "{source:?}");
        }
    }

    #[test]
    fn a_detached_decorator_is_a_parse_error() {
        let tmp = TempDir::new().unwrap();
        for (source, what) in [
            // A blank line between the block and the function.
            ("#attest(cpu < 1s)\n\ntest_x() {\n  true\n}\n", "blank"),
            // Code in between.
            ("#attest(cpu < 1s)\nx=1\ntest_x() {\n  true\n}\n", "code"),
            // Nothing below at all.
            ("test_x() {\n  true\n}\n#attest(cpu < 1s)\n", "eof"),
            // Inside a function body.
            ("test_x() {\n  #attest(cpu < 1s)\n  true\n}\n", "body"),
            // Above a helper rather than a test.
            (
                "#attest(cpu < 1s)\nhelper() {\n  true\n}\n\ntest_x() {\n  helper\n}\n",
                "helper",
            ),
            // Malformed.
            ("#attest(cpu < 1 s)\ntest_x() {\n  true\n}\n", "unit"),
            // Not enforced yet.
            ("#attest(hosts in {})\ntest_x() {\n  true\n}\n", "hosts"),
        ] {
            let path = write_script(tmp.path(), "bad.test", source);
            let err = parse_test_file(&path, &Prescan::default())
                .err()
                .unwrap_or_else(|| panic!("{what}: parsed {source:?}"));
            let msg = err.to_string();
            assert!(msg.contains("parse error in"), "{what}: {msg}");
            assert!(msg.contains("line "), "{what}: {msg}");
        }
    }

    #[test]
    fn a_doc_comment_mentioning_attest_is_not_a_decorator() {
        let tmp = TempDir::new().unwrap();
        let source =
            "## attest(cpu < 1s) is the syntax, but this is prose\ntest_x() {\n  true\n}\n";
        let path = write_script(tmp.path(), "doc.test", source);
        let tf = parse_test_file(&path, &Prescan::default()).unwrap();
        assert!(tf.decorators.is_empty());
        assert_eq!(tf.script.lines().next(), Some(""));
    }

    #[test]
    fn parse_empty_file() {
        let tmp = TempDir::new().unwrap();
        let path = write_script(tmp.path(), "empty.sh", "");

        let result = parse_test_file(&path, &Prescan::default()).unwrap();
        assert!(result.tests.is_empty());
        assert!(result.script.is_empty());
    }
}
