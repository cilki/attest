mod cgroup;
mod decorate;
mod decorator;
mod diagnostics;
mod discovery;
mod output;
mod overlay;
mod parser;
mod runner;
mod seccomp;
mod spawn;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::output::errln;

fn parse_fuzz(s: &str) -> Result<f64, String> {
    let v: f64 = s
        .parse()
        .map_err(|_| format!("'{}' is not a valid number", s))?;
    if v > 0.0 && v < 1.0 {
        Ok(v)
    } else {
        Err(format!(
            "fuzz value must be strictly between 0 and 1, got {}",
            v
        ))
    }
}

/// Makes a bare `--fuzz` leave the argument after it alone unless that
/// argument is a number.
///
/// `--fuzz`'s value is optional, and clap settles an optional value by
/// position alone: whatever follows the flag is taken as its value. So
/// `attest --fuzz examples/race_condition.test` — the README's own example —
/// handed the target to `parse_fuzz` and failed with "not a valid number". A
/// bare `--fuzz` followed by something that does not read as a number is
/// spelled `--fuzz=0.5` instead, which leaves the next argument to be the
/// target (or a subcommand) it was meant as. Anything that does read as one
/// is still the value, so `--fuzz 0.9` and an out-of-range `--fuzz 1.5` are
/// handled by `parse_fuzz` exactly as before.
fn bind_bare_fuzz(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args: Vec<OsString> = args.into_iter().collect();
    // argv[0] is the program name; nothing after a `--` is an option.
    let end = args
        .iter()
        .skip(1)
        .position(|a| a == "--")
        .map_or(args.len(), |i| i + 1);
    for i in 1..end {
        if args[i] != "--fuzz" {
            continue;
        }
        let next_is_number = args
            .get(i + 1)
            .and_then(|a| a.to_str())
            .is_some_and(|a| a.parse::<f64>().is_ok());
        if !next_is_number {
            args[i] = OsString::from(format!("--fuzz={FUZZ_DEFAULT}"));
        }
    }
    args
}

const FUZZ_DEFAULT: &str = "0.5";

/// Parsed straight into the `Duration` the runner uses, so a number too big
/// for one (`1e20`) is a usage error here rather than a panic in
/// `Duration::from_secs_f64` once the arguments have been accepted.
fn parse_timeout(s: &str) -> Result<Duration, String> {
    let v: f64 = s
        .parse()
        .map_err(|_| format!("'{}' is not a valid number", s))?;
    if !(v.is_finite() && v > 0.0) {
        return Err(format!(
            "timeout must be a positive number of seconds, got {}",
            v
        ));
    }
    match Duration::try_from_secs_f64(v) {
        Ok(d) if !d.is_zero() => Ok(d),
        Ok(_) => Err(format!(
            "timeout of {v} seconds is shorter than a nanosecond"
        )),
        Err(_) => Err(format!("timeout of {v} seconds is too large")),
    }
}

#[derive(Parser)]
#[command(
    version,
    name = "attest",
    about = "Dead simple test framework for the age of AI"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Test target: a file, directory, or `<file>/<test>` pattern
    #[arg(add = ArgValueCompleter::new(complete_target))]
    path: Option<String>,

    /// Maximum number of tests to run in parallel
    #[arg(long, default_value_t = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1), value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    parallel: usize,

    /// Filter tests by pattern: `[<file>/]<name>` where `<name>` supports `*` wildcards and
    /// plain names match as prefixes (e.g. `foo.sh/test_net*`)
    // Global, so `list` reads the same one: as a flag of each, a `--filter`
    // written before `list` was parsed into the run's copy and dropped,
    // listing every test instead of the ones the filter selects.
    #[arg(long, global = true, add = ArgValueCompleter::new(complete_filter))]
    filter: Option<String>,

    /// Copy each test's logs, filesystem delta and working directory into DIR
    /// for debugging. The context directories themselves are always temporary
    /// and are still removed on exit.
    #[arg(long, value_name = "DIR")]
    save_context: Option<PathBuf>,

    /// Stop after first test failure
    #[arg(long)]
    bail: bool,

    /// Increase output verbosity (-v: per-test PASS/FAIL lines, -vv: live
    /// xtrace streaming, one test at a time)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,

    /// Override a command in the test context bin/ dir. Accepts a path
    /// (`/usr/bin/example` or `./bin/example`) or a mapping
    /// (`example=/usr/bin/overridden`). Can be specified multiple times.
    #[arg(long)]
    r#override: Vec<runner::OverrideSpec>,

    /// Add a directory of executables to each test's PATH (lower precedence than
    /// --override, higher than the inherited PATH). Relative paths are resolved
    /// against the current directory at invocation time. Can be specified multiple times.
    #[arg(long)]
    bin_dir: Vec<PathBuf>,

    /// Trace a command with strace. CMD is a command name (`curl`) or a path to
    /// one (`/usr/bin/curl`); either way tests calling it by its base name get
    /// the traced version. The log is written to the test's context dir, so
    /// pair this with --save-context to keep it. Can be specified multiple
    /// times.
    #[arg(long, value_name = "CMD")]
    strace: Vec<String>,

    /// Kill a test and mark it as timed out after this many seconds (wall-clock time)
    #[arg(long, value_parser = parse_timeout)]
    timeout: Option<Duration>,

    /// Print results as JSONL (one JSON object per test) instead of terminal output
    #[arg(long)]
    json: bool,

    /// Randomly pause and resume individual descendant processes of each test to
    /// introduce timing non-determinism. Optionally accepts an aggressiveness value
    /// in (0,1) where higher values pause processes more frequently (default: 0.5)
    #[arg(long, num_args = 0..=1, default_missing_value = FUZZ_DEFAULT, value_parser = parse_fuzz)]
    fuzz: Option<f64>,

    /// Run each test this many times
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..))]
    repeat: u64,

    /// Rewrite each `#attest(...)` bound the run broke so that it admits what
    /// was measured, with headroom, instead of failing the test. Pairs with
    /// --repeat, which folds every run's measurement into one bound
    #[arg(long)]
    update_decorators: bool,

    /// Write a `#attest(...)` block above each test that has none, bounding
    /// the cpu, mem and pids the run measured (with headroom). Pairs with
    /// --repeat
    #[arg(long)]
    add_decorators: bool,

    /// Record what each test printed into the `#attest(stdout = …)` snapshot
    /// it did not match (or that does not exist yet) instead of failing the
    /// test. Under --repeat, a snapshot is only written when every run agrees
    #[arg(long)]
    update_snapshots: bool,

    /// Enable debug logging
    #[arg(short = 'd', long)]
    debug: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// List test functions without running them
    List {
        /// Test target: a file, directory, or `<file>/<test>` pattern
        #[arg(add = ArgValueCompleter::new(complete_target))]
        path: String,
    },
    /// Print AI agent skill for writing .test files
    Skill,
}

