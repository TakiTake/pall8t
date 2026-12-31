//! Small helpers shared across modules.

use anyhow::{Context, Result, anyhow};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Runs `program` with `args`, capturing stdout. A spawn failure or
/// non-zero exit becomes an error carrying the full command line and the
/// trimmed stderr. The contract for every CLI call in this crate whose
/// output is *parsed* (`container list`, `container image ls`, git) —
/// error reporting can't drift between those callers. [`run_streaming`] is
/// the sibling contract for calls whose output is only ever *shown*, not
/// parsed; its errors can't carry captured stderr, since none was captured.
pub(crate) fn run_ok(program: &str, args: &[String]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("failed to run: {program} {}", args.join(" ")))?;
    if !out.status.success() {
        return Err(anyhow!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// How often [`run_ok_timeout`] asks whether the child is done. Short
/// enough that the bound is the bound rather than the bound plus a tick,
/// long enough that waiting costs nothing measurable.
const REAP_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// [`run_ok`] under a deadline, for the best-effort integrations on the
/// launch path.
///
/// `run_ok` is the right contract where a wedged child means pall8t is
/// broken anyway. It is the wrong one where the caller's own documented
/// answer to failure is "warn and carry on" — the herdr bridge degrades
/// to no bridge, so a child that never exits is strictly worse than one
/// that fails: the user gets no sandbox at all instead of a sandbox
/// without the bridge (issue #86).
///
/// The child is killed and reaped on expiry. Output is drained on threads
/// rather than after the wait, because a child that fills a pipe buffer
/// blocks on the write and would never reach the exit this function is
/// waiting for — the deadline would hold, but only by killing a child
/// that was merely talkative.
pub(crate) fn run_ok_timeout(
    program: &str,
    args: &[String],
    limit: std::time::Duration,
) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run: {program} {}", args.join(" ")))?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = std::io::Read::read_to_end(pipe, &mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = std::io::Read::read_to_end(pipe, &mut buf);
        }
        buf
    });

    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        match child
            .try_wait()
            .with_context(|| format!("failed to wait for: {program} {}", args.join(" ")))?
        {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow!(
                    "`{program} {}` did not finish within {}s and was stopped",
                    args.join(" "),
                    limit.as_secs()
                ));
            }
            None => std::thread::sleep(REAP_POLL),
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if !status.success() {
        return Err(anyhow!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// Runs `program` with `args`, streaming its output live instead of
/// capturing it — for long commands (`container build`, `container system
/// start`) whose progress the user needs to see, not parse. Both the
/// child's stdout and stderr are pointed at *our* stderr (stdout via a
/// dup'd fd, not a forwarding thread), so a caller's own stdout stays
/// clean/machine-readable (e.g. `pall8t build`'s final `built <tag>` line,
/// `pall8t ls --json`) while the child's chatter interleaves with pall8t's
/// own `eprintln!` progress messages. Whether it actually arrives
/// line-by-line depends on the child's own stdio buffering (typically
/// line-buffered on a TTY, block-buffered otherwise) — this just removes
/// pall8t's own buffering, it doesn't control the child's.
///
/// `stdin` is caller-chosen rather than hardcoded, because the right
/// answer genuinely differs by call site: a build has no business reading
/// it, so `container build` passes `Stdio::null()` — but `container
/// system start` can prompt interactively (e.g. apple/container's
/// default-kernel-install confirmation on a fresh machine), so that caller
/// picks `Stdio::inherit()` when its own stdin is a TTY (and `null()`
/// otherwise, to avoid handing a piped payload to an unexpected prompt).
/// `Command::status()` inherits stdin by default if left unset (unlike
/// [`run_ok`]'s `Command::output()`, which doesn't) — this parameter
/// exists so no caller relies on that default by accident.
///
/// A spawn failure or non-zero exit becomes an error carrying the command
/// line; unlike `run_ok` it cannot also carry the child's stderr, since
/// that already streamed to the user rather than being captured.
pub(crate) fn run_streaming(program: &str, args: &[String], stdin: Stdio) -> Result<()> {
    let err = std::io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .context("cannot duplicate stderr for streaming")?;
    let status = Command::new(program)
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::from(err))
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("failed to run: {program} {}", args.join(" ")))?;
    if !status.success() {
        return Err(anyhow!(
            "`{program} {}` failed (see output above)",
            args.join(" ")
        ));
    }
    Ok(())
}

/// Writes `content` to `path` (creating parent directories) only if the
/// file doesn't exist yet — an existing file, user-edited or not, is
/// never touched. Returns whether the file was created.
pub fn ensure_file(path: &Path, content: &str) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(true)
}

