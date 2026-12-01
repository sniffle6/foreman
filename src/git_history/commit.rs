//! The Git Changes window's writes (Add to VCS, Mark Resolved, Rollback,
//! Delete, Add to .gitignore, commit, push) and the commit panel pinned under
//! the tree (message box, Amend, Commit, Commit and Push…, and a one-click AI
//! draft of the message). Every write runs on a worker through `git::write`;
//! one at a time, so two never race for `index.lock`. A push takes no lock
//! and runs in its own slot beside them, cancellable. A write runs at the
//! Site it was started on, whatever the window shows by the time it lands.
use super::git::{self, GitError, Site};
use super::push::{self, Target};
use super::toolbar::{self, Glyph, Tool};
use crate::ai_oneshot::{self, LaunchError};
use crate::config::NamingProvider;
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

/// Diff sent to the AI; over this, only `--stat` goes.
const DIFF_CAP: usize = 32 * 1024;
const AI_TIMEOUT: Duration = Duration::from_secs(90);
const AI_MAX_OUTPUT: usize = 16 * 1024;
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// More checked paths than this and the AI draft reads the whole diff.
const DRAFT_PATHS: usize = 500;
/// On a Remote, also past this many bytes of checked paths as the script
/// carries them (each quoted, a space before it), before the base64 wrap:
/// `git diff` takes no pathspec on stdin, so they ride the ssh command
/// line, and this leaves room under its cap.
const REMOTE_DRAFT_BYTES: usize = 16 * 1024;
/// The same budget on a Windows Remote, whose line is capped at
/// `remote::WINDOWS_LINE_CAP` (its login shell, cmd, takes 8,191
/// characters), the script in it as base64 of UTF-16.
const WINDOWS_DRAFT_BYTES: usize = 1024;
/// The notice shows at most this many lines, then scrolls.
const NOTICE_LINES: f32 = 5.0;
/// The push slot's spinner text and its Cancel hint.
const PUSHING: &str = "Pushing…";
const CANCEL_PUSH: &str = "Stop the push; the commit stays and can be pushed again";
/// On a Remote the same control only ends the wait: killing the local ssh
/// leaves git there running (the spec's experiment 2), so it is not Cancel.
const STOP_WAITING: &str = "Stop waiting";
/// Why Commit and Push… is off while a push runs: the dialog would open,
/// then its push could not start beside the one in flight.
const PUSH_IN_FLIGHT: &str = "A push is still running: let it finish, or stop it, first";
const STOP_WAITING_HINT: &str =
    "Stop waiting for the push. Git on the Remote keeps going, so it may still land there";

/// Why each local-only write is off on a Remote. The menu says these, and
/// `run` refuses with them, so no route reaches this PC's files from there.
pub(super) const DELETE_LOCAL: &str =
    "Delete moves files to this PC's Recycle Bin: not on a Remote";
pub(super) const IGNORE_LOCAL: &str = "Edits .gitignore through this PC's files: not on a Remote";

const AI_RULES: &str = "You write Git commit messages. Reply with ONLY the commit \
message as plain text: a subject line of at most 72 characters, then optionally a \
blank line and a short body wrapped at 72 columns explaining why. Match the style \
of the recent commits shown (for example a `type(scope): subject` prefix). No code \
fences, no quotes around the message, no commentary before or after it.";

/// What a write does. Paths are as `git status` gave them: relative to the
/// window's directory.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Write {
    /// Add to VCS: `git add --intent-to-add`. Versioned, nothing staged.
    Track(Vec<String>),
    /// Mark Resolved: `git add`.
    Resolve(Vec<String>),
    /// Rollback: `untrack` (files new since HEAD) leave the index and become
    /// unversioned again, kept on disk; `restore` go back to HEAD, index and
    /// working copy both.
    Rollback {
        untrack: Vec<String>,
        restore: Vec<String>,
    },
    /// Delete: to the Recycle Bin.
    Delete(Vec<String>),
    /// Add to .gitignore: one anchored pattern per path.
    Ignore(Vec<String>),
    /// `git commit --only` of `paths` (their working-copy content); nothing
    /// else in the index goes in. `push`: open the push dialog after.
    /// `merge`: Git refuses a partial commit while merging, so `paths` are
    /// added and the whole index is committed.
    Commit {
        message: String,
        paths: Vec<String>,
        amend: bool,
        push: bool,
        merge: bool,
    },
    /// Push exactly where the push dialog showed.
    Push(Target),
}
impl Write {
    /// A write over no files does nothing; don't start it.
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Track(p) | Self::Resolve(p) | Self::Delete(p) | Self::Ignore(p) => p.is_empty(),
            Self::Rollback { untrack, restore } => untrack.is_empty() && restore.is_empty(),
            Self::Commit { .. } | Self::Push(_) => false,
        }
    }
    /// The spinner text while this holds the write slot, for the writes
    /// slow enough to show one. (The push slot has its own, `PUSHING`.)
    fn doing(&self) -> Option<&'static str> {
        match self {
            Self::Commit { push: true, .. } => Some("Committing, then push…"),
            Self::Commit { .. } => Some("Committing…"),
            _ => None,
        }
    }
}

/// A finished write, for the notice area (which shows `text`, in red when
/// `error`, and ignores the rest).
#[derive(Debug, PartialEq)]
pub(super) struct Report {
    pub(super) text: String,
    pub(super) error: bool,
    /// A commit landed: clear the message.
    pub(super) committed: bool,
    /// ... and it was Commit and Push…: open the push dialog.
    pub(super) push: bool,
}
impl Report {
    fn new(result: Result<String, String>) -> Self {
        let (text, error) = match result {
            Ok(text) => (text, false),
            Err(text) => (text, true),
        };
        Self {
            text,
            error,
            committed: false,
            push: false,
        }
    }
}

/// One git command of a write: `args` over `paths`.
#[derive(Debug, PartialEq)]
struct Step<'a> {
    args: Vec<&'a str>,
    paths: &'a [String],
}

fn step<'a>(args: &[&'a str], paths: &'a [String]) -> Step<'a> {
    Step {
        args: args.to_vec(),
        paths,
    }
}

/// The git commands Add to VCS, Mark Resolved, Rollback and Commit run, in
/// order; none for the other writes. The same on every Site.
fn steps(write: &Write) -> Vec<Step<'_>> {
    match write {
        Write::Track(paths) => vec![step(&["add", "--intent-to-add"], paths)],
        Write::Resolve(paths) => vec![step(&["add"], paths)],
        Write::Rollback { untrack, restore } => {
            let mut steps = Vec::new();
            // `reset` rather than `rm --cached`: it also works before the
            // first commit, and on intent-to-add entries.
            if !untrack.is_empty() {
                steps.push(step(&["reset", "-q"], untrack));
            }
            if !restore.is_empty() {
                let args = ["restore", "--source=HEAD", "--staged", "--worktree"];
                steps.push(step(&args, restore));
            }
            steps
        }
        Write::Commit {
            message,
            paths,
            amend,
            merge,
            ..
        } => {
            let mut steps = Vec::new();
            if *merge && !paths.is_empty() {
                steps.push(step(&["add"], paths));
            }
            let mut args = vec!["commit"];
            if *amend {
                args.push("--amend");
            }
            if !*merge {
                args.push("--only");
            }
            // An argument, not stdin: stdin is the path list. A message too
            // long for a Remote's command line is refused by the seam.
            args.extend(["-m", message.as_str()]);
            let paths: &[String] = if *merge { &[] } else { paths };
            steps.push(Step { args, paths });
            steps
        }
        Write::Delete(_) | Write::Ignore(_) | Write::Push(_) => Vec::new(),
    }
}

/// A step's whole argv: `--literal-pathspecs`, and its paths read
/// NUL-separated from stdin so a long list never hits a command-line limit
/// (a Remote's `ssh` line included). No paths: no pathspec.
fn argv<'a>(step: &Step<'a>) -> Vec<&'a str> {
    let mut all = vec!["--literal-pathspecs"];
    all.extend(&step.args);
    if !step.paths.is_empty() {
        all.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
    }
    all
}

fn over_paths(site: &Site, step: &Step) -> Result<String, GitError> {
    let stdin = (!step.paths.is_empty()).then(|| step.paths.join("\0"));
    git::write(site, &argv(step), stdin.as_deref(), None, None)
}

/// This PC's directory at a Local `site`. On a Remote, `why` the write
/// cannot run there: Delete and Add to .gitignore take a local path, and
/// only this hands them one.
fn this_pc<'a>(site: &'a Site, why: &str) -> Result<&'a Path, String> {
    match site {
        Site::Local(cwd) => Ok(cwd),
        Site::Remote { .. } => Err(why.to_owned()),
    }
}

/// Worker-only: run one write at `site`. `cancel` only reaches a push;
/// every other write runs to completion (see `git::write`).
pub(super) fn run(site: &Site, write: &Write, cancel: &Arc<AtomicBool>) -> Report {
    let what = match write {
        Write::Track(_) => "Cannot add to Git",
        Write::Resolve(_) => "Cannot mark resolved",
        Write::Rollback { .. } => "Rollback failed",
        Write::Commit { .. } => "Commit failed",
        Write::Delete(paths) => {
            return Report::new(this_pc(site, DELETE_LOCAL).and_then(|cwd| recycle(cwd, paths)));
        }
        Write::Ignore(paths) => {
            return Report::new(this_pc(site, IGNORE_LOCAL).and_then(|cwd| ignore(cwd, paths)));
        }
        Write::Push(target) => return Report::new(push::push(site, target, cancel)),
    };
    let mut out = String::new();
    for (ran, step) in steps(write).iter().enumerate() {
        out = match over_paths(site, step) {
            Ok(out) => out,
            Err(e) => return Report::new(Err(step_failure(what, write, ran, e))),
        };
    }
    let Write::Commit { push, .. } = write else {
        return Report::new(Ok(String::new()));
    };
    // "[main 1a2b3c4] subject"; hooks may print lines before it.
    let summary = out
        .lines()
        .find(|l| l.starts_with('['))
        .unwrap_or("Committed")
        .to_owned();
    Report {
        committed: true,
        push: *push,
        ..Report::new(Ok(summary))
    }
}