/// Unique display name for a test. A name that appears in more than one
/// selected file is qualified with its file name (`a.test:test_foo`) so
/// results are tellable-apart and per-test context directories, which are
/// keyed by display name, never collide; a numeric suffix breaks any
/// remaining tie (the same name in two files of the same name, `a/x.test`
/// and `b/x.test`).
fn display_base(
    name: &str,
    file: &Path,
    duplicated: bool,
    taken: &mut std::collections::HashSet<String>,
) -> String {
    let base = if duplicated {
        let file_name = file
            .file_name()
            .map(|f| f.to_string_lossy())
            .unwrap_or_default();
        format!("{file_name}:{name}")
    } else {
        name.to_string()
    };
    runner::claim_unique(base, ':', taken)
}

/// Split a `<file>/<name>` argument on its last `/`, but only where the left
/// half is an existing file — otherwise the whole argument is a path.
///
/// The single home of that rule: a positional target, and the completion of
/// one, have to split identically or a completed selector names something
/// other than the test it was completed from.
fn split_file_and_name(arg: &str) -> Option<(&str, &str)> {
    let (file, name) = arg.rsplit_once('/')?;
    Path::new(file).is_file().then_some((file, name))
}

/// Split a positional argument into a file path and an optional test filter.
fn split_path_arg(arg: &str) -> (PathBuf, Option<String>) {
    let Some((file, name)) = split_file_and_name(arg) else {
        return (PathBuf::from(arg), None);
    };
    // A trailing `/` names the file and nothing within it, so there is no
    // filter to derive — the file half alone is already the whole selection.
    let filter = (!name.is_empty()).then(|| {
        // The `./` of a `./a/x.test/test_foo` target is noise in the selector
        // and, as a prefix, tells `TestPattern::parse` that the whole argument
        // is a path — which would swallow the name half we just established is
        // one. The file half matches as a suffix, so dropping it changes
        // nothing else.
        let file = parser::strip_dot_slash(file).unwrap_or(file);
        format!("{file}/{name}")
    });
    (PathBuf::from(file), filter)
}

/// Parse every discovered file, returning the files that parsed. Each
/// [`parser::TestFile`] carries the path it came from, so nothing else has to
/// be kept alongside.
///
/// `scan` is what the selection already rules out, and a file it rejects is
/// not parsed (see [`parser::Prescan`]) — which, under a `--filter`, is most
/// of a tree.
///
/// When the target was a single file the user named, a parse error is the
/// answer to what they asked for and stays fatal. A directory target is
/// different: the walk picks up *every* shell script in the tree, most of
/// which were never meant to hold tests, so one script the parser cannot
/// handle — zsh-only syntax, a generated or templated file, a genuine syntax
/// error in something unrelated — must not abort a run it contributes no tests
/// to. Those are reported on stderr and skipped. A malformed `#attest(...)`
/// block is fatal either way ([`parser::DecoratorError`]): that file was
/// written for attest, and skipping it would pass a run none of its tests ran
/// in.
fn parse_discovered(
    files: Vec<PathBuf>,
    explicit_file: bool,
    cores: Cores,
    scan: &parser::Prescan,
) -> anyhow::Result<Vec<parser::TestFile>> {
    let mut parsed = Vec::with_capacity(files.len());
    // Reported here, on this thread and in discovery order, however the parse
    // was spread: which file was skipped is part of what the run covers, so
    // the warnings have to read the same way from one run to the next.
    for result in parse_each(&files, cores, scan) {
        match result {
            Ok(test_file) => {
                // Printed for the same reason: the earlier body of a test
                // defined twice is never run, so the run covers less than
                // the file says it does.
                for name in &test_file.shadowed {
                    errln!(
                        "warning: test function `{}` is defined more than once in {}; only the last definition runs",
                        output::escape_label(name),
                        output::escape_label(&test_file.path.display().to_string())
                    );
                }
                parsed.push(test_file)
            }
            Err(e) if explicit_file => return Err(e),
            // A malformed `#attest(...)` block is not one of those scripts:
            // nobody writes attest's syntax into a file they do not mean as a
            // test file, and skipping it would leave every test in it unrun
            // under a run that still passes.
            Err(e) if e.is::<parser::DecoratorError>() => return Err(e),
            // Printed directly rather than logged: dropping a file changes
            // what the run covers, so it must show up whatever the log level
            // happens to be. Escaped because the message carries the path the
            // directory walk turned up, and a file name is as much the tree's
            // choice as a test name is (see `output::escape_label`): raw, a
            // `touch $'x\e[2K.sh'` holding unparseable shell gets to redraw
            // the line that says it was skipped.
            Err(e) => errln!(
                "warning: {}; skipping this file",
                output::escape_label(&e.to_string())
            ),
        }
    }
    Ok(parsed)
}

/// How much of the machine a parse may use.
///
/// Not a question of taste. Parsing a tree is embarrassingly parallel, but
/// the threads that would do it are not free once they are done: creating one
/// leaves the process multi-threaded for good — glibc keeps the worker's
/// stack mapped for reuse and stops taking its single-threaded paths — and
/// the `fork(2)` behind every spawned test is measurably dearer afterwards.
/// Measured on a tree of 100 small files holding 500 tests, the spawns alone
/// went from ~390ms to ~450ms, which is ten times the 7ms the parallel parse
/// had saved there.
///
/// So the choice is made by what follows the parse, not by how big the parse
/// is: [`Cores::All`] where nothing is going to be forked per test,
/// [`Cores::One`] where a run is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cores {
    /// Take the machine. `list` and shell completion print what they found and
    /// exit, so the parse is the whole of their latency and nothing afterwards
    /// pays for the threads.
    All,
    /// Stay on this thread: a run follows, and it `fork`s once per test.
    One,
}