/// Expands a leading `~` against the host's home directory. Config paths
/// are written the way a user types them; every consumer needs the real
/// path.
pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Lowercase, ASCII-alphanumeric-or-dash rendering of `name`, trimmed of
/// leading/trailing dashes. `"workspace"` when nothing survives.
pub fn slug(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = s.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "workspace".to_string()
    } else {
        trimmed
    }
}

/// Longest slug a [`path_key`] carries. apple/container 1.2.0 rejects any
/// container name longer than 63 characters (`ManagedContainer.nameValid`,
/// apple/container#1956); 1.0.0 checked the shape only, so a workspace with
/// a long basename ran there and fails here. [`crate::container::run_name`]
/// spends 7 characters on `pall8t-`, 9 on the `-` and the hash, and one
/// more `-` before the pid, so a 32-character slug leaves 14 digits of pid
/// headroom against the cap — far more than any OS hands out.
const SLUG_MAX: usize = 32;

/// Stable short key for a path: `<slug(basename)>-<sha256(path)[..8hex]>`,
/// the slug capped at [`SLUG_MAX`]. The hash keeps two paths sharing a
/// basename distinct — and carries that uniqueness by itself, so capping
/// the slug costs readability, never correctness. Shared by container names
/// and image tag bases so the derivation can't drift between them.
pub(crate) fn path_key(path: &Path) -> String {
    let name = path.file_name().map_or_else(
        || "workspace".to_string(),
        |s| s.to_string_lossy().into_owned(),
    );
    format!(
        "{}-{}",
        capped_slug(&name),
        crate::container::sha256_hex_prefix(path.to_string_lossy().as_bytes(), 4)
    )
}

/// [`slug`], cut to [`SLUG_MAX`]. Counted in `char`s, the way
/// apple/container counts them (`name.count`, over Swift Characters) — the
/// slug is ASCII either way, so the two agree. A cut landing inside a run
/// of `-` would leave `--` in front of the hash, so the tail is re-trimmed;
/// `slug` trims both ends, so the slug starts with an alphanumeric and at
/// least that first character always survives.
fn capped_slug(name: &str) -> String {
    cut_at(&slug(name), SLUG_MAX)
}

/// `s`, cut to `budget` characters and re-trimmed of trailing dashes.
/// Counted in `char`s the way apple/container counts them (`name.count`,
/// over Swift Characters) and the way herdr counts its own cap — every
/// caller feeds this ASCII, so char and byte counts agree.
///
/// The re-trim is the whole reason this is shared: a cut landing inside a
/// run of `-` leaves a dangling one (`foo--` before a hash, `foo--2`
/// before a counter), and that rule having two homes is how the two caps
/// ([`SLUG_MAX`] and herdr's, in [`crate::naming`]) would drift apart.
pub(crate) fn cut_at(s: &str, budget: usize) -> String {
    // The trim is unconditional, not just on the cutting path: a caller
    // whose input can already end in `-` (a name a user typed, unlike a
    // `slug`, which trims both ends itself) needs it either way.
    s.chars()
        .take(budget)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

/// Appends one line to a best-effort log, creating it if needed. Both
/// append-only logs in this crate are written this way, and neither may
/// turn a failed write into a failed operation — so errors are dropped
/// here rather than at each call site.
pub(crate) fn append_line(path: &Path, line: &str) {
    use std::io::Write;
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(line.as_bytes()));
}

/// The pid an orphaned child is reparented to.
const INIT_PID: libc::pid_t = 1;

/// Gap between checks of whether the spawning run is still there — long,
/// because nothing depends on noticing promptly.
const PARENT_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the `pall8t run` that spawned this process is still around:
/// our parent is still `original`, and `original` isn't init itself.
///
/// Both halves matter. `pall8t run` keeps its pid when it execs into the
/// `container` client, so an unchanged parent means the session is live;
/// but a child spawned by a run that then failed immediately looks up and
/// sees pid 1, and a value compared against itself never changes — reading
/// that as "alive" is what leaked a relay per failed run (pinned by
/// `the_relay_exits_once_the_run_that_spawned_it_is_gone`). `original` is
/// therefore sampled as early as the spawned process can manage: whatever
/// runs before the sample is time the parent can exit in.
pub(crate) fn spawning_run_alive(original: libc::pid_t) -> bool {
    original != INIT_PID && spawning_run() == original
}

/// This process's parent right now. Every spawned helper samples it as
/// its first act — whatever runs before the sample is time the parent can
/// exit in, and a value sampled late can already be init's. Keeping the
/// sample here keeps it next to the rule that makes it load-bearing, and
/// leaves no `unsafe` in the callers.
pub(crate) fn spawning_run() -> libc::pid_t {
    // SAFETY: getppid cannot fail and has no preconditions.
    unsafe { libc::getppid() }
}