/// A write's notice when its step after `ran` finished ones failed. ssh can
/// fail after the Remote's git already ran, so its failure is never "it
/// failed". A Rollback whose untrack step ran says so: those files did
/// leave the index.
fn step_failure(what: &str, write: &Write, ran: usize, error: GitError) -> String {
    let ssh = matches!(error, GitError::Ssh(_));
    let mut text = if ssh {
        format!(
            "{what}: the connection to the Remote failed, and it may have run there \
             anyway. Refresh to check.\n{error}"
        )
    } else {
        failure(what, error)
    };
    if ran > 0 && matches!(write, Write::Rollback { .. }) {
        text.push_str(if ssh {
            "\nThe new files did leave the index (still on disk); the rest may not be rolled back."
        } else {
            "\nThe new files did leave the index (still on disk); the rest were not rolled back."
        });
    }
    text
}

pub(super) fn failure(what: &str, error: GitError) -> String {
    match error {
        GitError::Failed(text) if text.is_empty() => format!("{what}: Git exited with an error"),
        GitError::Failed(text) => format!("{what}:\n{text}"),
        other => format!("{what}: {other}"),
    }
}

/// A status path joined onto `cwd`, or `None` if it would leave it.
fn inside(cwd: &Path, path: &str) -> Option<PathBuf> {
    let relative = Path::new(path.trim_end_matches('/'));
    let normal = relative
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    (normal && !relative.as_os_str().is_empty()).then(|| cwd.join(relative))
}

/// Move `paths` to the Recycle Bin. On a drive without one, Windows deletes
/// them outright.
fn recycle(cwd: &Path, paths: &[String]) -> Result<String, String> {
    let mut full = Vec::new();
    for path in paths {
        let p = inside(cwd, path).ok_or_else(|| format!("Cannot delete {path}: invalid path"))?;
        full.push(p);
    }
    to_recycle_bin(&full).map(|()| String::new())
}

#[cfg(windows)]
fn to_recycle_bin(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };
    // Double-NUL-terminated list; the shell wants backslashes.
    let mut from: Vec<u16> = Vec::new();
    for path in paths {
        let path = path.to_string_lossy().replace('/', "\\");
        from.extend(std::ffi::OsStr::new(&path).encode_wide());
        from.push(0);
    }
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16,
        ..Default::default()
    };
    // SAFETY: `op` and the `from` buffer it points into outlive the call.
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        return Err(format!("Delete failed (shell error {code:#x})"));
    }
    if op.fAnyOperationsAborted != 0 {
        return Err("Delete was cancelled".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn to_recycle_bin(_paths: &[PathBuf]) -> Result<(), String> {
    Err("Deleting to the trash is only supported on Windows".into())
}

/// A `.gitignore` line matching exactly `path`: anchored with `/`, with
/// glob characters, a backslash, and trailing spaces escaped.
pub(super) fn ignore_pattern(path: &str) -> String {
    let mut out = String::from("/");
    let (body, dir) = match path.strip_suffix('/') {
        Some(body) => (body, "/"),
        None => (path, ""),
    };
    let keep = body.trim_end_matches(' ').len();
    for (i, c) in body.char_indices() {
        if matches!(c, '*' | '?' | '[' | '\\') || (c == ' ' && i >= keep) {
            out.push('\\');
        }
        out.push(c);
    }
    out.push_str(dir);
    out
}

/// Append a pattern per path to the `.gitignore` in `cwd`.
fn ignore(cwd: &Path, paths: &[String]) -> Result<String, String> {
    if let Some(bad) = paths.iter().find(|p| inside(cwd, p).is_none()) {
        return Err(format!("Cannot ignore {bad}: invalid path"));
    }
    let file = cwd.join(".gitignore");
    let mut text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("Cannot read .gitignore: {e}")),
    };
    // Keep the file's own line ending.
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push_str(eol);
    }
    for path in paths {
        text.push_str(&ignore_pattern(path));
        text.push_str(eol);
    }
    std::fs::write(&file, text).map_err(|e| format!("Cannot write .gitignore: {e}"))?;
    Ok(String::new())
}

/// The bytes of checked paths a draft's diff may name at `site`: no limit
/// on this PC (`None`), else the Remote's budget by its shell.
fn draft_room(site: &Site) -> Option<usize> {
    match site {
        Site::Local(_) => None,
        Site::Remote { .. } if git::on_windows(site) => Some(WINDOWS_DRAFT_BYTES),
        Site::Remote { .. } => Some(REMOTE_DRAFT_BYTES),
    }
}

/// The paths a draft's diff names, or `None` for the whole diff: too many
/// to name, or past `room` ([`draft_room`]), too long for a Remote's
/// command line.
fn named(room: Option<usize>, paths: Option<&[String]>) -> Option<&[String]> {
    // What each costs in the script, at most: quoted for a Posix Remote (a
    // `'` is four bytes there, two on a Windows one) and a separator.
    let bytes = |p: &[String]| {
        p.iter()
            .map(|p| crate::remote::sh_quote(p).len() + 1)
            .sum::<usize>()
    };
    paths.filter(|p| p.len() <= DRAFT_PATHS && room.is_none_or(|room| bytes(p) <= room))
}

/// One of a draft's diffs: against `base`, with `extra`, over `paths`.
fn diff_args<'a>(base: &[&'a str], extra: &[&'a str], paths: Option<&'a [String]>) -> Vec<&'a str> {
    let mut args = vec!["diff", "--no-color", "--no-ext-diff", "-M"];
    args.extend(base);
    args.extend(extra);
    if let Some(paths) = paths {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    args
}

/// Worker-only: the prompt for an AI draft, from the diff against HEAD of
/// `paths` (all changes when `None`), or its `--stat` when too large, and
/// recent subjects for style. Everything is read through git at `site`;
/// nothing here opens a working-tree file. On a Remote each read is its own
/// ssh (three or four), which the AI's own run dwarfs.
fn draft_prompt(
    site: &Site,
    paths: Option<&[String]>,
    cancel: &Arc<AtomicBool>,
) -> Result<String, String> {
    let read = |args: &[&str], cap| git::output(site, args, cancel, cap, READ_TIMEOUT);
    let paths = named(draft_room(site), paths);
    let born = read(&["rev-parse", "--verify", "-q", "HEAD"], 4096).is_ok();
    // Before the first commit there is no HEAD: staged adds, then
    // intent-to-add files (which only the index-to-worktree diff shows).
    let bases: &[&[&str]] = if born {
        &[&["HEAD"]]
    } else {
        &[&["--cached"], &[]]
    };
    let diff = |extra: &[&str], cap| -> Result<String, GitError> {
        let mut text = String::new();
        for base in bases {
            let args = diff_args(base, extra, paths);
            text.push_str(&String::from_utf8_lossy(&read(&args, cap)?));
            if text.len() > cap {
                return Err(GitError::TooLarge);
            }
        }
        Ok(text)
    };
    let diff = match diff(&[], DIFF_CAP) {
        Ok(text) => text,
        Err(GitError::TooLarge) => {
            let mut stat = diff(&["--stat=200"], 4 << 20)
                .map_err(|e| format!("Cannot read the changes: {e}"))?;
            truncate(&mut stat, DIFF_CAP);
            format!("(The full diff is too large; this is its summary.)\n{stat}")
        }
        Err(e) => return Err(format!("Cannot read the changes: {e}")),
    };
    if diff.trim().is_empty() {
        return Err("Nothing to commit".into());
    }
    // A repository with no commits yet has no log; that's fine.
    let log = read(&["log", "--oneline", "--no-color", "-10"], 64 * 1024)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    Ok(format!(
        "Recent commits, for style:\n<recent_commits>\n{log}</recent_commits>\n\n\
         Changes to describe:\n<diff>\n{diff}\n</diff>"
    ))
}