/// Parse every file in `files`, one result per file and in the same order.
///
/// Where the time goes once a tree holds scripts of any size:
/// `brush_parser` costs a few microseconds a line, the walk hands it every
/// script that could hold a test, and on 60 scripts of 450 lines the parse
/// was 95% of what `attest list` spent — all of it on one core. A file's
/// parse neither needs nor affects any other file's, so with [`Cores::All`]
/// they go out to as many workers as the machine has. The one thing two
/// parses share, the `PATH` lookup behind [`discovery::script_shell`], is
/// already answered once per shell name under a lock.
///
/// Files are claimed one at a time as workers come free, since a tree's
/// scripts differ in length by orders of magnitude and a fixed split would
/// leave whoever drew the big ones parsing alone; each answer goes into the
/// slot of the file it is for, so the order comes out as discovered.
fn parse_each(
    files: &[PathBuf],
    cores: Cores,
    scan: &parser::Prescan,
) -> Vec<anyhow::Result<parser::TestFile>> {
    let workers = match cores {
        Cores::One => 1,
        Cores::All => std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(files.len()),
    };
    if workers <= 1 {
        return files
            .iter()
            .map(|f| parser::parse_test_file(f, scan))
            .collect();
    }

    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let slots: Vec<OnceLock<anyhow::Result<parser::TestFile>>> =
        files.iter().map(|_| OnceLock::new()).collect();
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(file) = files.get(i) else { return };
            let _ = slots[i].set(parser::parse_test_file(file, scan));
        }
    };
    // A worker panicking is this parse panicking: `scope` re-raises it once
    // every worker is joined, so there is no partial set of files to go on
    // with and no run that silently covers less.
    std::thread::scope(|scope| {
        for _ in 1..workers {
            scope.spawn(work);
        }
        // This thread is one of the workers: spawning `workers` of them and
        // then only waiting would leave a core to the scheduler's discretion.
        work();
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().expect("every file is claimed once"))
        .collect()
}

/// What a positional target plus an optional `--filter` select.
///
/// `list` and a run have to answer that identically: a listed selector is
/// documented to be re-runnable as a target, which only holds while both go
/// through the same split, the same discovery, the same tolerance for an
/// unparseable file and the same pattern match.
struct Selection {
    /// The path half of the target, kept for the "nothing found" message.
    path: PathBuf,
    /// The name half the target carried, then `--filter`, each as written —
    /// kept for the "nothing matched" message. A test has to match every one
    /// of them: `--filter` narrows what the target names, it does not replace
    /// it.
    filters: Vec<String>,
    /// The parsed forms of [`Selection::filters`]. Built once, because they
    /// decide which files are worth parsing as well as which of their tests
    /// are selected, and those two have to be the same patterns.
    patterns: Vec<parser::TestPattern>,
    /// The files that parsed, in discovery order. Each file is parsed exactly
    /// once and kept alive here, so every test can borrow its path and the
    /// script the runner sources rather than re-deriving either per test (and
    /// again per `--repeat`).
    files: Vec<parser::TestFile>,
}

impl Selection {
    /// Resolve `target` and `filter`: split the target, discover and parse what
    /// its path half names, and select the tests that match both the name
    /// half it carried and `--filter`.
    ///
    /// Both apply, since `--filter` is documented to narrow whatever the
    /// target selects. It used to *replace* the target's name half instead, so
    /// `attest a.test/testEcho --filter 'testW*'` ran `testWrites` — a test
    /// the user had just named another one over.
    ///
    /// `cores` only says how fast to get there, never what is found: the
    /// selection a run resolves and the one `list` prints have to be the same
    /// one (see [`Cores`] for why they ask for different amounts of machine).
    fn resolve(target: &str, filter: Option<String>, cores: Cores) -> anyhow::Result<Self> {
        let (path, inline_filter) = split_path_arg(target);
        let filters: Vec<String> = inline_filter.into_iter().chain(filter).collect();
        let patterns: Vec<parser::TestPattern> = filters
            .iter()
            .map(|filter| parser::TestPattern::parse(filter))
            .collect();

        // What the selection already rules out, applied before the parse
        // instead of after it: a filter normally excludes almost every script
        // the walk turns up, and parsing one costs orders of magnitude more
        // than deciding not to (see `parser::Prescan`). The scan reads one
        // pattern, and any of them is sound — it only ever rules out, and a
        // file one pattern rejects fails the match whatever the others say —
        // so it reads the last, which is `--filter` when there is one: a
        // target that carried a name half is already a single file, so its
        // pattern has nothing left to rule out.
        let scan = patterns
            .last()
            .map_or_else(parser::Prescan::default, parser::Prescan::of);
        let files: Vec<PathBuf> = discovery::discover_test_files(&path)?
            .into_iter()
            .filter(|file| scan.admits(file))
            .collect();

        Ok(Self {
            files: parse_discovered(files, path.is_file(), cores, &scan)?,
            path,
            filters,
            patterns,
        })
    }

    /// The selected tests as `(function name, the file defining it)`, in
    /// discovery order.
    ///
    /// The patterns have the final say even though one of them already
    /// narrowed the parse: a [`parser::Prescan`] only ever rules files *out*,
    /// so every file here still reports every test in it.
    fn tests(&self) -> Vec<(&str, &parser::TestFile)> {
        self.files
            .iter()
            .flat_map(|file| file.tests.iter().map(move |name| (name.as_str(), file)))
            .filter(|&(name, file)| {
                self.patterns
                    .iter()
                    .all(|pattern| pattern.matches(&file.path, name))
            })
            .collect()
    }

    /// Why nothing was selected: a filter that matched nothing is a different
    /// mistake from a target that holds no tests at all.
    fn nothing_selected(&self) -> anyhow::Error {
        match self.filters.as_slice() {
            [] => anyhow::anyhow!("no test functions found in {}", self.path.display()),
            [filter] => anyhow::anyhow!("no tests match filter '{filter}'"),
            [target, filter, ..] => {
                anyhow::anyhow!("no tests match filter '{filter}' within '{target}'")
            }
        }
    }
}