/// Blocks until [`spawning_run_alive`] stops holding. Polling getppid is
/// the portable way to observe reparenting without a supervision protocol.
pub(crate) fn wait_out_spawning_run(original: libc::pid_t) {
    while spawning_run_alive(original) {
        std::thread::sleep(PARENT_POLL);
    }
}

/// Seconds since the Unix epoch, `0` when the clock is before it — the
/// timestamp both append-only logs in this crate (the relay's audit log,
/// the agent namer's) put on every line, so their lines can be read
/// together.
pub(crate) fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How long ago `entry` was last modified, or `None` when that can't be
/// read — an absent or unreadable mtime, or one in the future (a clock
/// step, a filesystem with coarse timestamps). `relay::reap_stale_sockets`
/// deletes things based on this and must read `None` as *don't reap*, so
/// the "unknown age" case is decided here once rather than in the walk.
/// (It had a sibling in `herdr`, reaping per-run copies of the herdr CLI,
/// until the verified cache started being mounted read-only instead —
/// ADR-0007's copy, and its reaper, are gone.)
pub(crate) fn entry_age(entry: &std::fs::DirEntry) -> Option<std::time::Duration> {
    entry
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_table() {
        assert_eq!(slug("My Repo"), "my-repo");
        assert_eq!(slug("--x--"), "x");
        assert_eq!(slug(""), "workspace");
        assert_eq!(slug("日本語"), "workspace");
    }

    /// Regression pin: extracting `cut_at` out of `capped_slug` first gave
    /// it `capped_slug`'s short-circuit — return `s` untouched when it
    /// already fits — which silently dropped the trim for the caller whose
    /// input can end in a dash without being cut. `capped_to("foo---", 30)`
    /// then yielded `foo---`, and the agent name came out `foo----2`.
    #[test]
    fn cut_at_trims_the_tail_even_when_nothing_was_cut() {
        assert_eq!(
            cut_at("foo---", 30),
            "foo",
            "a name well inside the budget still may not end on a dash: the \
             caller appends `-<counter>` to whatever comes back"
        );
        assert_eq!(
            cut_at("foo", 30),
            "foo",
            "and one that is already clean \
             round-trips byte for byte"
        );
        assert_eq!(
            cut_at("ab---cd", 5),
            "ab",
            "a cut landing inside a run of dashes drops the whole run, not \
             just the one character it split"
        );
        assert_eq!(
            cut_at("---", 30),
            "",
            "nothing has to survive — the \
             callers decide what an empty result means"
        );
    }

    #[test]
    fn capped_slug_table() {
        let at_cap = "a".repeat(SLUG_MAX);
        assert_eq!(
            capped_slug(&at_cap),
            at_cap,
            "a slug exactly at the cap is untouched"
        );
        assert_eq!(
            capped_slug(&format!("{at_cap}b")),
            at_cap,
            "one character over is cut to the cap"
        );
        assert_eq!(
            capped_slug("short-name"),
            "short-name",
            "the common case must round-trip byte for byte — capping may not \
             churn existing image tags and clone dirs"
        );

        // The cut lands inside the run of dashes `slug` left behind for the
        // spaces, which would otherwise put `--` in front of the hash.
        let cut_on_a_dash = format!("{}   tail", "a".repeat(SLUG_MAX - 1));
        assert_eq!(
            capped_slug(&cut_on_a_dash),
            "a".repeat(SLUG_MAX - 1),
            "a cut landing in a run of separators must not leave a trailing dash"
        );
    }

    #[test]
    fn path_key_is_bounded_and_still_separates_paths() {
        let long = "a-very-long-workspace-directory-name-".repeat(6);
        let a = Path::new("/Users/me/one").join(&long);
        let b = Path::new("/Users/me/two").join(&long);

        for p in [&a, &b] {
            assert!(
                path_key(p).chars().count() <= SLUG_MAX + 1 + 8,
                "the key is the capped slug, a dash, and 8 hex characters: {}",
                path_key(p)
            );
        }
        assert_ne!(
            path_key(&a),
            path_key(&b),
            "two paths sharing a truncated basename must stay distinct — the \
             hash is what carries uniqueness once the slug is cut"
        );
    }

    // The property that actually matters here — a child's stdout lands on
    // *our* stderr, never on our real stdout — isn't safely testable
    // in-process: proving it means swapping this test binary's own fd 1,
    // which `cargo test`'s default parallel harness also writes to from
    // every other concurrently running test. Doing that correctly needs an
    // out-of-process re-exec harness this crate doesn't have elsewhere, so
    // it's left unverified here rather than adding a fragile one-off. What
    // IS worth covering without any of that: a failing command still
    // surfaces as an `Err` carrying the command line, same contract as
    // `run_ok`.

    /// The bound is the point, so it is asserted against a child that
    /// really does outlast it rather than against a mock. Two claims: the
    /// call returns inside the bound (not after the child's own minute),
    /// and it returns an error rather than an empty success — a launch
    /// that silently treated a wedged download as "fine" would be worse
    /// than one that hung, because it would go on to mount nothing.
    #[test]
    fn run_ok_timeout_stops_a_child_that_outlasts_its_bound() {
        let limit = std::time::Duration::from_millis(200);
        // The child outlasts the bound by a wide margin but finishes
        // quickly in absolute terms, and both halves of that matter. Wide,
        // so a loaded machine cannot make it finish inside the bound by
        // accident. Quick, because this test has to *fail fast* when the
        // deadline stops working: with a `sleep 60` here, a broken
        // deadline meant a minute of waiting, which `cargo mutants` scored
        // as a timeout rather than as the catch it actually was. A child
        // that exits on its own returns `Ok`, so the `expect_err` below
        // fires the moment it does.
        let started = std::time::Instant::now();
        let err = run_ok_timeout("sleep", &["5".to_string()], limit)
            .expect_err("a child still running at the deadline is a failure")
            .to_string();
        let waited = started.elapsed();

        assert!(
            err.contains("did not finish within"),
            "the error must say it was the deadline rather than the command: {err}"
        );
        assert!(
            waited < std::time::Duration::from_secs(2),
            "the call must return on the deadline, not on the child — waited {waited:?}"
        );
    }

    /// A child that exits inside the bound is unaffected, including one
    /// that fails: the deadline must not turn every error into a timeout.
    #[test]
    fn run_ok_timeout_is_transparent_to_a_child_that_finishes() {
        let limit = std::time::Duration::from_secs(30);
        let out = run_ok_timeout("echo", &["hello".to_string()], limit)
            .expect("a command that finishes in time succeeds as usual");
        assert_eq!(out.trim(), "hello", "and its stdout is returned intact");

        let err = run_ok_timeout("false", &[], limit)
            .expect_err("a non-zero exit is still an error")
            .to_string();
        assert!(
            !err.contains("did not finish within"),
            "and it is reported as the failure it is, not as a timeout: {err}"
        );
    }

    #[test]
    fn run_streaming_ok_on_success() {
        assert!(run_streaming("true", &[], Stdio::null()).is_ok());
    }

    #[test]
    fn run_streaming_errors_with_command_line_on_nonzero_exit() {
        let err = run_streaming(
            "sh",
            &["-c".to_string(), "exit 7".to_string()],
            Stdio::null(),
        )
        .expect_err("nonzero exit must be an Err");
        let msg = err.to_string();
        assert!(msg.contains("sh"), "message should name the program: {msg}");
        assert!(
            msg.contains("exit 7"),
            "message should include the full command line: {msg}"
        );
    }

    #[test]
    fn run_streaming_errors_when_program_missing() {
        let err = run_streaming(
            "pall8t-test-definitely-not-a-real-binary",
            &[],
            Stdio::null(),
        )
        .expect_err("a missing program must be an Err");
        assert!(
            err.to_string()
                .contains("pall8t-test-definitely-not-a-real-binary")
        );
    }

    #[test]
    fn run_streaming_stdin_parameter_reaches_the_child() {
        // We can't capture the child's streamed stdout to verify content
        // (that's the whole point of run_streaming), so use exit status as
        // a proxy: `read x` exits nonzero on immediate EOF and zero once it
        // actually reads a line — proving `stdin` is really threaded
        // through to the child rather than silently ignored, regardless of
        // what run_streaming's internals do with it.
        let closed = run_streaming(
            "sh",
            &["-c".to_string(), "read x".to_string()],
            Stdio::null(),
        )
        .expect_err("closed stdin must not satisfy `read`");
        assert!(
            closed.to_string().contains("read x"),
            "must fail via `sh`'s own nonzero exit (EOF), not a spawn error: {closed}"
        );

        let path = std::env::temp_dir().join(format!("pall8t-test-stdin-{}", std::process::id()));
        std::fs::write(&path, "hello\n").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let piped = run_streaming("sh", &["-c".to_string(), "read x".to_string()], file.into());
        let _ = std::fs::remove_file(&path);
        assert!(piped.is_ok(), "content on stdin must satisfy `read`");
    }
}