fn truncate(text: &mut String, cap: usize) {
    if text.len() > cap {
        let mut end = cap;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// The AI's reply as a commit message, or why it is unusable. Untrusted:
/// it must be plain text, not a fenced block or an empty shrug.
pub(super) fn clean_message(raw: &str) -> Result<String, String> {
    let text = raw.replace("\r\n", "\n");
    let text = text.trim();
    if text.is_empty() {
        return Err("The AI returned an empty message".into());
    }
    if text.contains("```") {
        return Err("The AI returned a code block instead of a message".into());
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err("The AI returned control characters".into());
    }
    Ok(text.to_owned())
}

fn draft(
    site: &Site,
    paths: Option<&[String]>,
    provider: NamingProvider,
    model: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<String, String> {
    let prompt = draft_prompt(site, paths, cancel)?;
    // The CLI runs on this PC, outside the repository, whatever the Site:
    // the diff is all it needs.
    let scratch = crate::config::config_dir()
        .ok_or("No settings directory")?
        .join("commit-message");
    std::fs::create_dir_all(&scratch).map_err(|_| "Cannot prepare the AI run".to_string())?;
    let program = ai_oneshot::program(provider);
    let raw = ai_oneshot::run(&ai_oneshot::Request {
        provider,
        model,
        system: Some(AI_RULES),
        prompt: &prompt,
        cwd: &scratch,
        timeout: AI_TIMEOUT,
        max_output: AI_MAX_OUTPUT,
    })
    .map_err(|e| match e {
        LaunchError::Unavailable => format!("{program} CLI is unavailable"),
        LaunchError::Failed(detail) => {
            ai_oneshot::failure_line(&format!("{program} could not write a message"), &detail)
        }
        LaunchError::Timeout => format!("{program} timed out"),
        LaunchError::TooLarge => format!("{program} replied with too much text"),
    })?;
    clean_message(&raw)
}

/// Worker-only: the last commit's message, for Amend.
fn last_message(site: &Site, cancel: &Arc<AtomicBool>) -> Result<String, String> {
    let bytes = git::output(
        site,
        &["log", "-1", "--format=%B"],
        cancel,
        64 * 1024,
        READ_TIMEOUT,
    )
    .map_err(|e| format!("Cannot read the last commit: {e}"))?;
    Ok(String::from_utf8_lossy(&bytes).trim_end().to_owned())
}

/// A worker's single reply; dropping it cancels (reads and the push) or
/// just stops listening (the other writes, which always run to completion).
pub(super) struct Job<T> {
    receiver: mpsc::Receiver<T>,
    cancel: Arc<AtomicBool>,
}
impl<T: Send + 'static> Job<T> {
    pub(super) fn start(
        ctx: &egui::Context,
        work: impl FnOnce(&Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Self {
        let (tx, receiver) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = work(&stop);
            if !stop.load(Ordering::Relaxed) {
                let _ = tx.send(result);
                ctx.request_repaint();
            }
        });
        Self { receiver, cancel }
    }
    /// `Some` once, when the worker replies (or dies).
    pub(super) fn poll(&self) -> Option<Option<T>> {
        match self.receiver.try_recv() {
            Ok(v) => Some(Some(v)),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(None),
        }
    }
}
impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// A write in flight and the spinner text it shows, fixed when it started.
struct Running {
    job: Job<Report>,
    doing: Option<&'static str>,
}

/// The push in flight, and whether it runs on a Remote, where stopping it
/// only stops the wait.
struct Pushing {
    job: Job<Report>,
    remote: bool,
}
impl Pushing {
    /// The stop control: its button, its menu entry and its hint.
    fn stop(&self) -> (&'static str, &'static str, &'static str) {
        if self.remote {
            (STOP_WAITING, "Stop waiting for the push", STOP_WAITING_HINT)
        } else {
            ("Cancel", "Cancel push", CANCEL_PUSH)
        }
    }
}

/// What the next commit takes, as the Changes window sees it.
#[derive(Default)]
pub(super) struct Scope {
    /// The checked Changes files, or all of them when none is checked; a
    /// rename brings both of its paths.
    pub(super) paths: Vec<String>,
    /// How many files that is.
    pub(super) files: usize,
    /// Some file is checked (otherwise Commit takes everything).
    pub(super) checked: bool,
    /// A merge has unresolved files: no commit until they're resolved.
    pub(super) conflicts: bool,
    /// A merge is in progress: Commit takes every change, checked or not.
    pub(super) merging: bool,
    /// No commit yet, so nothing to amend.
    pub(super) unborn: bool,
}

/// Why Commit and Push… is off, or `None` when it is on: what keeps Commit
/// off (`why`, when not `ready`), else a push already in flight. One push
/// at a time, on either Site; a Remote's can run for minutes.
fn push_off<'a>(ready: bool, pushing: bool, why: &'a str) -> Option<&'a str> {
    if !ready {
        Some(why)
    } else if pushing {
        Some(PUSH_IN_FLIGHT)
    } else {
        None
    }
}

/// What the Site allows the panel beyond what the scope does.
#[derive(Default)]
pub(super) struct Limits<'a> {
    /// Why Commit, Commit and Push… and Amend are all off here: a Remote
    /// whose working tree has not been read (or failed to read), so the
    /// window cannot show what a commit would take.
    pub(super) no_commit: Option<&'a str>,
    /// A warning over the message box that blocks nothing: a Remote whose
    /// git has no name or email.
    pub(super) warning: Option<&'a str>,
}

/// What the panel did this frame, for the Changes window to act on.
#[derive(Default)]
pub(super) struct Outcome {
    /// A write finished: re-read the status (unless the watch will).
    pub(super) wrote: bool,
    /// Commit and Push… committed: open the push dialog.
    pub(super) push: bool,
}

/// Dropping the panel (closing the Changes window) drops its jobs: a
/// commit or `add` runs on to completion unheard, while the push's job
/// flag kills the push and its process tree. Safe: a killed push leaves
/// nothing locked locally, and the remote's ref update is atomic.
pub(super) struct CommitPanel {
    pub(super) message: String,
    pub(super) amend: bool,
    /// The one write holding the index, if any.
    write: Option<Running>,
    /// The one push in flight, if any: takes no lock, so it runs beside a
    /// write. Dropping it cancels (kills) the push, or on a Remote its ssh.
    push: Option<Pushing>,
    ai: Option<Job<Result<String, String>>>,
    /// Amend was ticked over a blank message: the last one, loading.
    last: Option<Job<Result<String, String>>>,
    notice: Option<Report>,
}
impl CommitPanel {
    pub(super) fn new() -> Self {
        Self {
            message: String::new(),
            amend: false,
            write: None,
            push: None,
            ai: None,
            last: None,
            notice: None,
        }
    }
    /// A write holds the index: no other write, and no commit, until it lands.
    pub(super) fn busy(&self) -> bool {
        self.write.is_some()
    }
    /// A push is in flight: no second push until it lands or is cancelled.
    pub(super) fn pushing(&self) -> bool {
        self.push.is_some()
    }
    /// Start a write at `site` unless its slot is taken. Returns whether it
    /// started. It runs there to the end: the job owns its own Site.
    pub(super) fn start(&mut self, ctx: &egui::Context, site: &Site, write: Write) -> bool {
        let is_push = matches!(write, Write::Push(_));
        let taken = if is_push { self.pushing() } else { self.busy() };
        if taken || write.is_empty() {
            return false;
        }
        let remote = matches!(site, Site::Remote { .. });
        let site = site.clone();
        self.notice = None;
        let doing = write.doing();
        let job = Job::start(ctx, move |cancel| run(&site, &write, cancel));
        if is_push {
            self.push = Some(Pushing { job, remote });
        } else {
            self.write = Some(Running { job, doing });
        }
        true
    }
    /// Kill a running push. Its reply never arrives (the job is gone), so
    /// the notice is written here. Returns whether there was one to kill;
    /// then the status wants a re-read, since the remote may have taken
    /// the push before the kill landed. On a Remote the kill stops only the
    /// wait, and the notice says the push may still land.
    fn cancel_push(&mut self) -> bool {
        let Some(pushing) = self.push.take() else {
            return false;
        };
        self.notice = Some(Report::new(Ok(if pushing.remote {
            format!("Stopped waiting for the push. {}", push::MAY_LAND)
        } else {
            format!("Push cancelled. {}", push::RETRY)
        })));
        true
    }
    fn start_draft(&mut self, ctx: &egui::Context, site: Site, paths: Option<Vec<String>>) {
        let settings = crate::config::live(ctx);
        let (provider, model) = (settings.title_provider, settings.title_model.clone());
        self.notice = None;
        self.ai = Some(Job::start(ctx, move |cancel| {
            draft(&site, paths.as_deref(), provider, &model, cancel)
        }));
    }
    /// What the last write or draft said, if it is still up.
    #[cfg(test)]
    pub(super) fn notice(&self) -> Option<&Report> {
        self.notice.as_ref()
    }
    fn poll(&mut self) -> Outcome {
        let mut outcome = Outcome::default();
        let stopped = || Report::new(Err("Git worker stopped".into()));
        if let Some(reply) = self.write.as_ref().and_then(|w| w.job.poll()) {
            self.write = None;
            outcome.wrote = true;
            let report = reply.unwrap_or_else(stopped);
            if report.committed {
                self.message.clear();
                self.amend = false;
            }
            outcome.push = report.push;
            self.notice = (!report.text.is_empty()).then_some(report);
        }
        // A push moves refs/remotes: re-read, whether or not the watch
        // also noticed.
        if let Some(reply) = self.push.as_ref().and_then(|p| p.job.poll()) {
            self.push = None;
            outcome.wrote = true;
            self.notice = Some(reply.unwrap_or_else(stopped));
        }
        if let Some(reply) = self.ai.as_ref().and_then(Job::poll) {
            self.ai = None;
            match reply.unwrap_or_else(|| Err("AI worker stopped".into())) {
                Ok(message) => self.message = message,
                Err(text) => self.notice = Some(Report::new(Err(text))),
            }
        }
        if let Some(reply) = self.last.as_ref().and_then(Job::poll) {
            self.last = None;
            match reply.unwrap_or_else(|| Err("Git worker stopped".into())) {
                // Only into a box still blank: never over what was typed meanwhile.
                Ok(message) if self.amend && self.message.trim().is_empty() => {
                    self.message = message
                }
                Ok(_) => {}
                Err(text) => self.notice = Some(Report::new(Err(text))),
            }
        }
        outcome
    }