/// Which argument is being completed.
///
/// Both accept a whole `<file>/<test>` selector, and for that much they
/// complete identically. Anything short of one they read differently, so it
/// cannot be offered to both: a positional target is a *path* on its left
/// (`split_path_arg` only splits where that half is an existing file), while
/// `--filter` is a [`parser::TestPattern`], where an argument with no `/` in it
/// is all *name* and a file needs the trailing `/` to be the file half.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Completing {
    /// The positional target of a run or of `list`.
    Target,
    /// A `--filter` value.
    Filter,
}

/// Complete a positional target or a `--filter` value: the discovered script
/// files, plus the `<file>/<test>` selectors in them, that extend what has been
/// typed so far.
///
/// One path for both shapes of argument. All that the file/test split decides
/// is *where to look*: once the left half names an existing file, only that
/// file can complete the argument, and otherwise every file the walk turns up
/// can. From there both cases are the same prefix match against
/// [`parser::selector`], which is also what `list` prints and what
/// [`parser::TestPattern::parse`] reads back — so a completed selector names
/// the test it was completed from by construction rather than by two
/// open-coded `format!`s happening to agree.
///
/// They did not agree: a `./`-prefixed argument was completed by pasting the
/// name onto the path as typed, and behind a `./` a `--filter` is *all* path,
/// so accepting `./a/x.test/test_foo` asked for a file of that name and
/// selected nothing. The same `./` kept the file-name half from matching
/// anything at all, since the selectors it was compared against never carry
/// the marker.
///
/// What a completed *selector* means is the same for both, but what anything
/// shorter means is not (see [`Completing`]), and offering a target's
/// candidates for a filter handed back filters that select nothing:
/// `--filter testHel<TAB>` — the bare-name form that is the whole point of
/// `--filter` — offered nothing at all, because every candidate began with a
/// file path, and `--filter examples/md5<TAB>` completed to
/// `examples/md5sum.test`, which as a pattern is the *name* `md5sum.test` in
/// the directory `examples` and matches no test in the tree.
fn complete_tests(current: &std::ffi::OsStr, arg: Completing) -> Vec<CompletionCandidate> {
    let current = current.to_string_lossy();
    // What has been typed is compared against selectors, so it goes through
    // the same `./` rule they do rather than a second spelling of it.
    let typed = parser::selector_path(Path::new(&*current));

    let files = match split_file_and_name(&current) {
        Some((file, _)) => vec![PathBuf::from(file)],
        None => discovery::discover_test_files(Path::new(".")).unwrap_or_default(),
    };

    // A filter with no `/` left in it is all name, so a name is what is being
    // typed — and the prefix match below is the one `--filter` itself performs
    // on it (`parser::wildcard_match`).
    let name_only = arg == Completing::Filter && !typed.contains('/');

    // Spread over the machine, because nothing here forks afterwards: a tab is
    // a keystroke, and parsing the tree is the whole of what the wait is (see
    // `parse_each`).
    // Unconstrained: a completion offers every test there is, so there is
    // nothing here for a `Prescan` to rule out.
    let parsed = parse_each(&files, Cores::All, &parser::Prescan::default());

    let mut candidates = Vec::new();
    let mut offered_names = std::collections::HashSet::new();
    for (file, test_file) in files.iter().zip(parsed) {
        let path = parser::selector_path(file);
        if path.starts_with(&typed) {
            candidates.push(CompletionCandidate::new(match arg {
                Completing::Target => path.clone(),
                // The path alone is a name pattern to `--filter`; the trailing
                // `/` is what makes it the file half, and it also stops the
                // shell putting a space after a completion a test name still
                // has to be typed onto.
                Completing::Filter => format!("{path}/"),
            }));
        }
        let Ok(test_file) = test_file else {
            continue;
        };
        for name in &test_file.tests {
            let selector = parser::selector(file, name);
            if selector.starts_with(&typed) {
                candidates.push(CompletionCandidate::new(selector));
            }
            // A name can be defined in more than one file, and as a filter it
            // stands for every one of them, so it is offered once.
            if name_only && name.starts_with(&typed) && offered_names.insert(name.clone()) {
                candidates.push(CompletionCandidate::new(name));
            }
        }
    }
    candidates
}

fn complete_target(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    complete_tests(current, Completing::Target)
}

fn complete_filter(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    complete_tests(current, Completing::Filter)
}

/// Finish the way an ordinary Unix filter does once its reader has gone away.
///
/// Rust turns `SIGPIPE` off at startup, so restore the default disposition and
/// re-raise it: the shell then sees the usual signal status instead of an exit
/// code we invented, and `attest | head -1` behaves like `seq 100 | head -1`.
fn exit_broken_pipe() -> ! {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::raise(libc::SIGPIPE);
    }
    // Only reached if something had SIGPIPE blocked.
    std::process::exit(128 + libc::SIGPIPE)
}

