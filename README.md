<p align="center">
	<img src="https://raw.githubusercontent.com/fossable/fossable/master/emblems/attest.svg" style="width:90%; height:auto;"/>
</p>

![License](https://img.shields.io/github/license/fossable/attest)
![GitHub repo size](https://img.shields.io/github/repo-size/fossable/attest)
![Stars](https://img.shields.io/github/stars/fossable/attest?style=social)

<hr>

![](./.github/assets/parallel.gif)

> perfection is finally attained not when there is no longer anything to add,
> but when there is no longer anything to take away
>
> Terre des Hommes (1939) - Antoine de Saint Exupéry

**attest** is a simple and modern test framework for CLI programs. There is no
exotic test syntax to remember, assertion API, plugins, or hidden lifecycle
methods to know about. Tests are just regular shell functions where every
statement is an assertion.

We already have all of the tools we need to write tests in the shell:

- Shell functions neatly organize tests into runnable units
- Need to compare text? `[` and `[[` have been around for decades
- Need to compare JSON? `jq -c` has you covered.
- Need some test setup/cleanup? Idiomatic with helper functions and traps.

By keeping the framework lightweight, tests are easy to write and quick to
understand, leading to an overall more effective testing experience.

## Writing tests

Here's an illustrative example of a test for the `md5sum` command:

```sh
## Test the md5sum command with known input/output
testHello() {
	result=$(echo hello | md5sum) # Test fails if nonzero exit

	[ "${result}" = "b1946ac92492d2347c6235b4d2611184  -" ] # Test fails if output changes
}
```

It looks like an ordinary shell script because it **is** an ordinary shell
script. You could even source it into your shell and run it directly if you
wanted to. Don't try that with Bats :).

There are only three implicit pieces of knowledge that you need for writing
tests:

- All test functions are named starting with `test`
- If any command in your function exits nonzero, the whole test fails
- Each test starts in its own clean, empty temporary working directory, and
  runs in its own copy-on-write view of the filesystem: it sees the real
  project files, but writes to the root filesystem, the project tree, `/tmp`,
  and `/var/tmp` are discarded after the run. (Other mounts — `/proc`, `/dev`,
  network mounts, etc. — stay shared with the host, so writes there persist.)
  Any processes still running when a test ends are killed automatically.

Isolation is built out of overlayfs, which needs `CAP_SYS_ADMIN` — either
directly, or through a user namespace, in which case the test also sees itself
as `root` inside that namespace. attest rehearses the whole setup once per run
and, where neither route works, refuses to run at all rather than run the
tests against your real files: the error says what each route tripped on.
Nested containers and sandboxes are the usual places this happens — run as
root, grant `CAP_SYS_ADMIN`, or enable unprivileged user namespaces.

### What attest actually runs

Those three facts are about the inside of a test function. There is one more
worth knowing about the file around them: attest never executes your test file.
It parses it, extracts the *function definitions* — tests and helpers alike —
and gives only those to a fresh shell as the script it runs, which then calls
one test function. Everything at the file's top level is dropped, which has two
consequences:

- **Code outside a function never runs.** A variable assigned at the top of the
  file is unset inside the tests, and a top-level `trap` or `set` has no
  effect. Put shared values and setup in a helper function that each test
  calls.
- **Shell options belong inside the test function.** The runner turns on
  `set -e` (that is what makes every statement an assertion) and `set -x`, and
  nothing else — in particular `pipefail` is off, so `false | true` *passes*.
  To assert on a pipeline, enable it in the test itself, the way
  `examples/race_condition.test` does, or ask for it in the shebang
  (`#!/usr/bin/env -S bash -o pipefail`, see below), which is the one place
  above the functions that is not dropped:

  ```sh
  testGrepQ() {
  	set -o pipefail

  	produce | consume
  }
  ```

  The one exception the shell itself makes to `set -e` is closed for you: a
  statement negated with `!` is exempt from it, so `! grep -q error log` that
  *does* find `error` would otherwise just carry on to the next line. attest
  appends an untraced guard to each such statement, so it fails the test like
  any other command and the trace ends on the negated command itself (the
  guard is only visible in the script `--save-context` keeps). A `!` in an `if` or
  `while` condition or inside an `&&`/`||` list behaves as the shell has it.

Dropping the top level is also what makes inline tests work: taking the
functions out of a script that happens to be a program doesn't run the program.

Nothing is sourced to arrange any of this. The definitions are the head of the
script the shell is handed, so running a test asks the shell for nothing beyond
defining a function and calling it — a shell that implements neither `.` nor
`source` nor `eval` runs its tests just the same.

### Decorators

The commands in a test assert on what it *does*. A decorator asserts on the
*run* — how much time, memory or how many processes it took — and is written
as a comment directly above the test function:

```sh
# attest(2ms < cpu < 10ms, mem < 50MiB)
testHello() {
	result=$(echo hello | md5sum)

	[ "${result}" = "b1946ac92492d2347c6235b4d2611184  -" ]
}
```

Being a comment, it changes nothing about the script: the shell never sees it,
and the file still sources and runs as it did. When the test's commands all
succeed, each condition is checked against what the run measured, and one that
doesn't hold fails the test with a report that points at the condition:

```
FAIL  testHello                                (5ms)
error: assertion on the run failed
 --> md5sum.test:3:10
  |
3 | # attest(2ms < cpu < 10ms, mem < 50MiB)
  |          ^^^^^^^^^^^^^^^^ cpu was 12.2ms
4 | testHello() {
5 |     result=$(echo hello | md5sum)
  |
```

A block holds any number of conditions separated by commas (a trailing one is
fine), and can be spread over several comment lines, with blanks allowed
around `attest`:

```sh
# attest(
#   2ms < cpu < 10ms,
#   pids <= 3,
# )
## Doc comments may still sit between the block and the test.
testHello() {
```

Each condition compares one metric against a value, from either side, or
brackets it between two: `cpu < 10ms`, `10ms > cpu`, `2ms <= cpu <= 10ms`.
The operators are `<`, `<=`, `>` and `>=`, and a chain has to point the same
way throughout. The metrics are the numbers of the resource usage line
described under [Resource usage](#resource-usage):

| metric | what it measures | units |
|---|---|---|
| `cpu` | user plus system CPU time | `us`, `ms`, `s` |
| `wall` | wall-clock time from spawn to exit | `us`, `ms`, `s` |
| `mem` | peak memory | `B`, `KiB`, `MiB`, `GiB` (or `KB`, `MB`, `GB`) |
| `io_read`, `io_write` | bytes read from and written to block devices | same |
| `pids` | the most processes alive at once | a whole number |

A value takes the unit of its metric and nothing else — `cpu < 10` is a parse
error, as is `mem < 10ms`. Decimals are fine (`1.5ms`, `0.5MiB`).

Two things to know about what the numbers mean. Everything but `wall` comes
from the test's cgroup, so where attest can't create one — no cgroup v2, or no
permission — those conditions aren't checked at all: the run
says so once on stderr and the test's outcome is whatever its commands made
it. And the cgroup is joined before the shell starts, so `cpu`, `mem` and
`pids` include the shell's own startup (a few milliseconds and a couple of
megabytes of bash) on top of what the test did; an upper bound is a safer
thing to assert than a lower one.

Conditions are only checked for a test whose commands all succeeded. A test
that failed on its own, or was killed by `--timeout`, is reported for that —
the numbers belong to a run that never reached its end.

An upper bound on `wall` is also the test's own timeout. Once the test has run
past it the condition can no longer hold, so attest kills its process tree
there instead of waiting for it to finish: a hung `curl` under
`# attest(wall < 2s)` fails at 2s, not at `--timeout` or never. It is reported
as a `FAIL` violating that condition (`wall was 2.0s when killed at this
bound`), followed by the test's trace and where it still was, and the block's
other conditions are not checked. Whichever of the bound and `--timeout` is
shorter is the one that kills. Under `--update-decorators` the bound kills
nothing, since that run is there to measure how long the test really takes.

#### Syscalls and writes

Two more conditions assert on *what* the run did rather than how much:

```sh
# attest(syscalls not in {socket, connect}, writes in {/tmp, ./build})
testOffline() {
	echo hello | md5sum
}
```

`syscalls not in {…}` fails the test if any process in its tree made one of
the named system calls; `syscalls in {…}` fails it if any process made one
*not* named. The names are the kernel's own (`socket`, `connect`, `execve`,
…), and a name that is a system call on no architecture is a parse error. One
that only another architecture has — `open`, `mkdir` and `fork` exist on
x86_64 but not on aarch64, which only has `openat`, `mkdirat` and `clone` —
is accepted and can never be made here, so the same test file parses on
both; name the `*at` form too if that is what you mean to catch. The
report says what was made — `made socket, connect` — and `--json` carries the
full count of every watched syscall under `syscalls`. Nothing is blocked:
the test runs exactly as it would have, and is judged afterwards.

The watching is done with seccomp user notification, which needs Linux 5.6;
on an older kernel these conditions go unchecked, with a warning like an
unmeasured `cpu`. Only the syscalls a condition names (or, for an allow-list,
everything it doesn't) cost anything — each one is a round trip through
attest — and a test with no `syscalls` condition is not watched at all. The
shell's own startup is in the count, the way its CPU time is: an allow-list
has to admit `execve`, `brk`, `mmap` and the rest of what bash does before
your first command, which makes `not in` the practical form.

`writes in {…}` fails the test if it created, modified or deleted anything
outside the paths listed. Each path is absolute, or starts with `./` to mean
"under the directory attest was invoked from" (`./build`). The check reads
the test's filesystem delta after the run — the same thing `--save-context`
copies out — so it costs nothing while the test runs, and sees exactly what
isolation discards: writes to the root filesystem, the project tree, `/tmp`
and `/var/tmp`. The test's own working directory is never in the delta, and
neither are the mounts that stay live (`/proc`, `/dev`, `/sys`). A directory
the test created counts as one write, whatever it put inside; the report
names each offending path, `wrote /etc/motd (+3 more)` with the full list
beneath the snippet.

`hosts in {…}` is not enforced yet, and is rejected as such.

#### Snapshots of stdout

`stdout = FILE` compares everything the test printed on stdout, byte for
byte, against a snapshot file — the way to assert on what a CLI *prints*
without pasting forty lines into a `[` comparison:

```sh
# attest(stdout = ./snapshots/help.out)
testHelp() {
	mycli --help
}
```

The path is absolute, or starts with `./` to mean "next to the test file"
(unlike `writes`, whose `./` is the invocation dir): the snapshot travels with
the test, and running attest from another directory compares the same file.
A mismatch fails the test like any other condition, with the line of the
first difference in the label and a unified diff (snapshot `-`, output `+`)
below the snippet; past 256KiB on either side only the line is given. A
snapshot that doesn't exist yet fails too, so an unrecorded one can't pass in
CI. Anything non-deterministic in the output is yours to strip inside the
test (`mycli | sed "s|$PWD|<cwd>|"`).

To record or refresh snapshots, run with `--update-snapshots`: a test whose
output differs from its snapshot (or has none) passes, and once the whole run
has finished each such snapshot is written from what the test printed,
creating its directories. With `--repeat`, a snapshot is only written when
every run printed the same thing; output that differs between runs is left
unrecorded with a warning rather than enshrined. The files written are listed
after the summary (`Recorded 1 snapshot:`), and an interrupted run writes
none.

A decorator that isn't directly above a test function (a blank line between
the two, or a helper underneath it), a condition that doesn't parse, or a
`#attest(` whose continuation lines lack their `#` (the shell would read them
as code) is a parse error of the file, and it is fatal whether the file was
named on the command line or turned up in a directory walk. A walk skips only
scripts whose shell it can't parse, since those may not be test files at all
(see [Running tests](#running-tests)). `#attest(` shows that the file is a test file, and
skipping it would leave a green run in which none of its tests ran. An
assertion that is written down and silently never checked would be worse. Note that exactly one `#` opens a block — `## attest(…)`
is a doc comment, whatever it goes on to say.

#### Generating and updating decorators

Nobody knows what a test's CPU time is before running it, so attest can write
the numbers for you:

```sh
# Give every undecorated test a block bounding what this run measured
attest --add-decorators .

# Loosen whichever bounds the run broke, instead of failing on them
attest --update-decorators --repeat 10 .
```

`--add-decorators` inserts one line directly above each test that has no
block — `# attest(cpu < 15ms, mem < 3.8MiB, pids <= 6)`, with whichever of
those three the run could measure — and leaves every test that already has
one alone, even if it bounds only some of them. `--update-decorators` turns a
violated condition from a failure into an edit: the test passes, and the one
number that was wrong is replaced in place, so `cpu < 10ms, pids <= 3` with
`cpu` measured at 12.2ms becomes `cpu < 16ms, pids <= 3`. Bounds that held
are never touched, and neither is anything but the number. A `syscalls` or
`writes` condition has no number: which calls or paths a test may use is a
decision, so a violated one is reported with a warning, left as written, and
still fails its test — as does a bound no number could satisfy (`cpu > 1ms`
measured at zero) — so the run's exit status does not claim that a condition
still broken in the file holds.

A new bound is the measurement plus headroom — ×1.25 for an upper bound,
×0.8 for a lower one, rounded outwards to two significant figures — so the
ordinary jitter of the next run doesn't break it again. A count (`pids`) is
written exactly. Both flags fold `--repeat`: an upper bound comes from the
largest of the runs, a lower one from the smallest, which is what makes
`--repeat` the way to get bounds that hold. Only a test whose commands all
succeeded contributes; a run that failed or timed out has no numbers worth
writing. The files are rewritten once, after the whole run, and never after
an interrupted one; a file that changed while the run was going is left alone
with a warning. What was written is listed after the summary:

```
Updated 2 conditions, added 1 decorator in 2 files:
  md5sum.test:3  cpu < 10ms  ->  cpu < 16ms
  md5sum.test:9  pids <= 3  ->  pids <= 5
  sleep.test:4  + # attest(cpu < 2.5ms, mem < 2.1MiB, pids <= 2)
```

### Inline tests

If you're testing something that's itself a shell script, you can also include
your tests inline with the script.

<details>
<summary>For example:</summary>

```sh
#!/usr/bin/env bash

## Inline tests can be placed anywhere in the script. You can use $0 to call
## the script we're embedded in.

testGoodInput() {
	result=$($0 1 2)

	[ ${result} -eq 3 ]
}

testNoInput() {
	! $0
}

testBadInput() {
	! $0 1 1.2
}

testTooManyArgs() {
	! $0 1 2 3
}

# Here is the actual implementation of the script. It's not important for our
# purposes; I just prompted Claude for the most complicated way to add two
# numbers. The model calls it "enterprise grade" :)

python3 -c "
import subprocess, json, sys, os, tempfile, re

def validate(x):
  result = subprocess.run(
      ['bash', '-c', f'printf \"%d\" \"{x}\" 2>/dev/null || exit 1'],
      capture_output=True, text=True
  )
  if result.returncode != 0:
      raise ValueError(f'not an integer: {x}')
  return x

def add(a, b):
  validate(a)
  validate(b)

  with tempfile.NamedTemporaryFile(mode='w', suffix='.json', delete=False) as f:
      json.dump({'operands': [a, b], 'operation': 'addition'}, f)
      fname = f.name

  with open(fname) as f:
      payload = json.load(f)

  os.unlink(fname)

  result = subprocess.run(
      ['awk', '-v', f'a={payload[\"operands\"][0]}', '-v', f'b={payload[\"operands\"][1]}',
       'BEGIN { print a + b }'],
      capture_output=True, text=True
  )
  return result.stdout.strip()

if len(sys.argv) != 3:
  sys.exit(1)

try:
  print(add(sys.argv[1], sys.argv[2]))
except ValueError:
  sys.exit(1)
" "$@"
```

Inline tests can be nice because the closer the tests are to the code that's
being tested, the more likely they are maintained over time.

</details>

### Generating tests with AI

Tests are also easy for AIs to write. Use `attest skill` to print a skill which
is pre-tuned to produce good tests. Here's an example prompt:

> Write attest-style tests for the `tac` command.

<details>
<summary>Here's the output from Haiku 4.5:</summary>

```sh
#!/usr/bin/env bash

## Basic functionality - reverse lines from a file
testBasicFile() {
	echo -e "line1\nline2\nline3" > input.txt
	result=$(tac input.txt)
	[ "$result" = "$(echo -e "line3\nline2\nline1")" ]
}

## Reverse lines from stdin
testStdin() {
	result=$(echo -e "first\nsecond\nthird" | tac)
	[ "$result" = "$(echo -e "third\nsecond\nfirst")" ]
}

## Single line should remain unchanged
testSingleLine() {
	echo "only line" > input.txt
	result=$(tac input.txt)
	[ "$result" = "only line" ]
}

## Empty file produces no output
testEmptyFile() {
	touch empty.txt
	result=$(tac empty.txt)
	[ -z "$result" ]
}

## Multiple files are concatenated and reversed
testMultipleFiles() {
	echo -e "a\nb" > file1.txt
	echo -e "c\nd" > file2.txt
	result=$(tac file1.txt file2.txt)
	[ "$result" = "$(echo -e "d\nc\nb\na")" ]
}

## Non-existent file produces error
testNonExistentFile() {
	! tac nonexistent.txt 2>/dev/null
}

## Trailing newline handling
testTrailingNewline() {
	printf "line1\nline2\nline3" > input.txt
	result=$(tac input.txt)
	[ "$result" = "$(echo -e "line3\nline2\nline1")" ]
}

## Help flag works
testHelp() {
	tac --help || tac -h
}

## Version flag works
testVersion() {
	tac --version || tac -v
}

## Lines with special characters
testSpecialCharacters() {
	echo -e "hello\$world\nfoo@bar\n#comment" > input.txt
	result=$(tac input.txt)
	echo "$result" | grep -q "^#comment"
	echo "$result" | grep -q "foo@bar"
}

## File with only whitespace lines
testWhitespaceLines() {
	printf "line1\n  \nline3\n" > input.txt
	result=$(tac input.txt)
	[ "$(echo "$result" | wc -l)" -eq 3 ]
}

## Very long lines are handled correctly
testLongLines() {
	long_line=$(printf 'a%.0s' {1..1000})
	echo -e "$long_line\nshort" > input.txt
	result=$(tac input.txt)
	echo "$result" | grep -q "^short$"
}

## Reads from multiple sources correctly
testMixedInput() {
	echo "file line" > file.txt
	echo "stdin line" | tac - file.txt | head -1 | grep -q "file line"
}
```

</details>

AI can generate tests all day, so the important thing is how easy it is for a
human to quickly understand and assess the quality of AI-produced tests.

## Running tests

![](./.github/assets/serial.gif)

Now that we have some tests, AI-generated or not, it's time for the good part.

```sh
# Just run the tests in one file
attest example.test

# Run all tests in this directory
attest .

# Tests run in parallel by default; use --parallel to limit concurrency
attest --parallel 1 .

# List the tests that would run, without running them
attest list .
```

Pointed at a directory, `attest` walks it recursively and scans every shell
script it finds for test functions: files named `*.test`, `*.sh` or `*.bash`,
plus any other file whose first line is a shebang naming a shell (`sh`, `bash`,
`zsh`, `dash`, `ash`, `ksh`). Hidden files and directories are skipped, and so
are symlinks: `attest` runs every test function it finds, so a `result` link
into the nix store or a `tests/fixtures` link to a sibling checkout would
otherwise mean running code from a directory you never pointed it at. Anything
that isn't a regular file is skipped too: a named pipe sitting in the tree would
block the walk waiting for a writer. Pointed at a single file — or a symlink to
one — it scans that whatever it happens to be called.

Scanning is cheap for the scripts in the tree that aren't tests: a file is only
parsed as shell once its text actually spells a `test…` function definition, so
a repository full of build and install scripts costs a read apiece rather than
a parse apiece. A `--filter` narrows that further, before anything is parsed:
its file half is a path, so a file it can't name is never even read, and its
name half says what a definition has to be called, so a file that spells no
such name is read but not parsed. Re-running one test out of a large tree
therefore costs about what running that one file costs.

Not every script in a tree is shell `attest` can parse — zsh-only syntax, a
generated or templated file, or just a script with a syntax error in it. Those
are reported on stderr and skipped, so one unrelated file can't take down a run
it has no tests in. A malformed `#attest(...)` block is the exception: it is
attest's own syntax, so the file is a test file, and the error is fatal. Point `attest` straight at such a file, though, and the
parse error is fatal: you asked for that file specifically — unless it spells
no test function at all, in which case it is never parsed, and the answer is
that it holds no tests. A `--filter` that excludes the file has the same
effect, and for the same reason: no test of yours can come out of it, so its
syntax is nobody's business.

Each test runs under the shell its file's shebang asks for, falling back to
`/bin/sh` when that shell isn't installed and to `bash` for files without a
recognized shebang. A shell that isn't at the path the shebang gives is looked
for on `PATH` by name first, so `#!/bin/bash` still gets bash on a system that
installs it elsewhere (NixOS, Guix).

The options a shebang gives its shell are the test's too, so a file that opens
with `#!/usr/bin/env -S bash -euo pipefail` (or `#!/bin/bash -eu`) runs its
tests in strict mode, the way it runs on its own. The exceptions are the
tracing options — `-x`, `-v`, `-o xtrace`, `-o verbose` — since attest turns
xtrace on itself, at the test, and a lone `-` or `--`. A shebang whose shell
isn't installed loses its options with it: `/bin/sh` needn't understand them.

By default you get a progress bar while the run is in flight, a summary at the
end, and a report for each failure. Add `-v` if you also want a PASS/FAIL line
per test.

The report is colored on a terminal and plain anywhere else, so
`attest . > results.txt`, `attest . | grep '^FAIL'` and a CI log get the words
without escape sequences wrapped around them. `NO_COLOR` turns the color off
even on a terminal and `CLICOLOR_FORCE` turns it on even down a pipe (for a CI
runner that renders ANSI itself). Each stream is decided on its own, so
`attest . > results.txt` still colors the xtrace it leaves on your terminal.

Control characters in a test or file name are escaped (`\x1b`, `\x0d`, and the
C1 forms such as `\x9b`, which a terminal in UTF-8 mode obeys just the same)
wherever that name appears in the report. A shell takes almost anything as a
function name, including bytes a terminal reads as cursor movement — and the
name sits right next to the `PASS`/`FAIL` the report is for, so a test could
otherwise erase its own verdict and write a nicer one. `--json` is unaffected:
nothing interprets a name there, so it comes back byte for byte.

Every test runs in a temporary _context directory_ that collects logs and
temporary files created by the test. All of a run's context directories live
under one temporary directory that only the user running attest can open: a
context holds the test's working directory, the files it wrote anywhere in its
ephemeral root, and an `xtrace.log` of every command it ran with its arguments
already expanded — so a token or a key a test handled is in there verbatim, and
the default place for all of it is the shared `/tmp`.

### Selecting tests

Any `<file>/<test>` pair works as a target, and `--filter` narrows a wider run
down the same way — or a `<file>/<test>` target further, since a test has to
match both. A name without a `*` matches as a prefix, so you rarely have to
spell one out in full:

```sh
# Just one test
attest examples/md5sum.test/testHello

# Every test in one file, wherever that file turns up under the given directory
attest . --filter 'md5sum.test/'

# Every test whose name starts with "testHel"
attest . --filter testHel

# `*` is a wildcard
attest . --filter 'testVer*'
```

A filter is `[<file>/]<name>`, and the `/` is what tells the two halves apart:

- **With no `/` the whole thing is a test name**, never a file — which is why
  the file-only example above ends in one. `--filter md5sum.test` looks for a
  test whose name starts with `md5sum.test` and so matches nothing. The one
  exception is a leading `./`, which marks the argument as a path: all of it is
  then the file half, so `--filter ./md5sum.test` and
  `--filter ./examples/md5sum.test` mean the same as `'md5sum.test/'` and
  `'examples/md5sum.test/'`. Nothing is left for a name, so one cannot be
  appended behind the marker: as a *filter*,
  `./examples/md5sum.test/testHello` asks for a file at that whole path. Spell
  a filter that carries a name without the `./`, the way `list` prints it. As a
  *target* the same string still works — there the split is decided by the
  filesystem, and only where the left half is a file that exists.
- **The file half is a path suffix**, compared a whole component at a time and
  with no wildcards: `md5sum.test/` and `examples/md5sum.test/` both select the
  file, while `um.test/` and `md5*.test/` select nothing. An empty name half
  (`md5sum.test/`) means every test in the file.
- **The name half is where `*` works.** Without one it matches as a prefix
  (`testHel` catches `testHelp` and `testHello`); with one it has to match the
  name in full, so `*Help` is a suffix match and `test*` is everything.

`list` accepts the same targets and `--filter`, so you can check what a
selection covers before running it. Each line it prints is a `<file>/<test>`
selector, relative to the directory you ran it in, that can be passed back as a
target or a filter:

```sh
❯ attest list examples/md5sum.test
examples/md5sum.test/testHelp
examples/md5sum.test/testVersion
examples/md5sum.test/testHello

❯ attest examples/md5sum.test/testHello
```

A selector is still a filter, though, so its name half matches as a prefix like
any other: a line of `list` selects its own test *and* every test in that file
whose name starts with it. Where one name extends another, the shorter one's
line selects both:

```sh
❯ attest list examples/failing.test/testWhoami
examples/failing.test/testWhoami
examples/failing.test/testWhoamiFailing
```

The directories are part of the selector because the file half is only a
suffix: two files named `x.test` in different directories would otherwise list
identically, and either line would select both of their tests.

### Shell completion

`attest` completes targets for you: the script files it would discover, and the
test functions inside them. There's no separate completion file to install —
the binary prints its own completion script when `COMPLETE` names your shell:

```sh
# bash (~/.bashrc)
source <(COMPLETE=bash attest)

# zsh (~/.zshrc, after compinit)
source <(COMPLETE=zsh attest)

# fish (~/.config/fish/config.fish)
COMPLETE=fish attest | source
```

With that in place, `attest examples/md5<TAB>` completes the file name and
`attest examples/md5sum.test/<TAB>` offers `testHelp`, `testVersion` and
`testHello`.

What comes back for a target is the selector form above — the same string
`attest list` prints. A `./` you typed is dropped on the way, because behind one
a `--filter` is all file path (see [Selecting tests](#selecting-tests)) and
`./examples/md5sum.test/testHello` would then name a file rather than a test.

`--filter` completes the same selectors, plus the two shapes that are only a
filter — because a filter is a pattern and not a path, so what is being typed
there isn't always the same thing:

- **A bare test name.** With no `/` typed yet, a filter is all name (again, see
  [Selecting tests](#selecting-tests)), so that is what is offered:
  `--filter testHel<TAB>` gives `testHelp` and `testHello`, the names
  themselves rather than the selectors they appear in.
- **A file with its trailing `/`.** `--filter examples/md5<TAB>` completes to
  `examples/md5sum.test/`, the file-only form, since without the `/` the same
  string is the *name* pattern `md5sum.test` and selects nothing.

### Other options

- `--timeout SECS` — kill a test after this much wall-clock time and report it
  as `TIME`. A test whose `#attest(wall < …)` bound is shorter is killed at
  that bound instead, as a failure of the condition (see
  [Decorators](#decorators))
- `--bail` — end the run at the first failure. The tests still in flight are
  abandoned rather than killed, so the run itself lasts as long as the slowest
  of them (see [Stopping a run early](#stopping-a-run-early))
- `--repeat N` — run each test N times, and list the tests that didn't pass
  every run above the results (see [Fuzz testing](#fuzz-testing))
- `--json` — print one JSON object per test instead of the colored output
  (schema below)
- `--override SPEC` — copy a binary into the test's `bin/` dir so tests resolve
  that name to it. `SPEC` is a path (`/usr/bin/example`) or a mapping
  (`example=/usr/bin/override`)
- `--bin-dir DIR` — prepend DIR to each test's PATH, without copying anything
- `--strace CMD` — run CMD under strace, saving the log to the test's context
  dir. `CMD` is a command name or a path to one; tests that call it by its base
  name get the traced version
- `--update-decorators` — rewrite the `#attest(...)` bounds the run broke
  instead of failing on them; `--add-decorators` — write a block above each
  test that has none (see [Generating and updating
  decorators](#generating-and-updating-decorators))
- `--update-snapshots` — write the `#attest(stdout = …)` snapshots the run
  didn't match instead of failing on them (see [Snapshots of
  stdout](#snapshots-of-stdout))
- `-d`, `--debug` — enable debug logging

### Stopping a run early

Normally a run ends once every selected test has finished, and the summary
counts all of them. Two things cut a run short, and they do it differently —
one abandons the tests still in flight, the other kills them:

- **`--bail`.** The first failure ends the run. No further tests are launched,
  _and the tests that were already running are abandoned_ — they are never
  reported, as neither failures nor skips, so the summary's total counts only
  the tests that had finished by then. With `--parallel 4`, a failure in the
  very first batch can leave a hundred-test selection reporting `1 total`:

  ```
  ❯ attest . --bail --parallel 4
  FAIL  testAFastFail                            (5ms)
  ...

  Results: 0 passed, 1 failed, 1 total
  Time:   4.06s
  ```

  Abandoned is not the same as killed, though, and the `4.06s` is where that
  shows: the three tests sharing the first batch with the failure were each a
  `sleep 4`, and `attest` waited for every one of them to exit on its own
  before giving up on it. So `--bail` makes a run _fail_ fast, not _finish_
  fast. Everything those tests produced is still discarded — no report line, no
  `--save-context` directory, nothing in the total — but they do run to the
  end, traps and side effects included, and nothing bounds the wait: a single
  `sleep 600` in flight holds the run for ten minutes after the failure has
  been printed. Pair `--bail` with `--timeout`, which does kill and so caps the
  wait at one timeout, or with `--parallel 1`, where there is nothing in flight
  to wait for.

  The exit status is 1, as for any run with a failure in it.

- **`^C` (or `SIGTERM`).** This one kills: every running test's process tree is
  `SIGKILL`ed, so no `trap` inside a test runs on the way out, and `attest`
  abandons the run. There is no summary at all, just
  `Error: interrupted; killed 2 running test(s)` on stderr and exit status 1.
  Results from tests that already finished are discarded along with it, so use
  `-v` (or `--json`) if you want a record of them as they go. Tests run in
  their own sessions, which is why `attest` has to do this killing itself: the
  terminal's `^C` reaches `attest` only, never the tests.

A run also winds down early if whatever was reading its output goes away:
`attest . | head -1` kills the running tests and dies of `SIGPIPE` like any
other filter, rather than finishing the suite with nobody left to report to.

### JSON output

`--json` replaces the colored output with JSONL: one object per test, printed
as each test finishes, so another program can consume the results.

```sh
attest . --json | jq -c '{name, status, duration_ms}'
```

Every object carries the same keys:

- `name` — display name of the test, verbatim (the terminal output escapes
  control characters in it, this does not)
- `file` — absolute path of the script the test was found in
- `selector` — the test as `attest list` prints it, which can be passed back as
  a target. The same for every `--repeat` run of a test, unlike `name`
- `run` — which of the test's `--repeat` runs this was, counting from 1
- `status` — `pass`, `fail`, or `timeout` (the `--timeout` was exceeded)
- `duration_ms` — wall-clock time of the test, in milliseconds
- `stdout` — everything the test wrote to stdout
- `xtrace` — the test's xtrace log (its stderr, with the traced commands)
- `strace` — object mapping each `--strace` command to its log, keyed by the
  command's base name (`--strace /usr/bin/curl` appears as `curl`); `{}`
  without `--strace`
- `resources` — cgroup usage, or `null` when it isn't available
- `syscalls` — for a test with a `syscalls` condition, an object counting
  each watched system call the test's tree made (`{"socket": 1, "connect":
  1}`, by name); `null` when nothing was watched
- `violations` — the test's [decorator](#decorators) conditions that didn't
  hold; `[]` when every one held or none was written

When present, `resources` holds whichever of `cpu_user_usec`,
`cpu_system_usec`, `memory_peak`, `io_read_bytes`, `io_write_bytes` and
`pids_peak` the cgroup reported — the same numbers as the resource usage line
described below, in microseconds and bytes.

Each entry of `violations` is an object with `line` (the 1-based line of the
condition in the file), `condition` (its text as written, `cpu < 10ms`) and
`message` (what was measured instead, `cpu was 12.2ms`). A `syscalls` or
`writes` violation also carries `offenders`, the full list of what the
message names only the first few of. A `stdout` violation carries `snapshot`
(the absolute path of the snapshot file) and `diff` (the unified diff the
terminal report shows, or `null` when there is none: the snapshot is missing,
or one side is too big to diff). A test with any is
`fail`: a decorator failure is a failure of the ordinary kind — except under
`--update-decorators`, where it is `pass` and the entry says what was
rewritten (unless one of its violations has no number to rewrite), and for a
`stdout` violation under `--update-snapshots`. The list of edits then goes to stderr, so stdout stays JSONL.

Under `--repeat`, group by `selector` to see how often each test failed:

```sh
attest . --repeat 10 --json |
  jq -sc 'group_by(.selector)[] | {selector: .[0].selector, runs: length, failed: map(select(.status != "pass")) | length}'
```

The exit status is unchanged by `--json`: 1 if any test failed, 0 otherwise.

### Containerized tests

If your application requires some dependencies in a Docker container, you can
run `attest` in a container with this recipe:

```sh
docker run --rm -v $(which attest):/bin/attest -v $(pwd):/tests <image name> attest /tests
```

The container has to be able to mount overlayfs (see above): a plain `docker
run` usually can't, and attest refuses to run outside an overlay. Pass
`--privileged` (or `--cap-add SYS_ADMIN --security-opt apparmor=unconfined`,
and `--security-opt seccomp=unconfined` where the default profile blocks
`mount`) so it can.

### Fuzz testing

If your application spawns subprocesses, `attest` can randomly distort their
timing:

```sh
attest --fuzz examples/race_condition.test
```

While a test runs, `attest` keeps picking one of its descendant processes at
random and either pausing it with `SIGSTOP` or letting a previously paused one
go again with `SIGCONT`. A subprocess therefore stays stopped for an
unpredictable while rather than a fixed delay. This option also works nicely
with `--repeat`.

<details>
<summary>Example</summary>

Without `--fuzz`, you might not realize there's a nasty race condition hiding in
this file (`-v` gives us a line per test instead of just the summary):

```
❯ attest -v --parallel 1 --repeat 10 examples/race_condition.test
PASS  testGrepQ#1                              (1.06s)
      cpu=7.8ms+4.8ms  mem=2.8MiB  pids=5
PASS  testGrepQ#2                              (1.07s)
      cpu=6.2ms+6.2ms  mem=3.1MiB  pids=5
PASS  testGrepQ#3                              (1.07s)
      cpu=6.2ms+6.2ms  mem=2.6MiB  pids=5
PASS  testGrepQ#4                              (1.07s)
      cpu=6.2ms+6.2ms  mem=3.4MiB  pids=5
PASS  testGrepQ#5                              (1.07s)
      cpu=6.3ms+6.3ms  mem=3.4MiB  pids=5
PASS  testGrepQ#6                              (1.06s)
      cpu=8.7ms+3.7ms  mem=3.4MiB  pids=5
PASS  testGrepQ#7                              (1.07s)
      cpu=5.9ms+6.9ms  mem=3.0MiB  pids=5
PASS  testGrepQ#8                              (1.07s)
      cpu=6.3ms+6.3ms  mem=3.1MiB  pids=5
PASS  testGrepQ#9                              (1.06s)
      cpu=6.1ms+6.1ms  mem=3.1MiB  pids=5
PASS  testGrepQ#10                             (1.07s)
      cpu=6.2ms+6.2ms  mem=2.8MiB  pids=5

Results: 10 passed, 10 total
Time:   10.69s
```

Now let's add some fuzziness to the timing (each `FAIL` is also followed by the
test's xtrace output and a diagnostic snippet pointing at the failing command,
elided here):

```
❯ attest -v --parallel 1 --fuzz 0.9 --repeat 10 examples/race_condition.test
PASS  testGrepQ#1                              (3.47s)
      cpu=5.5ms+7.3ms  mem=2.8MiB  pids=5
FAIL  testGrepQ#2                              (4.09s)
      cpu=6.7ms+6.0ms  mem=3.2MiB  pids=5
FAIL  testGrepQ#3                              (5.10s)
      cpu=4.7ms+7.8ms  mem=2.9MiB  pids=5
PASS  testGrepQ#4                              (3.59s)
      cpu=6.3ms+6.3ms  mem=3.5MiB  pids=5
FAIL  testGrepQ#5                              (2.39s)
      cpu=5.8ms+6.8ms  mem=3.1MiB  pids=5
PASS  testGrepQ#6                              (6.51s)
      cpu=5.3ms+7.4ms  mem=3.1MiB  pids=5
FAIL  testGrepQ#7                              (3.08s)
      cpu=7.1ms+5.7ms  mem=3.1MiB  pids=5
FAIL  testGrepQ#8                              (3.34s)
      cpu=4.3ms+8.1ms  mem=3.4MiB  pids=5
PASS  testGrepQ#9                              (2.68s)
      cpu=6.3ms+6.3ms  mem=3.1MiB  pids=5
FAIL  testGrepQ#10                             (2.08s)
      cpu=6.2ms+6.2ms  mem=2.6MiB  pids=5

Flaky (passed some runs, failed others):
  examples/race_condition.test/testGrepQ  6 of 10 failed

Results: 4 passed, 6 failed, 10 total (1 of 1 tests did not pass every run)
Time:   36.35s
```

With `--repeat`, the tests that didn't pass every run are listed above the
results: the flaky ones, most failures first, apart from those that failed every
run and so are broken rather than flaky. Timeouts count as failures and are also
given separately (`3 of 10 failed (1 timed out)`), and under `--bail` only the
runs that finished are counted. Each test is printed as `attest list` prints it,
so you can paste it back to dig into that one:
`attest --fuzz --repeat 50 examples/race_condition.test/testGrepQ`.

We were able to shake out the race condition by adding random delays in the
test. The `grep -q` example above is obviously contrived, but imagine you were
checking for firewall rules with `iptables | grep -q`.

You'll also notice the test took over 3 times longer. You can adjust how
aggressive the fuzzer is with `--fuzz`'s optional value, which must be strictly
between 0 and 1 (default `0.5`): the higher it is, the more often a process is
paused instead of resumed.

</details>

## Debugging tests

![](./.github/assets/diagnostic.gif)

When a test fails, you can save its context:

```sh
attest . --save-context ./results
```

This directory contains, per test, its xtrace and stdout logs, the test's
working directory under `cwd/` (so a scratch file written to `$PWD` shows up at
`results/<test>/cwd/x`), and every file it created or modified elsewhere, laid
out by absolute path (a write to `/tmp/x` shows up at
`results/<test>/tmp/x`).

Saving into the same directory again replaces each test's earlier copy rather
than adding to it, so a file the test no longer writes does not linger in its
delta. Only a directory holding an `xtrace.log` counts as an earlier copy:
anything else that happens to have a test's name is left in place, and that
test's context is not saved (with a warning naming the path).

Saved files keep their permissions, minus the set-user-ID, set-group-ID and
sticky bits: those files are whatever the test chose to write, and the copy is
owned by whoever ran attest (root, when it runs under `sudo` so that overlays
can be mounted), so a test that left a `chmod u+s` binary behind must not get
one carried out of its sandbox for anyone with access to the saved context to
run.

To see the syscalls a command makes, trace it with `--strace` and save the
context — the log lands at `results/<test>/strace/<cmd>.log`:

```sh
attest . --strace curl --save-context ./results
```

Failed tests always print their xtrace output. You can also stream the xtrace
output live with the `-vv` flag:

![](./.github/assets/xtrace.gif)

### Reading a failure report

A failure is reported in three parts: the `FAIL` line, the test's xtrace log,
and a snippet of the source. Here's the whole thing for the `md5sum` test from
the top of this README, with one digit of the expected hash changed:

```
❯ attest md5sum.test
FAIL  testHello                                (50ms)
--- xtrace: testHello ---
+8: testHello
++5: md5sum
++5: echo hello
+5: result='b1946ac92492d2347c6235b4d2611184  -'
+7: '[' 'b1946ac92492d2347c6235b4d2611184  -' = 'b1946ac92492d2347c6235b4d2611185  -' ']'
error: command failed
 --> md5sum.test:7:2
  |
4 | testHello() {
5 |     result=$(echo hello | md5sum)
6 |
7 |     [ "${result}" = "b1946ac92492d2347c6235b4d2611185  -" ]
  |     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
8 | }
  |

  left: "b1946ac92492d2347c6235b4d2611184  -"
 right: "b1946ac92492d2347c6235b4d2611185  -"
  diff: "b1946ac92492d2347c6235b4d2611184  -"
                                        ^
        "b1946ac92492d2347c6235b4d2611185  -"
                                        ^
```

Each trace line is prefixed with the line of your file the command came from,
so `+7:` is the `[` on line 7. A `++` prefix marks a command that ran in a
subshell — here the two halves of `$(echo hello | md5sum)`. The exception is
the very first line, which is the runner calling the test function: its number
belongs to the small script `attest` generates, not to your file.

The `-->` line names the file the way `list` does — by the path it was found
under, relative to where you ran `attest` (`tests/net/dns.test:7:2` for
`attest .`) — so two files with the same name stay apart and the location
opens straight from the terminal.

The snippet points at the last command the trace recorded, with up to three
lines of context on either side, clamped to the enclosing function so it never
runs on into the next test. Subshell lines are skipped when locating it, so a
command that failed inside `$(...)` or in one side of a pipe is reported at the
statement containing it rather than at the command itself. So is anything an
`EXIT` trap ran: the shell runs `trap 'rm -rf "$tmp"' EXIT` *after* the
failure, with line numbers of its own (`+1: rm -rf /tmp/…` in the trace), and
the snippet stays on the last command of the test before the trap fired —
whether the trap is a command string or names a cleanup function. A function
from a file the test `source`d counts lines of that file, so its trace lines
carry the file's path (`/path/lib.sh+5: …`) and a failure inside it is
reported at the test's call into it. A command
the shell gave up on while expanding it — `$unset` under `set -u`, `${x:?}`,
`$((1/0))`, a bad substitution — never makes it into the trace at all, so the
snippet takes its line from the shell's own error instead (`line 11: NOPE:
unbound variable`), rather than blaming the command before it. A timed-out
test gets the same snippet under `test timed out`, pointing at whatever it was
running when the clock ran out.

A test that failed only a [decorator](#decorators) condition gets a different
report: its commands all succeeded, so there is no xtrace to replay and no
command to blame. Instead, one snippet per failed condition under `assertion
on the run failed` underlines the condition itself, labelled with what the
run measured. A test killed at its `wall` bound gets both: its xtrace, the
`wall` condition's snippet, and then a snippet under `test killed at its wall
bound` pointing at whatever it was running at the time.

When the failing command is a comparison — `[`, `test` or `[[` with `=`, `==`,
`!=`, `-eq`, `-ne`, `-lt`, `-le`, `-gt` or `-ge` — both operands are recovered
from the trace and printed as `left` and `right`, so you don't have to pick them
out of the quoting yourself. `[ "$a" = "$b" ]` and `test "$a" = "$b"` are the
same builtin spelled two ways and report identically. For `=`, `==` and `!=` a
character-level `diff` of the two follows, which is what finds the stray space
or the changed digit. On a terminal the characters that differ are colored (red
on the first line, green on the second); anywhere else — a file, a pipe, a CI
log — there is no color to show them, so each `diff` line is followed by a line
of `^` under them instead, as above. Newlines and tabs in an operand are
printed as `\n` and `\t` to keep the lines aligned.

### Where a test's own output goes

A test never writes to your terminal. Both of its streams are captured into its
context directory:

- stdout goes to `stdout.log`
- stderr goes to `xtrace.log`, interleaved with the trace, so each line lands
  directly under the command that produced it

Only `xtrace.log` is ever printed — it's what you see under a `FAIL` and what
`-vv` streams live. A test's stdout is invisible unless you keep the context with
`--save-context` (or read it out of `--json`, or compare it against a
[snapshot](#snapshots-of-stdout)), which is worth knowing before you reach for
`echo` to debug a failure:

```sh
testFails() {
	echo "where did this go?"    # stdout.log, which nothing prints
	echo "this one shows up" >&2 # the FAIL report, right below its own command
	false
}
```

```
❯ attest demo.test
FAIL  testFails                                (50ms)
--- xtrace: testFails ---
+8: testFails
+4: echo 'where did this go?'
+5: echo 'this one shows up'
this one shows up
+6: false
...
```

So send anything you want to see on failure to stderr, and don't redirect either
stream to `/dev/null`: that throws away the only report you get.

Control bytes in a printed log are escaped (`\x1b`, `\x0d`, and the C1 controls
spelled out in UTF-8 as `\xc2\x9b`, …), keeping only newlines and tabs: a log is
replayed into the terminal reporting on the test, and a cursor-movement sequence
in it would otherwise erase and rewrite the lines around it. `--json` and
`--save-context` still give you the log byte for byte.

A test's context directory is live — that's where its logs are written and where
its working directory sits — so a test can also delete `stdout.log` or
`xtrace.log` and put something else at the name. `attest` reads back only the
regular file it opened there itself: a symlink left in a log's place is not
resolved to whatever host file it names, and a named pipe is not waited on for a
writer that will never come. Either way the log simply reads as missing.

Standard input, by contrast, is _not_ redirected — every test inherits
`attest`'s own stdin, and all of them share it. A command inside a test that
reads stdin therefore consumes whatever `attest` was given, two tests reading it
in parallel race over the same bytes, and if nothing is ever written there (an
idle terminal, say) the test simply blocks until `--timeout` kills it — or for as
long as the run lasts, without one. Redirect explicitly whenever a test runs
something that might read stdin: `mycmd < input.txt`, or `mycmd < /dev/null`.

### Resource usage

Result lines can carry a second line describing what the test actually
consumed:

```
PASS  testGrepQ#1                              (1.06s)
      cpu=7.8ms+4.8ms  mem=2.8MiB  pids=5
```

`cpu` is user plus system time, `mem` the peak memory, `io` the bytes read and
written, and `pids` the largest number of processes alive at once. Fields with
nothing to report are left out.

These numbers come from a cgroup created per test, so the line is absent
altogether when `attest` can't make one — cgroup v2 not mounted, or no
permission to create a child cgroup, which `-d` will tell you about. The run
carries on without them either way. A [decorator](#decorators) turns any of
them into an assertion.

## Installation

`attest` runs on Linux only: test isolation is built out of overlayfs and
`pivot_root`, and resource usage comes from cgroup v2, none of which have
equivalents elsewhere. It does not compile on macOS or Windows.

<details>
<summary>Crates.io</summary>

![Crates.io Total Downloads](https://img.shields.io/crates/d/attest)

#### Install from crates.io

```sh
cargo install attest
```

</details>