    /// Paint the panel bottom-up inside `rect`; returns the height it used
    /// (the tree takes the rest) and what happened. `site` is where a commit,
    /// a draft and Amend's read run; `None` (no directory) runs nothing.
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        site: Option<&Site>,
        scope: &Scope,
        base: egui::Id,
        limits: &Limits,
    ) -> (f32, Outcome) {
        let mut outcome = self.poll();
        let th = crate::theme::live(ui.ctx());
        let mut ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(base.with("commit"))
                .max_rect(rect)
                .layout(egui::Layout::bottom_up(egui::Align::Min)),
        );
        let mut commit = None;
        if let Some(notice) = &self.notice {
            let color = if notice.error { th.danger } else { th.dim };
            // A ScrollArea pins itself to the top of whatever space is
            // free, which in this bottom-up ui is the top of the window; the
            // rest of the panel would then land above it, off-screen, and
            // the tree would get no room. So measure the text and give the
            // area an exact rect at the bottom: at most five lines, scrolling.
            let font = egui::TextStyle::Body.resolve(ui.style());
            let width = ui.available_width();
            let galley = ui.fonts_mut(|f| f.layout(notice.text.clone(), font, color, width));
            let lines = ui.text_style_height(&egui::TextStyle::Body) * NOTICE_LINES;
            let height = galley.size().y.min(lines);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
            let mut area = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            egui::ScrollArea::vertical()
                .id_salt("notice")
                .show(&mut area, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&notice.text).color(color))
                            .wrap()
                            .selectable(true),
                    );
                });
        }
        let amend = self.amend && !scope.unborn && !scope.merging;
        let blank = self.message.trim().is_empty();
        let writing = self.write.is_some();
        let doing = self.write.as_ref().and_then(|w| w.doing);
        let pushing = self.push.is_some();
        // Cancel locally; on a Remote, Stop waiting.
        let stop = self.push.as_ref().map(Pushing::stop);
        // Amend with nothing picked rewrites just the message.
        let something = scope.files > 0 || amend;
        let ready = site.is_some()
            && limits.no_commit.is_none()
            && !scope.conflicts
            && something
            && !blank
            && !writing
            && self.ai.is_none();
        let what = match (scope.files, scope.checked) {
            (0, _) => "the message only".to_owned(),
            (1, true) => "the 1 checked file".to_owned(),
            (n, true) => format!("the {n} checked files"),
            (1, false) => "the 1 changed file".to_owned(),
            (n, false) => format!("all {n} changed files"),
        };
        let verb = if amend {
            "Amend the last commit with"
        } else {
            "Commit"
        };
        let commit_label = if amend { "Amend Commit" } else { "Commit" };
        let push_label = if amend {
            "Amend Commit and Push…"
        } else {
            "Commit and Push…"
        };
        let provider = crate::config::live(ui.ctx()).title_provider;
        let can_draft = site.is_some() && scope.files > 0 && !writing;
        let draft_hint = format!(
            "Draft a message from the diff of {what} with {} (Settings: session-title provider). Replaces the text below.",
            ai_oneshot::program(provider)
        );
        // The full row, or just Commit and a "⋯" menu when it won't fit.
        let compact = {
            let font = egui::TextStyle::Button.resolve(ui.style());
            let pad = ui.spacing().button_padding.x * 2.0;
            let gap = ui.spacing().item_spacing.x;
            let text = |t: &str| {
                ui.painter()
                    .layout_no_wrap(t.to_owned(), font.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            };
            let button = |t: &str| text(t) + pad + gap;
            let spinner = ui.spacing().interact_size.y + gap;
            let mut need = button(commit_label) + button(push_label);
            if let Some(doing) = doing {
                need += spinner + text(doing) + gap;
            }
            if let Some((label, _, _)) = stop {
                need += spinner + text(PUSHING) + gap + button(label);
            }
            need += if self.ai.is_some() {
                button("Cancel") + spinner + text("Writing message…")
            } else {
                button("AI message")
            };
            need > ui.available_width()
        };
        ui.horizontal(|ui| {
            let why = if let Some(no) = limits.no_commit {
                no
            } else if scope.conflicts {
                "Resolve the conflicts first"
            } else if !something {
                "Nothing to commit"
            } else if blank {
                "Write a commit message"
            } else {
                "Busy"
            };
            let hint = |r: egui::Response, ok: &str| {
                if ready {
                    r.on_hover_text(ok)
                } else {
                    r.on_disabled_hover_text(why)
                }
            };
            let ok_commit = format!("{verb} {what} (Ctrl+Enter)");
            let ok_push = format!("{verb} {what}, then review the push");
            let no_push = push_off(ready, pushing, why);
            let can_push = no_push.is_none();
            if hint(
                ui.add_enabled(ready, egui::Button::new(commit_label)),
                &ok_commit,
            )
            .clicked()
            {
                commit = Some(false);
            }
            if compact {
                if doing.is_some() || pushing || self.ai.is_some() {
                    ui.spinner();
                }
                let side = ui.spacing().interact_size.y;
                let more = toolbar::button(ui, Glyph::Dots, side, true, false, "More actions");
                let tool = |label: &str, hint: &str, enabled| Tool {
                    glyph: Glyph::Dots,
                    label: label.to_owned(),
                    hint: hint.to_owned(),
                    enabled,
                    on: false,
                    choices: vec![],
                };
                let ai = self.ai.is_some();
                let mut tools = vec![
                    tool(push_label, no_push.unwrap_or(&ok_push), can_push),
                    if ai {
                        tool("Cancel", "Stop writing the message", true)
                    } else {
                        tool("AI message", &draft_hint, can_draft)
                    },
                ];
                if let Some((_, entry, tip)) = stop {
                    tools.push(tool(entry, tip, true));
                }
                match toolbar::overflow(&more, &tools) {
                    Some(0) => commit = Some(true),
                    Some(1) if ai => self.ai = None,
                    Some(1) => {
                        if let Some(site) = site {
                            let paths = scope.checked.then(|| scope.paths.clone());
                            self.start_draft(ui.ctx(), site.clone(), paths);
                        }
                    }
                    Some(_) => outcome.wrote |= self.cancel_push(),
                    None => {}
                }
                return;
            }
            let push = ui.add_enabled(can_push, egui::Button::new(push_label));
            let push = match no_push {
                Some(no) => push.on_disabled_hover_text(no),
                None => push.on_hover_text(&ok_push),
            };
            if push.clicked() {
                commit = Some(true);
            }
            if let Some(doing) = doing {
                ui.spinner();
                ui.label(egui::RichText::new(doing).color(th.dim));
            }
            if let Some((label, _, tip)) = stop {
                ui.spinner();
                ui.label(egui::RichText::new(PUSHING).color(th.dim));
                if ui.button(label).on_hover_text(tip).clicked() {
                    outcome.wrote |= self.cancel_push();
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.ai.is_some() {
                    if ui.button("Cancel").clicked() {
                        self.ai = None;
                    }
                    ui.spinner();
                    ui.label(egui::RichText::new("Writing message…").color(th.dim));
                } else {
                    let r = ui
                        .add_enabled(can_draft, egui::Button::new("AI message"))
                        .on_hover_text(&draft_hint)
                        .on_disabled_hover_text("Nothing to commit");
                    if r.clicked()
                        && let Some(site) = site
                    {
                        let paths = scope.checked.then(|| scope.paths.clone());
                        self.start_draft(ui.ctx(), site.clone(), paths);
                    }
                }
            });
        });
        let id = base.with("commit-message");
        // Ctrl+Enter commits. Taken before the TextEdit runs, which would
        // otherwise see the Enter first.
        if ui.memory(|m| m.has_focus(id))
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter))
            && ready
        {
            commit = Some(false);
        }
        let height = ui.text_style_height(&egui::TextStyle::Monospace) * 4.0 + 8.0;
        ui.add_sized(
            [ui.available_width(), height],
            egui::TextEdit::multiline(&mut self.message)
                .id(id)
                .hint_text("Commit message")
                .font(egui::TextStyle::Monospace)
                .interactive(!writing),
        );
        ui.horizontal(|ui| {
            let r = ui
                .add_enabled(
                    limits.no_commit.is_none() && !scope.unborn && !scope.merging && !writing,
                    egui::Checkbox::new(&mut self.amend, "Amend"),
                )
                .on_hover_text("Rewrite the last commit instead of adding a new one")
                .on_disabled_hover_text(if let Some(no) = limits.no_commit {
                    no
                } else if scope.merging {
                    "Not while merging"
                } else {
                    "No commit to amend yet"
                });
            if r.changed()
                && self.amend
                && self.message.trim().is_empty()
                && let Some(site) = site
            {
                let site = site.clone();
                self.last = Some(Job::start(ui.ctx(), move |c| last_message(&site, c)));
            }
        });
        if let Some(warning) = limits.warning {
            ui.add(
                egui::Label::new(egui::RichText::new(warning).color(th.caret))
                    .wrap()
                    .selectable(true),
            );
        }
        if let (Some(push), Some(site)) = (commit, site)
            && limits.no_commit.is_none()
            && !(push && pushing)
        {
            let write = Write::Commit {
                message: self.message.clone(),
                paths: scope.paths.clone(),
                amend,
                push,
                merge: scope.merging,
            };
            self.start(ui.ctx(), site, write);
        }
        (ui.min_rect().height(), outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_history::tests::git;
    use crate::job::DeathWatch;
    use std::time::Instant;

    #[test]
    fn ai_output_must_be_plain_non_empty_text() {
        assert_eq!(
            clean_message("  feat(x): add y\r\n\r\nWhy.\r\n").unwrap(),
            "feat(x): add y\n\nWhy."
        );
        assert!(clean_message(" \n ").is_err());
        assert!(clean_message("```\nfeat: x\n```").is_err());
        assert!(clean_message("feat: x\u{1b}[31m").is_err());
    }

    fn ok(report: Report) {
        assert!(!report.error, "{report:?}");
    }
    fn never() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }
    /// `super::run` with a flag nobody sets.
    fn run(cwd: &Path, write: &Write) -> Report {
        super::run(&Site::Local(cwd.into()), write, &never())
    }

    fn repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Commit Test"],
            &["config", "user.email", "commit@example.test"],
            &["config", "commit.gpgsign", "false"],
        ] {
            git(repo.path(), args);
        }
        repo
    }

    fn commit(dir: &Path, message: &str, paths: &[&str], amend: bool) -> Report {
        run(
            dir,
            &Write::Commit {
                message: message.into(),
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                amend,
                push: false,
                merge: false,
            },
        )
    }
    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn commit_only_takes_the_given_paths_and_leaves_the_rest_of_the_index() {
        let repo = repo();
        let dir = repo.path();
        // Pathspec magic characters are literal file names.
        for f in ["[a].txt", "a.txt", "b.txt"] {
            std::fs::write(dir.join(f), "one\n").unwrap();
        }
        // Add to VCS before the first commit: tracked, nothing staged.
        ok(run(
            dir,
            &Write::Track(strings(&["[a].txt", "a.txt", "b.txt"])),
        ));
        assert_eq!(git(dir, &["ls-files"]), "[a].txt\na.txt\nb.txt");
        let report = commit(dir, "feat: first\n\nBody line.", &["[a].txt"], false);
        assert!(report.committed && !report.error, "{report:?}");
        assert!(report.text.starts_with("[main (root-commit)"), "{report:?}");
        assert_eq!(git(dir, &["show", "--name-only", "--format="]), "[a].txt");
        assert_eq!(
            git(dir, &["log", "-1", "--format=%B"]),
            "feat: first\n\nBody line."
        );
        // An agent staged b.txt; committing a.txt leaves b.txt staged as it was.
        git(dir, &["add", "b.txt"]);
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        ok(commit(dir, "feat: a", &["a.txt"], false));
        assert_eq!(git(dir, &["show", "--name-only", "--format="]), "a.txt");
        assert_eq!(git(dir, &["diff", "--cached", "--name-only"]), "b.txt");
        // The working copy is what's committed, staged or not.
        assert_eq!(git(dir, &["show", "HEAD:a.txt"]), "two");
        // Amend with no paths rewrites the message only.
        ok(commit(dir, "feat: a, amended", &[], true));
        assert_eq!(git(dir, &["log", "-1", "--format=%s"]), "feat: a, amended");
        assert_eq!(git(dir, &["rev-list", "--count", "HEAD"]), "2");
        assert_eq!(git(dir, &["diff", "--cached", "--name-only"]), "b.txt");
        // Nothing to commit: the failure carries Git's own words.
        let report = commit(dir, "x", &["a.txt"], false);
        assert!(report.error && !report.committed);
        assert!(report.text.starts_with("Commit failed:"), "{report:?}");
    }

    #[test]
    fn rollback_restores_versioned_files_and_untracks_new_ones() {
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        std::fs::write(dir.join("old.txt"), "old\n").unwrap();
        std::fs::write(dir.join("gone.txt"), "gone\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "base"]);
        std::fs::write(dir.join("a.txt"), "edited\n").unwrap();
        git(dir, &["add", "a.txt"]);
        std::fs::write(dir.join("a.txt"), "edited again\n").unwrap();
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        git(dir, &["mv", "old.txt", "new.txt"]);
        std::fs::write(dir.join("n.txt"), "new\n").unwrap();
        ok(run(dir, &Write::Track(strings(&["n.txt"]))));
        ok(run(
            dir,
            &Write::Rollback {
                untrack: strings(&["n.txt", "new.txt"]),
                restore: strings(&["a.txt", "gone.txt", "old.txt"]),
            },
        ));
        // Back to HEAD; new files kept on disk, unversioned.
        assert_eq!(
            git(dir, &["status", "--porcelain", "--untracked-files=all"]),
            "?? n.txt\n?? new.txt"
        );
        // Trimmed: core.autocrlf may check it out with CRLF.
        let a = std::fs::read_to_string(dir.join("a.txt")).unwrap();
        assert_eq!(a.trim_end(), "a");
        assert!(dir.join("gone.txt").exists());
    }

    #[test]
    fn a_merge_commits_the_resolved_index_not_a_partial_commit() {
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("f.txt"), "base\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-m", "base"]);
        git(dir, &["checkout", "-q", "-b", "other"]);
        std::fs::write(dir.join("f.txt"), "other\n").unwrap();
        git(dir, &["commit", "-qam", "other"]);
        git(dir, &["checkout", "-q", "main"]);
        std::fs::write(dir.join("f.txt"), "main\n").unwrap();
        git(dir, &["commit", "-qam", "main"]);
        let merge = std::process::Command::new("git")
            .current_dir(dir)
            .args(["merge", "other"])
            .output()
            .unwrap();
        assert!(!merge.status.success(), "the merge must conflict");
        std::fs::write(dir.join("f.txt"), "resolved\n").unwrap();
        ok(run(dir, &Write::Resolve(strings(&["f.txt"]))));
        // Git refuses `commit --only <paths>` mid-merge.
        let partial = commit(dir, "merge", &["f.txt"], false);
        assert!(
            partial.error && partial.text.contains("partial commit"),
            "{partial:?}"
        );
        let report = run(
            dir,
            &Write::Commit {
                message: "Merge other".into(),
                paths: strings(&["f.txt"]),
                amend: false,
                push: false,
                merge: true,
            },
        );
        assert!(report.committed && !report.error, "{report:?}");
        let parents = git(dir, &["rev-list", "--parents", "-1", "HEAD"]);
        assert_eq!(parents.split(' ').count(), 3, "a merge commit");
        assert_eq!(git(dir, &["show", "HEAD:f.txt"]), "resolved");
    }

    #[test]
    fn ignore_appends_escaped_anchored_patterns() {
        assert_eq!(ignore_pattern("a/b.txt"), "/a/b.txt");
        assert_eq!(ignore_pattern("x[1]*?.log"), "/x\\[1]\\*\\?.log");
        assert_eq!(ignore_pattern("nested/"), "/nested/");
        assert_eq!(ignore_pattern("trail "), "/trail\\ ");
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join(".gitignore"), "target").unwrap();
        for f in ["x[1].log", "keep.txt"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        ok(run(dir, &Write::Ignore(strings(&["x[1].log"]))));
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "target\n/x\\[1].log\n"
        );
        assert_eq!(
            git(dir, &["status", "--porcelain", "--untracked-files=all"]),
            "?? .gitignore\n?? keep.txt"
        );
        assert!(run(dir, &Write::Ignore(strings(&["../out"]))).error);
        assert!(run(dir, &Write::Delete(strings(&["../out"]))).error);
    }

    #[test]
    fn a_failing_hook_reports_its_output_and_keeps_the_index() {
        let repo = repo();
        let dir = repo.path();
        let hook = dir.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\necho 'lint says no' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        git(dir, &["add", "a.txt"]);
        let report = commit(dir, "x", &["a.txt"], false);
        assert!(report.error && !report.committed);
        assert!(report.text.contains("lint says no"), "{report:?}");
        assert_eq!(git(dir, &["diff", "--cached", "--name-only"]), "a.txt");
        assert!(!dir.join(".git/index.lock").exists());
    }

    #[test]
    fn push_publishes_a_new_branch_then_reports_a_rejection() {
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        let url = remote.path().to_string_lossy().into_owned();
        let commit_and_push = |dir: &Path, file: &str| {
            std::fs::write(dir.join(file), file).unwrap();
            ok(run(dir, &Write::Track(vec![file.into()])));
            let report = run(
                dir,
                &Write::Commit {
                    message: format!("add {file}"),
                    paths: vec![file.into()],
                    amend: false,
                    push: true,
                    merge: false,
                },
            );
            assert!(report.committed && report.push, "{report:?}");
            let never = Arc::new(AtomicBool::new(false));
            run(
                dir,
                &Write::Push(push::target(&Site::Local(dir.into()), &never).unwrap()),
            )
        };
        let one = repo();
        git(one.path(), &["remote", "add", "origin", &url]);
        // No upstream: publishes to origin/main and tracks it.
        let pushed = commit_and_push(one.path(), "one.txt");
        assert_eq!(pushed.text, "Pushed main → origin/main");
        ok(pushed);
        assert_eq!(
            git(one.path(), &["rev-parse", "--abbrev-ref", "@{u}"]),
            "origin/main"
        );
        let two = repo();
        git(two.path(), &["remote", "add", "origin", &url]);
        let rejected = commit_and_push(two.path(), "two.txt");
        assert!(rejected.error);
        assert!(rejected.text.starts_with("Push REJECTED"), "{rejected:?}");
        // The local commit still landed.
        assert_eq!(
            git(two.path(), &["log", "-1", "--format=%s"]),
            "add two.txt"
        );
    }

    /// A repository whose push hangs for good: `core.sshCommand` is a
    /// PowerShell sleeper, and the remote's ssh-style URL makes `git push`
    /// run it. Before sleeping it records its process chain up to the
    /// outermost `git.exe` (leaf first, `pid=name` each) in `chain`, so a
    /// test can watch every process the push spawned.
    struct HangingPush {
        repo: tempfile::TempDir,
        chain: PathBuf,
    }
    fn hanging_push() -> HangingPush {
        let repo = repo();
        let dir = repo.path();
        git(dir, &["commit", "--allow-empty", "-m", "one"]);
        git(dir, &["remote", "add", "origin", "nowhere:repo"]);
        let script = dir.join("sleeper.ps1");
        let chain = dir.join("chain.txt");
        // Git for Windows' `git.exe` on PATH is a wrapper that runs the real
        // one as a child: walk past a git.exe whose parent is one too.
        let body = format!(
            "$all = @{{}}\n\
             Get-CimInstance Win32_Process | ForEach-Object {{ $all[[int]$_.ProcessId] = $_ }}\n\
             $p = [int]$PID; $chain = @()\n\
             for ($i = 0; $i -lt 8 -and $all.ContainsKey($p); $i++) {{\n\
               $proc = $all[$p]; $chain += \"$p=$($proc.Name)\"\n\
               $parent = $all[[int]$proc.ParentProcessId]\n\
               if ($proc.Name -eq 'git.exe' -and $parent.Name -ne 'git.exe') {{ break }}\n\
               $p = [int]$proc.ParentProcessId\n\
             }}\n\
             Set-Content -LiteralPath '{}' -Value ($chain -join ',')\n\
             Start-Sleep 600\n",
            chain.display()
        );
        std::fs::write(&script, body).unwrap();
        // Through `sh -c` (the spaces see to that): forward slashes and quotes.
        let ssh = format!(
            "powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
            script.display().to_string().replace('\\', "/")
        );
        git(dir, &["config", "core.sshCommand", &ssh]);
        HangingPush { repo, chain }
    }
    /// The sleeper's tree once it has reported it within `patience`, with a
    /// watch on each process opened while it is alive (so pid reuse can't
    /// fool the test).
    fn watch_tree(chain: &Path, patience: Duration) -> Vec<(String, DeathWatch)> {
        let deadline = Instant::now() + patience;
        let tree = loop {
            let parsed: Option<Vec<(u32, String)>> =
                std::fs::read_to_string(chain).ok().and_then(|text| {
                    text.trim()
                        .split(',')
                        .map(|e| {
                            let (pid, name) = e.split_once('=')?;
                            Some((pid.parse().ok()?, name.to_owned()))
                        })
                        .collect()
                });
            if let Some(tree) = parsed
                && tree.last().is_some_and(|(_, name)| name == "git.exe")
            {
                break tree;
            }
            assert!(
                Instant::now() < deadline,
                "the sleeper never reported its tree within {patience:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(tree.len() >= 2, "{tree:?}");
        tree.into_iter()
            .map(|(pid, name)| {
                let watch = DeathWatch::open(pid).unwrap_or_else(|| panic!("cannot watch {name}"));
                (format!("{name} ({pid})"), watch)
            })
            .collect()
    }
    fn assert_all_dead(tree: &[(String, DeathWatch)]) {
        for (who, watch) in tree {
            assert!(watch.dead_within_ms(5000), "{who} survived");
        }
    }

    #[test]
    fn a_cancelled_push_takes_its_whole_process_tree_with_it() {
        let hang = hanging_push();
        let dir = hang.repo.path().to_path_buf();
        let target = push::target(&Site::Local(dir.clone()), &never()).unwrap();
        let cancel = never();
        let flag = cancel.clone();
        let worker =
            std::thread::spawn(move || super::run(&Site::Local(dir), &Write::Push(target), &flag));
        let tree = watch_tree(&hang.chain, crate::git_history::BACKGROUND_DEADLINE);
        assert!(
            !tree[0].1.dead_within_ms(200),
            "the sleeper died on its own"
        );
        assert!(
            !worker.is_finished(),
            "the push returned without being cancelled"
        );
        cancel.store(true, Ordering::Relaxed);
        let report = worker.join().unwrap();
        assert!(
            report.error && report.text.starts_with("Push cancelled"),
            "{report:?}"
        );
        assert!(report.text.contains("already landed"), "{report:?}");
        assert_all_dead(&tree);
    }

    #[test]
    fn a_timed_out_push_takes_its_whole_process_tree_with_it() {
        let hang = hanging_push();
        let dir = hang.repo.path().to_path_buf();
        // The sleeper must report its tree before this fires. It takes about
        // a second idle; 8 s lost that race with the CPU pinned, so leave
        // ~20x room. The test waits out the whole timeout, in parallel, and
        // waits for the tree only that long: a later report would come from
        // a tree the timeout already killed.
        let timeout = Duration::from_secs(30);
        let worker = std::thread::spawn(move || {
            git::write(
                &git::Site::Local(dir),
                &["push", "origin", "refs/heads/main:refs/heads/main"],
                None,
                None,
                Some(timeout),
            )
        });
        let tree = watch_tree(&hang.chain, timeout);
        assert!(
            !worker.is_finished(),
            "the push returned before its timeout"
        );
        assert_eq!(worker.join().unwrap(), Err(GitError::TimedOut));
        assert_all_dead(&tree);
    }

    #[test]
    fn the_panel_commits_beside_a_running_push_and_refuses_a_second_push() {
        let hang = hanging_push();
        let dir = hang.repo.path();
        let ctx = egui::Context::default();
        let target = push::target(&Site::Local(dir.into()), &never()).unwrap();
        let mut panel = CommitPanel::new();
        let site = Site::Local(dir.into());
        assert!(panel.start(&ctx, &site, Write::Push(target.clone())));
        assert!(panel.pushing() && !panel.busy());
        assert!(
            !panel.start(&ctx, &site, Write::Push(target)),
            "one push at a time"
        );
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        git(dir, &["add", "-N", "a.txt"]);
        let commit = Write::Commit {
            message: "feat: a".into(),
            paths: strings(&["a.txt"]),
            amend: false,
            push: false,
            merge: false,
        };
        assert!(
            panel.start(&ctx, &site, commit),
            "a commit runs beside the push"
        );
        assert!(panel.busy() && panel.pushing());
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        let mut outcome = Outcome::default();
        while panel.busy() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            outcome = panel.poll();
        }
        assert!(!panel.busy() && outcome.wrote, "the commit did not land");
        assert_eq!(git(dir, &["log", "-1", "--format=%s"]), "feat: a");
        assert!(panel.pushing(), "the push is still in flight");
        // Closing the Changes window drops the panel: the push dies with it.
        let tree = watch_tree(&hang.chain, crate::git_history::BACKGROUND_DEADLINE);
        drop(panel);
        assert_all_dead(&tree);
    }

    /// One frame of the panel in a 400x600 window; the height it used.
    fn show_once(ctx: &egui::Context, panel: &mut CommitPanel) -> f32 {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 600.0));
        let mut used = 0.0;
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ui| {
                let scope = Scope::default();
                let base = egui::Id::new("commit-test");
                used = panel
                    .show(ui, rect, None, &scope, base, &Limits::default())
                    .0;
            },
        );
        used
    }

    /// A notice is a few lines at the bottom of the panel, not a scroll
    /// area pinned to the top of the window with the panel pushed off
    /// above it and no room left for the tree (seen after every commit).
    #[test]
    fn a_notice_adds_a_few_lines_to_the_panel_not_the_whole_window() {
        let ctx = egui::Context::default();
        let mut panel = CommitPanel::new();
        show_once(&ctx, &mut panel);
        let plain = show_once(&ctx, &mut panel);
        assert!(plain > 0.0 && plain < 300.0, "{plain}");
        let mut line = 0.0;
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            line = ui.text_style_height(&egui::TextStyle::Body);
        });
        panel.notice = Some(Report::new(Ok("[main 1a2b3c4] subject".into())));
        show_once(&ctx, &mut panel);
        let short = show_once(&ctx, &mut panel);
        assert!(
            short > plain && short < plain + line * 2.5,
            "one line: {plain} -> {short}"
        );
        panel.notice = Some(Report::new(Err("line\n".repeat(40))));
        show_once(&ctx, &mut panel);
        let long = show_once(&ctx, &mut panel);
        assert!(
            long > short && long < plain + line * (NOTICE_LINES + 1.5),
            "capped: {plain} -> {long}"
        );
    }

    #[test]
    fn draft_prompt_carries_the_diff_against_head_or_its_stat() {
        let repo = repo();
        let dir = repo.path();
        let never = Arc::new(AtomicBool::new(false));
        assert_eq!(
            draft_prompt(&Site::Local(dir.into()), None, &never),
            Err("Nothing to commit".into())
        );
        // No HEAD yet: an Add to VCS file (intent-to-add) is in the draft.
        std::fs::write(dir.join("small.txt"), "hello\n").unwrap();
        git(dir, &["add", "-N", "small.txt"]);
        let prompt = draft_prompt(&Site::Local(dir.into()), None, &never).unwrap();
        assert!(prompt.contains("+hello"), "{prompt}");
        git(dir, &["add", "small.txt"]);
        git(dir, &["commit", "-m", "style: sample subject"]);
        // Unstaged edits count; the checked paths narrow it.
        std::fs::write(dir.join("small.txt"), "changed\n").unwrap();
        std::fs::write(dir.join("other.txt"), "x\n").unwrap();
        git(dir, &["add", "-N", "other.txt"]);
        let prompt = draft_prompt(
            &Site::Local(dir.into()),
            Some(&["small.txt".into()]),
            &never,
        )
        .unwrap();
        assert!(
            prompt.contains("+changed") && !prompt.contains("other.txt"),
            "{prompt}"
        );
        std::fs::write(dir.join("big.txt"), "line\n".repeat(20_000)).unwrap();
        git(dir, &["add", "big.txt"]);
        let prompt = draft_prompt(&Site::Local(dir.into()), None, &never).unwrap();
        assert!(prompt.contains("style: sample subject"));
        assert!(prompt.contains("too large"));
        assert!(prompt.contains("big.txt"));
        assert!(prompt.len() < DIFF_CAP + 1024);
    }

    // -----------------------------------------------------------------------
    // The writes on a Remote
    // -----------------------------------------------------------------------

    fn on_box() -> Site {
        Site::Remote {
            remote: "box".into(),
            dir: "~/app".into(),
        }
    }

    /// The Remote scripts and stdin `write` sends, one per git command.
    fn remote_steps(dir: &str, write: &Write) -> Vec<(String, String)> {
        steps(write)
            .iter()
            .map(|s| (git::write_script(dir, &argv(s)), s.paths.join("\0")))
            .collect()
    }

    /// Every argument shape Add to VCS, Mark Resolved, Rollback and Commit
    /// send to a Remote, as the exact script and stdin: paths only ever on
    /// stdin, NUL-separated with no trailing NUL, and the message as one
    /// quoted `-m` argument whatever it holds.
    #[test]
    fn every_write_shape_reaches_a_remote_as_its_exact_script() {
        const HEAD: &str = "cd -- \"$HOME\"/'my app' || exit 1\nexport GIT_TERMINAL_PROMPT=0\n";
        const LIST: &str = " '--pathspec-from-file=-' '--pathspec-file-nul'";
        let script = |git: &str| format!("{HEAD}exec git --no-pager '--literal-pathspecs' {git}\n");
        let odd = strings(&["-dash file.txt", "dir with space/a\"b'c.txt", "é [x].rs"]);
        let commit = |message: &str, paths: &[&str], amend, merge| Write::Commit {
            message: message.into(),
            paths: strings(paths),
            amend,
            push: false,
            merge,
        };
        let multi = "fix(x): it's \"done\"\n\nBody $HOME `id` $(id) \\ é\n\t# kept\n-- \n";
        let cases: Vec<(Write, Vec<(String, &str)>)> = vec![
            (
                Write::Track(odd.clone()),
                vec![(
                    script(&format!("'add' '--intent-to-add'{LIST}")),
                    "-dash file.txt\0dir with space/a\"b'c.txt\0é [x].rs",
                )],
            ),
            (
                Write::Resolve(strings(&["clash.rs"])),
                vec![(script(&format!("'add'{LIST}")), "clash.rs")],
            ),
            (
                Write::Rollback {
                    untrack: strings(&["fresh.rs", "new.rs"]),
                    restore: strings(&["a.rs", "old.rs"]),
                },
                vec![
                    (script(&format!("'reset' '-q'{LIST}")), "fresh.rs\0new.rs"),
                    (
                        script(&format!(
                            "'restore' '--source=HEAD' '--staged' '--worktree'{LIST}"
                        )),
                        "a.rs\0old.rs",
                    ),
                ],
            ),
            (
                Write::Rollback {
                    untrack: vec![],
                    restore: strings(&["a.rs"]),
                },
                vec![(
                    script(&format!(
                        "'restore' '--source=HEAD' '--staged' '--worktree'{LIST}"
                    )),
                    "a.rs",
                )],
            ),
            (
                commit(multi, &["a.rs", "-dash file.txt"], false, false),
                vec![(
                    script(&format!(
                        "'commit' '--only' '-m' 'fix(x): it'\\''s \"done\"\n\nBody $HOME `id` $(id) \\ é\n\t# kept\n-- \n'{LIST}"
                    )),
                    "a.rs\0-dash file.txt",
                )],
            ),
            (
                commit("-x: a leading dash", &["a.rs"], true, false),
                vec![(
                    script(&format!(
                        "'commit' '--amend' '--only' '-m' '-x: a leading dash'{LIST}"
                    )),
                    "a.rs",
                )],
            ),
            // Amend with nothing picked: the message alone, no pathspec.
            (
                commit("reworded", &[], true, false),
                vec![(script("'commit' '--amend' '--only' '-m' 'reworded'"), "")],
            ),
            // While merging the paths are added, then the whole index goes.
            (
                commit("Merge branch 'x'", &["clash.rs"], false, true),
                vec![
                    (script(&format!("'add'{LIST}")), "clash.rs"),
                    (script("'commit' '-m' 'Merge branch '\\''x'\\'''"), ""),
                ],
            ),
        ];
        for (write, want) in cases {
            let got = remote_steps("~/my app", &write);
            let want: Vec<(String, String)> =
                want.into_iter().map(|(s, i)| (s, i.to_owned())).collect();
            assert_eq!(got, want, "{write:?}");
        }
        // The local-only writes have no git steps to send anywhere.
        assert!(steps(&Write::Delete(odd.clone())).is_empty());
        assert!(steps(&Write::Ignore(odd)).is_empty());
    }

    /// The scripts the writes send, run by a real `sh` with real git in a
    /// directory with a space and a quote under `$HOME`, paths on stdin:
    /// Add to VCS then a partial commit with a multi-line, leading-dash
    /// message. The commit holds just the paths sent, and its message is
    /// byte for byte what local git stores for the same message. Only ssh
    /// is missing. Skips when `sh` is not on PATH.
    #[test]
    fn a_real_sh_runs_the_remote_writes_like_local_git() {
        let have_sh = std::process::Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !have_sh {
            eprintln!("skipped: no sh");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("it's my app");
        std::fs::create_dir(&dir).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Commit Test"],
            &["config", "user.email", "commit@example.test"],
            &["config", "commit.gpgsign", "false"],
        ] {
            git(&dir, args);
        }
        let names = [
            "-dash file.txt",
            "with space.txt",
            "ünï [code].txt",
            "left.txt",
        ];
        for f in names {
            std::fs::write(dir.join(f), "one\n").unwrap();
        }
        let home_var = home.path().to_string_lossy().replace('\\', "/");
        let send = |write: &Write| {
            for (script, stdin) in remote_steps("~/it's my app", write) {
                let mut child = std::process::Command::new("sh")
                    .args(["-c", &crate::remote::posix_line(&script)])
                    .env("HOME", &home_var)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                use std::io::Write as _;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(stdin.as_bytes())
                    .unwrap();
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success(), "{script}\n{out:?}");
            }
        };
        send(&Write::Track(strings(&names[..3])));
        assert_eq!(
            git(&dir, &["ls-files", "-z"])
                .split('\0')
                .filter(|p| !p.is_empty())
                .count(),
            3
        );
        let message = "-x: it's \"done\"\n\nBody $HOME `id` $(id) \\ é 🦀\n\t# kept\n-- \n";
        let write = Write::Commit {
            message: message.into(),
            paths: strings(&names[..2]),
            amend: false,
            push: false,
            merge: false,
        };
        send(&write);
        let committed = git(&dir, &["show", "--name-only", "--format=", "-z"]);
        let mut committed: Vec<&str> = committed.split('\0').filter(|p| !p.is_empty()).collect();
        committed.sort();
        assert_eq!(committed, ["-dash file.txt", "with space.txt"]);
        // Still intent-to-add, not committed; and never added at all.
        assert!(git(&dir, &["status", "--porcelain"]).contains("?? left.txt"));
        // The same message committed by local git, through `run`.
        let twin = repo();
        std::fs::write(twin.path().join("a.txt"), "one\n").unwrap();
        ok(run(twin.path(), &Write::Track(strings(&["a.txt"]))));
        ok(commit(twin.path(), message, &["a.txt"], false));
        let stored = |d: &Path| git(d, &["log", "-1", "--format=%B"]);
        assert_eq!(stored(&dir), stored(twin.path()));
    }

    /// On a Remote, Delete and Add to .gitignore refuse with their reason
    /// before anything runs: they take this PC's path only from a Local
    /// Site. The git writes and the push go to the seam instead, which under
    /// test refuses the network.
    #[test]
    fn on_a_remote_the_local_only_writes_refuse_and_the_rest_go_there() {
        let site = on_box();
        let paths = strings(&["notes.txt"]);
        for (write, why) in [
            (Write::Delete(paths.clone()), DELETE_LOCAL),
            (Write::Ignore(paths.clone()), IGNORE_LOCAL),
        ] {
            let report = super::run(&site, &write, &never());
            assert_eq!((report.text.as_str(), report.error), (why, true));
        }
        for write in [
            Write::Track(paths.clone()),
            Write::Resolve(paths.clone()),
            Write::Rollback {
                untrack: vec![],
                restore: paths.clone(),
            },
        ] {
            let report = super::run(&site, &write, &never());
            assert!(report.error, "{report:?}");
            assert!(
                report.text.ends_with(crate::remote_probe::UNDER_TEST),
                "{report:?}"
            );
        }
        let report = commit_on(&site, "m", &["notes.txt"]);
        assert!(report.error && !report.committed, "{report:?}");
        assert!(report.text.starts_with("Commit failed: "), "{report:?}");
        let repo = repo();
        git(repo.path(), &["remote", "add", "origin", "nowhere:repo"]);
        let target = push::target(&Site::Local(repo.path().into()), &never()).unwrap();
        let report = super::run(&site, &Write::Push(target), &never());
        assert!(report.error, "{report:?}");
        assert!(report.text.starts_with("Push failed: "), "{report:?}");
        assert!(
            report.text.ends_with(crate::remote_probe::UNDER_TEST),
            "{report:?}"
        );
        // The AI draft reads through the seam too, never this PC's files.
        let drafted = draft_prompt(&site, Some(&paths), &never());
        assert!(
            drafted
                .as_ref()
                .is_err_and(|e| e.ends_with(crate::remote_probe::UNDER_TEST)),
            "{drafted:?}"
        );
    }

    fn commit_on(site: &Site, message: &str, paths: &[&str]) -> Report {
        super::run(
            site,
            &Write::Commit {
                message: message.into(),
                paths: strings(paths),
                amend: false,
                push: false,
                merge: false,
            },
            &never(),
        )
    }

    /// A draft names its checked paths on the diff's command line. On a
    /// Remote that line has a cap, so past `REMOTE_DRAFT_BYTES` the draft
    /// reads the whole diff, as it does past `DRAFT_PATHS`; and the most it
    /// names still fits, with a long target and directory.
    #[test]
    fn a_remote_draft_names_its_paths_only_while_they_fit() {
        use crate::remote::RemoteShell::{Posix, Pwsh, WindowsPowerShell};
        let posix = Some(REMOTE_DRAFT_BYTES);
        let few = strings(&["a.rs", "b.rs"]);
        assert_eq!(named(posix, Some(&few)), Some(&few[..]));
        assert_eq!(named(posix, None), None);
        let many: Vec<String> = (0..DRAFT_PATHS + 1).map(|i| format!("{i}.rs")).collect();
        assert_eq!(named(None, Some(&many)), None);
        // Paths of 100 bytes, as many as the budget takes, then one more.
        let path = |i: usize| format!("{i:0>100}");
        let fit = REMOTE_DRAFT_BYTES / 103;
        let most: Vec<String> = (0..fit).map(path).collect();
        let over: Vec<String> = (0..=fit).map(path).collect();
        assert!(fit < DRAFT_PATHS);
        assert_eq!(named(posix, Some(&most)), Some(&most[..]));
        assert_eq!(named(posix, Some(&over)), None);
        assert_eq!(named(None, Some(&over)), Some(&over[..]));
        // The longest diff a draft sends, at the budget, still goes.
        let target = format!("{}@{}", "u".repeat(32), "h".repeat(223));
        let dir = format!("~/{}", "d".repeat(1024));
        for base in [&["HEAD"][..], &["--cached"], &[]] {
            let args = diff_args(base, &["--stat=200"], Some(&most));
            assert!(git::sendable(Posix, &target, &dir, &args), "{base:?}");
        }
        // Quote-heavy names cost four bytes a quote once quoted: as many as
        // a raw count would take are past the budget, and the most the
        // budget does take still go.
        let quotes = |n: usize| -> Vec<String> {
            (0..n).map(|i| format!("{i}{}", "'".repeat(100))).collect()
        };
        let raw_fit = REMOTE_DRAFT_BYTES / 106;
        assert_eq!(named(posix, Some(&quotes(raw_fit))), None);
        assert!(!git::sendable(
            Posix,
            &target,
            &dir,
            &diff_args(&["HEAD"], &["--stat=200"], Some(&quotes(raw_fit)))
        ));
        let most = (1..raw_fit)
            .rev()
            .map(quotes)
            .find(|q| named(posix, Some(q)).is_some())
            .unwrap();
        for base in [&["HEAD"][..], &["--cached"], &[]] {
            let args = diff_args(base, &["--stat=200"], Some(&most));
            assert!(git::sendable(Posix, &target, &dir, &args), "{base:?}");
        }
        // A Windows Remote's line is far shorter (its login shell caps it),
        // so its budget is too: the most it names still goes, in a long
        // directory, and what a Posix Remote takes would not.
        let windows = Some(WINDOWS_DRAFT_BYTES);
        let fit = WINDOWS_DRAFT_BYTES / 103;
        let most: Vec<String> = (0..fit).map(path).collect();
        let over: Vec<String> = (0..=fit).map(path).collect();
        assert_eq!(named(windows, Some(&most)), Some(&most[..]));
        assert_eq!(named(windows, Some(&over)), None);
        let dir = format!(r"C:\{}", "d".repeat(260));
        let quoted = (1..WINDOWS_DRAFT_BYTES / 106)
            .rev()
            .map(quotes)
            .find(|q| named(windows, Some(q)).is_some())
            .unwrap();
        let posix_most: Vec<String> = (0..REMOTE_DRAFT_BYTES / 103).map(path).collect();
        for shell in [WindowsPowerShell, Pwsh] {
            for base in [&["HEAD"][..], &["--cached"], &[]] {
                for paths in [&most, &quoted] {
                    let args = diff_args(base, &["--stat=200"], Some(paths));
                    assert!(git::sendable(shell, &target, &dir, &args), "{base:?}");
                }
            }
            let args = diff_args(&["HEAD"], &[], Some(&posix_most));
            assert!(!git::sendable(shell, &target, &dir, &args));
        }
    }

    /// ssh can fail after the Remote's git ran, so its failure on a write
    /// says that and asks for a Refresh; a Rollback whose untrack step ran
    /// says those files left the index. Any other failure reads as before.
    #[test]
    fn a_write_failure_says_what_may_have_run() {
        let rollback = Write::Rollback {
            untrack: strings(&["fresh.rs"]),
            restore: strings(&["a.rs"]),
        };
        let track = Write::Track(strings(&["a.rs"]));
        let ssh = || GitError::Ssh("Timeout, server box not responding.".into());
        let text = step_failure("Cannot add to Git", &track, 0, ssh());
        assert!(
            text.starts_with("Cannot add to Git: the connection"),
            "{text}"
        );
        assert!(
            text.contains("may have run there") && text.contains("Refresh"),
            "{text}"
        );
        assert!(
            text.ends_with("Timeout, server box not responding."),
            "{text}"
        );
        let text = step_failure("Rollback failed", &rollback, 1, ssh());
        assert!(text.contains("may have run there"), "{text}");
        assert!(text.ends_with("the rest may not be rolled back."), "{text}");
        let failed = || GitError::Failed("error: nope".into());
        assert_eq!(
            step_failure("Rollback failed", &rollback, 0, failed()),
            "Rollback failed:\nerror: nope"
        );
        assert!(
            step_failure("Rollback failed", &rollback, 1, failed())
                .ends_with("the rest were not rolled back.")
        );
        assert_eq!(
            step_failure("Commit failed", &track, 0, failed()),
            failure("Commit failed", failed())
        );
    }

    /// A real Rollback whose second step fails: the new file did leave the
    /// index, and the notice says so.
    #[test]
    fn a_half_run_rollback_says_its_first_step_ran() {
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(dir, &["add", "a.txt"]);
        git(dir, &["commit", "-m", "base"]);
        std::fs::write(dir.join("fresh.txt"), "new\n").unwrap();
        git(dir, &["add", "fresh.txt"]);
        let report = run(
            dir,
            &Write::Rollback {
                untrack: strings(&["fresh.txt"]),
                restore: strings(&["never-was.txt"]),
            },
        );
        assert!(report.error, "{report:?}");
        assert!(report.text.starts_with("Rollback failed:"), "{report:?}");
        assert!(
            report.text.ends_with("the rest were not rolled back."),
            "{report:?}"
        );
        assert!(git(dir, &["status", "--porcelain"]).contains("?? fresh.txt"));
    }

    /// A push in flight on a Remote is stopped by Stop waiting, not Cancel,
    /// and the notice after it says the push may still land there; a Local
    /// push keeps Cancel and its words. Either way the window re-reads.
    #[test]
    fn on_a_remote_the_push_control_only_stops_the_wait() {
        let ctx = egui::Context::default();
        let hang = |remote| Pushing {
            job: Job::start(&ctx, |c: &Arc<AtomicBool>| {
                while !c.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Report::new(Ok(String::new()))
            }),
            remote,
        };
        for (remote, label, notice) in [
            (
                true,
                STOP_WAITING,
                format!("Stopped waiting for the push. {}", push::MAY_LAND),
            ),
            (false, "Cancel", format!("Push cancelled. {}", push::RETRY)),
        ] {
            let mut panel = CommitPanel::new();
            panel.push = Some(hang(remote));
            let (button, entry, _) = panel.push.as_ref().unwrap().stop();
            assert_eq!(button, label);
            assert_eq!(entry.contains("Cancel"), !remote, "{entry}");
            assert!(panel.cancel_push(), "a push to stop");
            assert!(!panel.pushing());
            assert_eq!(
                panel.notice().map(|n| n.text.as_str()),
                Some(notice.as_str())
            );
            assert!(!panel.cancel_push(), "nothing left to stop");
        }
        assert!(STOP_WAITING_HINT.contains("may still land"));
    }

    /// Commit and Push… is off while a push is in flight, on either Site,
    /// and says why; whatever keeps Commit off comes first.
    #[test]
    fn commit_and_push_waits_for_a_push_in_flight() {
        assert_eq!(push_off(true, false, "Busy"), None);
        assert_eq!(push_off(true, true, "Busy"), Some(PUSH_IN_FLIGHT));
        assert_eq!(
            push_off(false, true, "Write a commit message"),
            Some("Write a commit message")
        );
        assert_eq!(
            push_off(false, false, "Nothing to commit"),
            Some("Nothing to commit")
        );
    }
}