fn main() -> anyhow::Result<()> {
    clap_complete::CompleteEnv::with_factory(Cli::command).complete();

    let cli = Cli::parse_from(bind_bare_fuzz(std::env::args_os()));

    let env_filter = if cli.debug {
        tracing_subscriber::EnvFilter::new("attest=debug")
    } else {
        tracing_subscriber::EnvFilter::from_default_env()
    };
    // The log goes to stderr, so it is styled by the same rule the rest of
    // what attest writes there is: `attest -d . 2> debug.log` should leave a
    // log that reads as text.
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(output::err_palette().is_colored())
        .init();

    let mut any_failed = false;
    match cli.command {
        Some(Commands::Skill) => {
            output::write_out(include_str!("../SKILL.md").as_bytes());
        }
        Some(Commands::List { path }) => {
            let selection = Selection::resolve(&path, cli.filter, Cores::All)?;
            let tests: Vec<(&Path, &str)> = selection
                .tests()
                .into_iter()
                .map(|(name, file)| (file.path.as_path(), name))
                .collect();
            output::print_test_list(&tests);
        }
        None => {
            let path_arg = cli.path.unwrap_or_else(|| {
                errln!("error: a path to a test file or directory is required");
                std::process::exit(1);
            });

            let selection = Selection::resolve(&path_arg, cli.filter, Cores::One)?;
            let selected = selection.tests();
            if selected.is_empty() {
                return Err(selection.nothing_selected());
            }

            // How often each name occurs, so duplicates across files can be
            // given distinct display names.
            let mut name_counts: std::collections::HashMap<&str, usize> = Default::default();
            for &(name, _) in &selected {
                *name_counts.entry(name).or_default() += 1;
            }

            // Display names key result output, per-test context dirs, and
            // --save-context dirs, so they must be unique per test.
            let mut taken = std::collections::HashSet::new();
            let mut all_tests: Vec<runner::TestSpec> = Vec::new();
            for (name, file) in selected {
                let base = display_base(name, &file.path, name_counts[name] > 1, &mut taken);
                for i in 1..=cli.repeat {
                    let display = if cli.repeat > 1 {
                        format!("{base}#{i}")
                    } else {
                        base.clone()
                    };
                    all_tests.push(runner::TestSpec {
                        display,
                        name,
                        file,
                    });
                }
            }

            // Make --bin-dir entries absolute up front. They are embedded
            // literally into each test's PATH, which must stay valid after a
            // test cd's somewhere else — a relative entry would silently stop
            // resolving. Erroring here (rather than silently) surfaces a clear
            // message, consistent with how --override validates its source.
            let bin_dirs = cli
                .bin_dir
                .into_iter()
                .map(|dir| {
                    dir.canonicalize()
                        .map_err(|e| anyhow::anyhow!("--bin-dir: {} ({e})", dir.display()))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;

            // Where `--update-snapshots` keeps each output it is to record: it
            // outlives the run, unlike the contexts the outputs are in.
            let staging = if cli.update_snapshots {
                Some(runner::private_temp_dir()?)
            } else {
                None
            };
            let config = runner::RunConfig {
                parallel: cli.parallel,
                bail: cli.bail,
                verbose: cli.verbose,
                json: cli.json,
                save_context: cli.save_context,
                override_cmds: cli.r#override,
                bin_dirs,
                strace: cli.strace,
                timeout: cli.timeout,
                fuzz: cli.fuzz,
                update_decorators: cli.update_decorators,
                update_snapshots: staging.as_ref().map(|d| d.path().to_path_buf()),
            };

            let results = runner::run_all_tests(all_tests, &config)?;
            any_failed = results.iter().any(|r| !r.outcome.passed());

            // Only reached by a run that finished: an interrupted one errored
            // out above, so nothing is ever written from half a run.
            if cli.update_decorators || cli.add_decorators {
                let mut edits = Vec::new();
                if cli.update_decorators {
                    edits.extend(decorate::plan_updates(&results));
                }
                if cli.add_decorators {
                    edits.extend(decorate::plan_additions(&results));
                }
                let applied = decorate::apply(edits);
                decorate::print_summary(&applied, cli.json);
            }
            if let Some(staging) = &staging {
                let writes = decorate::plan_snapshots(&results, staging.path());
                let written = decorate::write_snapshots(writes);
                decorate::print_snapshot_summary(&written, cli.json);
            }
        }
    }

    // Our reader is gone, so the run has no report to exit about — exiting 1
    // for a failure nobody ever saw would be worse than useless under
    // `set -o pipefail`.
    if output::output_closed() {
        exit_broken_pipe();
    }
    if any_failed {
        std::process::exit(1);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const GOOD: &str = "#!/bin/sh\ntestGood() {\n\ttrue\n}\n";
    // Unterminated double quote: valid for no shell. Spelled inside a test
    // function, so the file is one the parser is asked about at all (a script
    // that spells no test function is never parsed — see
    // `parser::Prescan` and the test below).
    const BROKEN: &str = "#!/bin/bash\ntest_broken() {\n\techo \"unterminated\n}\n";
    // The same syntax error in the kind of script a tree can contain without
    // it having anything to do with the tests.
    const BROKEN_WITHOUT_TESTS: &str = "#!/bin/bash\nfoo() {\n\techo \"unterminated\n}\n";

    fn cli(args: &[&str]) -> Result<Cli, clap::Error> {
        let argv = std::iter::once("attest")
            .chain(args.iter().copied())
            .map(OsString::from);
        Cli::try_parse_from(bind_bare_fuzz(argv))
    }

    #[test]
    fn bare_fuzz_leaves_the_target_after_it_alone() {
        // The README's own example.
        let parsed = cli(&["--fuzz", "examples/race_condition.test"]).unwrap();
        assert_eq!(parsed.fuzz, Some(0.5));
        assert_eq!(parsed.path.as_deref(), Some("examples/race_condition.test"));

        let parsed = cli(&["--fuzz", "list", "."]).unwrap();
        assert_eq!(parsed.fuzz, Some(0.5));
        assert!(matches!(parsed.command, Some(Commands::List { .. })));

        let parsed = cli(&["--fuzz", "-v", "."]).unwrap();
        assert_eq!(parsed.fuzz, Some(0.5));
        assert_eq!(parsed.verbose, 1);

        let parsed = cli(&[".", "--fuzz"]).unwrap();
        assert_eq!(parsed.fuzz, Some(0.5));
    }

    #[test]
    fn timeout_is_parsed_into_a_duration_or_refused() {
        let parsed = cli(&["--timeout", "0.5", "."]).unwrap();
        assert_eq!(parsed.timeout, Some(Duration::from_millis(500)));

        // Each of these used to be accepted as a finite positive f64 and then
        // panic in `Duration::from_secs_f64`, or be a zero-length timeout
        // that fails every test.
        for bad in ["1e20", "1e300", "1e-12", "0", "-1", "inf", "nan", "soon"] {
            let err = cli(&[&format!("--timeout={bad}"), "."]).err();
            assert!(
                err.as_ref()
                    .is_some_and(|e| e.kind() == clap::error::ErrorKind::ValueValidation),
                "--timeout {bad}: {err:?}"
            );
        }
    }

    #[test]
    fn list_reads_a_filter_on_either_side_of_it() {
        for args in [
            &["--filter", "testFoo", "list", "."][..],
            &["list", "--filter", "testFoo", "."],
            &["list", ".", "--filter", "testFoo"],
        ] {
            let parsed = cli(args).unwrap();
            assert!(
                matches!(&parsed.command, Some(Commands::List { path }) if path == "."),
                "{args:?}"
            );
            assert_eq!(parsed.filter.as_deref(), Some("testFoo"), "{args:?}");
        }
    }

    #[test]
    fn fuzz_still_takes_a_number_after_it() {
        let parsed = cli(&["--fuzz", "0.9", "."]).unwrap();
        assert_eq!(parsed.fuzz, Some(0.9));
        assert_eq!(parsed.path.as_deref(), Some("."));

        let parsed = cli(&["--fuzz=0.2", "."]).unwrap();
        assert_eq!(parsed.fuzz, Some(0.2));

        // Out of range is still an error about --fuzz, not a missing path.
        let err = cli(&["--fuzz", "1.5", "."]).err().unwrap();
        assert!(
            err.to_string().contains("strictly between 0 and 1"),
            "{err}"
        );
        assert!(cli(&["--fuzz"]).is_ok());
    }

    #[test]
    fn fuzz_after_double_dash_is_a_target() {
        let parsed = cli(&["--", "--fuzz"]).unwrap();
        assert_eq!(parsed.fuzz, None);
        assert_eq!(parsed.path.as_deref(), Some("--fuzz"));
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn parse_discovered_skips_unparseable_scripts_found_by_a_walk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let broken = script(tmp.path(), "broken.sh", BROKEN);
        let good = script(tmp.path(), "good.test", GOOD);

        let parsed = parse_discovered(
            vec![broken, good.clone()],
            false,
            Cores::One,
            &parser::Prescan::default(),
        )
        .expect("one bad script must not abort a directory run");

        // Only the file that parsed is kept, and it knows where it came from.
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].path, good);
        assert_eq!(parsed[0].tests, ["testGood"]);
    }

    #[test]
    fn parse_discovered_is_fatal_for_an_explicitly_named_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let broken = script(tmp.path(), "broken.sh", BROKEN);

        let Err(err) =
            parse_discovered(vec![broken], true, Cores::One, &parser::Prescan::default())
        else {
            panic!("a file the user named must not be skipped silently");
        };
        assert!(err.to_string().starts_with("parse error in "), "{err}");
    }

    /// A shell syntax error in a walked file is skipped, but a malformed
    /// decorator is not: the file is unmistakably a test file, and dropping it
    /// would let the run pass with none of its tests having run.
    #[test]
    fn parse_discovered_is_fatal_for_a_malformed_decorator_found_by_a_walk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let good = script(tmp.path(), "good.test", GOOD);
        for (name, body) in [
            // The block itself does not parse: a duration with no unit.
            (
                "unit.test",
                "#!/bin/bash\n# attest(cpu < 10)\ntestA() {\n  true\n}\n",
            ),
            // The block parses but decorates nothing.
            (
                "orphan.test",
                "#!/bin/bash\ntestA() {\n  true\n}\n# attest(cpu < 1s)\n",
            ),
        ] {
            let bad = script(tmp.path(), name, body);
            let Err(err) = parse_discovered(
                vec![good.clone(), bad],
                false,
                Cores::One,
                &parser::Prescan::default(),
            ) else {
                panic!("{name}: a malformed decorator must not be skipped");
            };
            let message = err.to_string();
            assert!(
                message.starts_with("parse error in ") && message.contains(name),
                "{message}"
            );
        }
    }

    /// Spreading the parse over the cores may change how long it takes and
    /// nothing else: every file still gets exactly one answer, in the order
    /// the walk turned it up, however the workers happened to pick them off.
    ///
    /// Asserted over a mix a tree really contains — files that parse, files
    /// that parse and hold nothing, files that do not parse — and over enough
    /// of them that the claims interleave, since with one file per worker the
    /// scheduling could never put an answer out of place.
    #[test]
    fn a_parse_spread_over_the_cores_answers_exactly_as_one_thread_would() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bodies = [GOOD, BROKEN, BROKEN_WITHOUT_TESTS];
        let files: Vec<PathBuf> = (0..60)
            .map(|i| script(tmp.path(), &format!("f{i:02}.sh"), bodies[i % bodies.len()]))
            .collect();

        let spread = parse_each(&files, Cores::All, &parser::Prescan::default());
        let one = parse_each(&files, Cores::One, &parser::Prescan::default());
        assert_eq!(spread.len(), files.len());
        assert_eq!(one.len(), files.len());

        for ((file, spread), one) in files.iter().zip(&spread).zip(&one) {
            match (spread, one) {
                (Ok(spread), Ok(one)) => {
                    // The answer is the one for *this* file, not merely some
                    // file's: a lost index would otherwise pass unnoticed as
                    // long as the multiset of answers came out right.
                    assert_eq!(&spread.path, file);
                    assert_eq!(&one.path, file);
                    assert_eq!(spread.tests, one.tests);
                    assert_eq!(spread.script, one.script);
                    assert_eq!(spread.shell, one.shell);
                }
                (Err(spread), Err(one)) => assert_eq!(spread.to_string(), one.to_string()),
                (spread, one) => panic!(
                    "{} parsed on {} threads but not on {}",
                    file.display(),
                    if spread.is_ok() { "many" } else { "one" },
                    if one.is_ok() { "one" } else { "many" },
                ),
            }
        }
    }

    /// A script that spells no test function at all is never handed to the
    /// parser, so its syntax is nobody's business — not even when the user
    /// named it. Whatever it holds, it holds no test: the answer the run gives
    /// is "no test functions found", which is both true and what was asked.
    #[test]
    fn a_script_that_can_hold_no_test_is_not_parsed_at_all() {
        let tmp = tempfile::TempDir::new().unwrap();
        let broken = script(tmp.path(), "broken.sh", BROKEN_WITHOUT_TESTS);

        for named in [true, false] {
            let parsed = parse_discovered(
                vec![broken.clone()],
                named,
                Cores::One,
                &parser::Prescan::default(),
            )
            .expect("a script with no test in it must not fail a run");
            assert_eq!(parsed.len(), 1);
            assert!(parsed[0].tests.is_empty());
        }
    }

    /// A `--filter` decides which files are parsed as well as which of their
    /// tests come out, and narrowing the parse may not change the answer:
    /// whichever half of the pattern did the narrowing, the selection is the
    /// one the pattern describes.
    #[test]
    fn a_filter_selects_the_same_tests_whether_or_not_it_narrowed_the_parse() {
        let tmp = tempfile::TempDir::new().unwrap();
        script(
            tmp.path(),
            "a.test",
            "testAlpha() {\n\ttrue\n}\ntestBeta() {\n\ttrue\n}\n",
        );
        script(tmp.path(), "b.test", "testAlpha() {\n\ttrue\n}\n");
        let dir = tmp.path().to_str().unwrap();

        let selected = |filter: Option<&str>| {
            let selection =
                Selection::resolve(dir, filter.map(str::to_string), Cores::One).unwrap();
            let tests: Vec<String> = selection
                .tests()
                .into_iter()
                .map(|(name, file)| parser::selector(&file.path, name))
                .collect();
            (selection.files.len(), tests)
        };

        // No filter: both files parse and every test is selected.
        let (parsed, tests) = selected(None);
        assert_eq!(parsed, 2);
        assert_eq!(tests.len(), 3);

        // The file half rules b.test out before it is read at all.
        let (parsed, tests) = selected(Some("a.test/"));
        assert_eq!(parsed, 1);
        assert_eq!(
            tests,
            [
                parser::selector(&tmp.path().join("a.test"), "testAlpha"),
                parser::selector(&tmp.path().join("a.test"), "testBeta"),
            ]
        );

        // The name half leaves both files candidates but only one of them
        // spells a name it can match.
        let (_, tests) = selected(Some("testBeta"));
        assert_eq!(
            tests,
            [parser::selector(&tmp.path().join("a.test"), "testBeta")]
        );

        // Both halves at once.
        let (parsed, tests) = selected(Some("b.test/testAlpha"));
        assert_eq!(parsed, 1);
        assert_eq!(
            tests,
            [parser::selector(&tmp.path().join("b.test"), "testAlpha")]
        );
    }

    /// A `--filter` beside a `<file>/<test>` target narrows what the target
    /// names; it used to replace it, so the run picked a test the user had
    /// just named another one over.
    #[test]
    fn a_filter_narrows_a_target_that_already_names_a_test() {
        let tmp = tempfile::TempDir::new().unwrap();
        script(
            tmp.path(),
            "a.test",
            "testAlpha() {\n\ttrue\n}\ntestBeta() {\n\ttrue\n}\n",
        );
        let target = tmp.path().join("a.test/testAlpha");
        let target = target.to_str().unwrap();

        let selected = |filter: &str| {
            let selection =
                Selection::resolve(target, Some(filter.to_string()), Cores::One).unwrap();
            let names: Vec<String> = selection
                .tests()
                .into_iter()
                .map(|(name, _)| name.to_string())
                .collect();
            (selection, names)
        };

        // A filter the named test satisfies leaves it selected.
        let (_, names) = selected("test*");
        assert_eq!(names, ["testAlpha"]);
        let (_, names) = selected("a.test/testAl");
        assert_eq!(names, ["testAlpha"]);

        // One it does not satisfy selects nothing — not the test the filter
        // alone would have picked out of the same file.
        let (selection, names) = selected("testBeta");
        assert!(names.is_empty());
        // And the message names both halves of the contradiction.
        let message = selection.nothing_selected().to_string();
        assert!(message.contains("'testBeta'"), "{message}");
        assert!(message.contains("a.test/testAlpha'"), "{message}");
    }

    /// A file no selected test can come out of is a file the run has nothing
    /// to say about — the same bargain the bare `test…` scan already makes.
    /// So an unparseable script a `--filter` excludes is not parsed, by either
    /// half of the pattern, and nothing about it is reported.
    #[test]
    fn a_filter_excuses_the_files_it_excludes_from_the_parse() {
        let tmp = tempfile::TempDir::new().unwrap();
        script(tmp.path(), "broken.sh", BROKEN);
        script(tmp.path(), "good.test", GOOD);
        let dir = tmp.path().to_str().unwrap();

        // The file half: broken.sh is not even read.
        let selection = Selection::resolve(dir, Some("good.test/".into()), Cores::One).unwrap();
        assert_eq!(selection.files.len(), 1);
        assert_eq!(selection.tests().len(), 1);

        // The name half: broken.sh is read but, spelling no `testGood…`, it is
        // never handed to the parser — so its syntax error is not reported and
        // it contributes nothing.
        let selection = Selection::resolve(dir, Some("testGood".into()), Cores::One).unwrap();
        assert_eq!(selection.files.len(), 2);
        assert_eq!(selection.tests().len(), 1);
    }

    /// A `./`-prefixed target keeps selecting the test it names.
    ///
    /// `./` in front of a filter means "all of this is a path", so the
    /// synthesized filter must not carry the marker over from the target: the
    /// name half the split just established would be read as the last
    /// component of a file path and match nothing.
    #[test]
    fn split_path_arg_drops_the_dot_slash_from_the_filter() {
        // `split_path_arg` decides the split from the filesystem, so a `./`
        // target needs a file that really is one relative to the working
        // directory — which cargo sets to the package root for a test binary.
        // Done against the repository's own example rather than a temp dir
        // because a relative path cannot name one, and chdir'ing to it would
        // race every other test in this binary.
        assert!(
            Path::new("examples/md5sum.test").is_file(),
            "expected to run from the package root"
        );

        let (path, filter) = split_path_arg("./examples/md5sum.test/testHello");
        assert_eq!(path, Path::new("./examples/md5sum.test"));
        assert_eq!(filter.as_deref(), Some("examples/md5sum.test/testHello"));

        // Both spellings of the target select the same test.
        let (_, bare) = split_path_arg("examples/md5sum.test/testHello");
        assert_eq!(filter, bare);

        // So do the spellings `"$dir/…"` gives for a `$dir` of `./` or `./.`:
        // keeping what followed the first `./` made the filter
        // `/examples/…` (absolute) or `./examples/…` (all path).
        for target in [
            ".//examples/md5sum.test/testHello",
            "././examples/md5sum.test/testHello",
        ] {
            let (_, other) = split_path_arg(target);
            assert_eq!(other, bare, "{target}");
        }

        let pattern = parser::TestPattern::parse(&filter.unwrap());
        assert!(pattern.matches(Path::new("./examples/md5sum.test"), "testHello"));
        assert!(!pattern.matches(Path::new("./examples/md5sum.test"), "testHelp"));
    }

    /// What completion offers for a positional target.
    fn completions(typed: &str) -> Vec<String> {
        candidates_for(typed, Completing::Target)
    }

    /// What completion offers for a `--filter` value.
    fn filter_completions(typed: &str) -> Vec<String> {
        candidates_for(typed, Completing::Filter)
    }

    fn candidates_for(typed: &str, arg: Completing) -> Vec<String> {
        complete_tests(std::ffi::OsStr::new(typed), arg)
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect()
    }

    /// Every test in the tree, as completion sees them: the same walk and
    /// parse, so a candidate can be checked against what it would select.
    fn discovered_tests() -> Vec<(PathBuf, String)> {
        discovery::discover_test_files(Path::new("."))
            .unwrap()
            .into_iter()
            .filter_map(|f| parser::parse_test_file(&f, &parser::Prescan::default()).ok())
            .flat_map(|tf| {
                tf.tests
                    .iter()
                    .map(|n| (tf.path.clone(), n.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Whatever is offered for `--filter` has to be a filter that selects
    /// something: `--filter` is a `TestPattern`, not a path, so the candidates
    /// a positional target gets are wrong there in both directions — a bare
    /// name prefix (the form `--filter` exists for) matched no selector and so
    /// was offered nothing, and a file path without the trailing `/` reads as
    /// the *name* pattern of its last component and matches no test at all.
    #[test]
    fn every_filter_completion_selects_a_test() {
        let tests = discovered_tests();
        assert!(!tests.is_empty(), "expected to run from the package root");

        for typed in [
            "",
            "test",
            "testHel",
            "examples/md5",
            "examples/md5sum.test/",
            "examples/md5sum.test/testHel",
        ] {
            let candidates = filter_completions(typed);
            assert!(!candidates.is_empty(), "nothing offered for `{typed}`");
            for candidate in candidates {
                let pattern = parser::TestPattern::parse(&candidate);
                assert!(
                    tests.iter().any(|(file, name)| pattern.matches(file, name)),
                    "`{typed}` offered `{candidate}`, which selects no test",
                );
            }
        }
    }

    /// A `/`-less `--filter` is all name, so that is what completing one
    /// offers — `list`'s selector form cannot extend it, since every selector
    /// starts with a file path.
    #[test]
    fn a_bare_filter_prefix_completes_test_names() {
        let candidates = filter_completions("testHel");
        assert_eq!(candidates, ["testHelp", "testHello"]);
    }

    /// A target keeps naming a path: a bare test name is not one, and offering
    /// it would complete to an argument that fails with "path does not exist".
    #[test]
    fn a_target_is_never_completed_to_a_bare_test_name() {
        assert!(completions("testHel").is_empty());
        assert!(
            completions("examples/md5").contains(&"examples/md5sum.test".to_string()),
            "a target still completes to the file path itself"
        );
    }

    /// A completed selector has to select the test it was completed from —
    /// under `--filter` as well as as a positional target.
    ///
    /// Behind a `./` a filter is *all* path (see `parser::TestPattern::parse`),
    /// so a completion that pasted the name onto the path as typed handed back
    /// `./examples/md5sum.test/testHello`: a file of that name, matching
    /// nothing. The selector form carries no `./`, so neither may a completion
    /// of it.
    #[test]
    fn a_completion_behind_a_dot_slash_still_names_its_test() {
        // Completion of the `<file>/<name>` shape is decided by the
        // filesystem, so this needs a file that really is one relative to the
        // working directory — which cargo sets to the package root.
        assert!(
            Path::new("examples/md5sum.test").is_file(),
            "expected to run from the package root"
        );

        let candidates = completions("./examples/md5sum.test/testHel");
        assert_eq!(
            candidates,
            [
                "examples/md5sum.test/testHelp",
                "examples/md5sum.test/testHello"
            ]
        );
        for candidate in &candidates {
            let pattern = parser::TestPattern::parse(candidate);
            let name = candidate.rsplit_once('/').unwrap().1;
            assert!(
                pattern.matches(Path::new("./examples/md5sum.test"), name),
                "the completion `{candidate}` selects no test"
            );
        }

        // The `./`-free spelling of the same prefix completes identically: the
        // marker only ever said "this is a path", and the split already
        // established that it is not all of one.
        assert_eq!(completions("examples/md5sum.test/testHel"), candidates);
    }

    /// Only the file named by the left half is consulted once there is one, so
    /// a selector cannot be completed out of some other file's tests (and the
    /// cwd is not walked to find out).
    #[test]
    fn a_completion_comes_only_from_the_file_its_prefix_names() {
        let candidates = completions("examples/md5sum.test/");
        assert!(!candidates.is_empty());
        assert!(
            candidates
                .iter()
                .all(|c| c.starts_with("examples/md5sum.test/")),
            "{candidates:?}"
        );
    }

    #[test]
    fn display_base_unqualified_when_unique() {
        let mut taken = HashSet::new();
        assert_eq!(
            display_base("test_a", Path::new("x.test"), false, &mut taken),
            "test_a"
        );
    }

    #[test]
    fn display_base_qualifies_duplicates_with_file_name() {
        let mut taken = HashSet::new();
        assert_eq!(
            display_base("test_dup", Path::new("dir/a.test"), true, &mut taken),
            "a.test:test_dup"
        );
        assert_eq!(
            display_base("test_dup", Path::new("dir/b.test"), true, &mut taken),
            "b.test:test_dup"
        );
    }

    #[test]
    fn display_base_breaks_remaining_ties_numerically() {
        let mut taken = HashSet::new();
        assert_eq!(
            display_base("test_dup", Path::new("a/x.test"), true, &mut taken),
            "x.test:test_dup"
        );
        // Same file name in a different directory collides on the qualified
        // form; the numeric suffix disambiguates.
        assert_eq!(
            display_base("test_dup", Path::new("b/x.test"), true, &mut taken),
            "x.test:test_dup:2"
        );
        assert_eq!(
            display_base("test_dup", Path::new("c/x.test"), true, &mut taken),
            "x.test:test_dup:3"
        );
    }
}
