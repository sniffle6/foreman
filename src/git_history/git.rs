//! Git subprocesses. Reads (`spawn`, `output`): capped pipe drains and a
//! watchdog that kills and reaps the child on cancel or timeout. Writes
//! (`write`): the Changes window's stage, commit and push; a commit runs to
//! completion, a push can be cancelled or timed out, taking its whole
//! process tree (a credential helper's window included) with it.
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const STDERR_CAP: usize = 16 * 1024;
/// Each of a write's stdout and stderr: room for a chatty hook.
const WRITE_OUTPUT_CAP: usize = 64 * 1024;

#[derive(Debug, PartialEq)]
pub(super) enum GitError {
    Spawn(String),
    Cancelled,
    TimedOut,
    TooLarge,
    /// Non-zero exit; carries trimmed stderr (may be empty).
    Failed(String),
    /// The Site cannot run git: its Remote is gone or not Posix, or the
    /// command cannot be sent there. Nothing was started.
    Site(String),
    Io(String),
}
impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "Cannot start Git: {e}"),
            Self::Cancelled => f.write_str("Git cancelled"),
            Self::TimedOut => f.write_str("Git timed out"),
            Self::TooLarge => f.write_str("Git output is too large to display"),
            Self::Failed(e) | Self::Io(e) | Self::Site(e) => f.write_str(e),
        }
    }
}

pub(super) struct Exit {
    stderr: JoinHandle<Vec<u8>>,
    status: mpsc::Receiver<Result<ExitStatus, GitError>>,
}
impl Exit {
    /// Wait for the watchdog's verdict. Callers must have drained or dropped
    /// stdout first, or set a timeout: a child blocked on a full pipe never exits.
    pub(super) fn finish(self) -> Result<(), GitError> {
        let status = self
            .status
            .recv()
            .map_err(|_| GitError::Io("Git watchdog stopped".into()))??;
        let stderr = self.stderr.join().unwrap_or_default();
        if status.success() {
            Ok(())
        } else {
            Err(GitError::Failed(
                String::from_utf8_lossy(&stderr).trim().to_owned(),
            ))
        }
    }
}

fn drain(mut pipe: impl Read, limit: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    let mut overflow = false;
    let mut buf = [0; 8192];
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let keep = n.min(limit.saturating_sub(bytes.len()));
        overflow |= keep < n;
        bytes.extend_from_slice(&buf[..keep]);
    }
    Ok((bytes, overflow))
}

/// Where a Git window runs git (`CONTEXT.md`: Site).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Site {
    Local(PathBuf),
    /// `remote` is a Remote's name, looked up in Settings each time a
    /// command runs, so an edited target applies and a deleted Remote is an
    /// error. `dir` is in the Remote's own path form (`~/app`, `/srv/app`)
    /// and never goes near this PC's path rules.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no caller passes a Remote Site yet")
    )]
    Remote {
        remote: String,
        dir: String,
    },
}

/// A read never takes optional locks; a write may.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

/// Longest local `ssh` command line a Remote command may need, in UTF-16
/// units. The wrapped script is one argument to `ssh.exe` on this PC, and
/// `CreateProcess` refuses a command line past 32,767 units (its NUL
/// included): past that a huge commit message would fail at spawn as an OS
/// error instead of saying why. It also keeps the line under the second
/// limit, Linux's 128 KiB for one exec argument (`MAX_ARG_STRLEN`), since
/// the line is one argument to the Remote's shell.
const LOCAL_LINE_CAP: usize = 32_766;

/// Room for `ssh` as argv[0] of that command line: a quoted full path at
/// worst.
const PROGRAM_ROOM: usize = 260 + 3;

/// An upper bound on the Windows command line `ssh <args>` becomes: each
/// argument quoted, a space before it, and every `"` and `\` escaped (std
/// only escapes a `\` before a quote, so counting them all is safe).
fn local_line_len(args: &[String]) -> usize {
    PROGRAM_ROOM
        + args
            .iter()
            .map(|a| {
                let escaped = a.chars().filter(|&c| c == '"' || c == '\\').count();
                1 + 2 + a.encode_utf16().count() + escaped
            })
            .sum::<usize>()
}

/// The one place a git process is built: `git --no-pager <args>` at `site`,
/// piped, with no console window and no credential prompt on the (absent)
/// terminal. A Remote is resolved against Settings here, after the
/// test-time network refusal, so no test reads the real settings file.
fn command(site: &Site, args: &[&str], access: Access) -> Result<Command, GitError> {
    let mut cmd = match site {
        Site::Local(cwd) => {
            let mut cmd = Command::new("git");
            cmd.current_dir(cwd)
                .arg("--no-pager")
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0");
            if access == Access::Read {
                // Reads never take the index lock or refresh the index, so
                // they never wake the repository watch.
                cmd.env("GIT_OPTIONAL_LOCKS", "0");
            }
            cmd
        }
        Site::Remote { remote, dir } => {
            if !crate::remote_probe::network_allowed() {
                return Err(GitError::Site(crate::remote_probe::UNDER_TEST.into()));
            }
            let remotes = crate::config::Settings::load().remotes;
            let mut cmd = Command::new("ssh");
            cmd.args(ssh_argv(&remotes, remote, dir, args, access)?);
            cmd
        }
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    Ok(cmd)
}

/// Pure: the `ssh` argv (after `ssh`) that runs `git --no-pager <args>` in
/// `dir` on the Remote named `remote`. Posix Remotes only.
fn ssh_argv(
    remotes: &[crate::remote::Remote],
    remote: &str,
    dir: &str,
    args: &[&str],
    access: Access,
) -> Result<Vec<String>, GitError> {
    let r = crate::remote::find(remotes, remote).map_err(GitError::Site)?;
    if r.shell != crate::remote::RemoteShell::Posix {
        return Err(GitError::Site(format!(
            "Git windows do not work on a Windows Remote yet ({})",
            r.name
        )));
    }
    if dir.contains('\0') || args.iter().any(|a| a.contains('\0')) {
        return Err(GitError::Site("a Git argument holds a NUL byte".into()));
    }
    let line = crate::remote::posix_line(&remote_script(dir, args, access));
    let argv = crate::remote_browse::ssh_args(&r.target, line);
    if local_line_len(&argv) > LOCAL_LINE_CAP {
        return Err(GitError::Site(
            "the Git command is too long to send to a Remote".into(),
        ));
    }
    Ok(argv)
}

/// The Posix script a Remote runs: into `dir`, the environment, then git
/// with each argument quoted once. No login shell: its rc-file noise would
/// land in git's NUL-separated output. `exec`, so a killed `ssh` leaves no
/// shell waiting on git.
fn remote_script(dir: &str, args: &[&str], access: Access) -> String {
    let mut s = format!(
        "cd -- {} || exit 1\nexport GIT_TERMINAL_PROMPT=0\n",
        crate::remote_browse::posix_target(dir)
    );
    if access == Access::Read {
        s.push_str("export GIT_OPTIONAL_LOCKS=0\n");
    }
    s.push_str("exec git --no-pager");
    for a in args {
        s.push(' ');
        s.push_str(&crate::remote::sh_quote(a));
    }
    s.push('\n');
    s
}

/// Start `git --no-pager <args>` at `site`. A watchdog thread owns the child:
/// it kills and reaps it when `cancel` is set or `timeout` passes, so a reader
/// blocked on stdout is released. The GUI thread never calls this.
pub(super) fn spawn(
    site: &Site,
    args: &[&str],
    cancel: &Arc<AtomicBool>,
    timeout: Option<Duration>,
) -> Result<(ChildStdout, Exit), GitError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(GitError::Cancelled);
    }
    let mut cmd = command(site, args, Access::Read)?;
    cmd.stdin(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| GitError::Spawn(e.to_string()))?;
    let stdout = child.stdout.take().unwrap();
    let pipe = child.stderr.take().unwrap();
    let stderr =
        std::thread::spawn(move || drain(pipe, STDERR_CAP).map(|(b, _)| b).unwrap_or_default());
    let (tx, status) = mpsc::channel();
    let stop = cancel.clone();
    let start = Instant::now();
    std::thread::spawn(move || {
        let outcome = loop {
            if stop.load(Ordering::Relaxed) {
                break Err(GitError::Cancelled);
            }
            if timeout.is_some_and(|t| start.elapsed() > t) {
                break Err(GitError::TimedOut);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => break Err(GitError::Io(e.to_string())),
            }
        };
        if outcome.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = tx.send(outcome);
    });
    Ok((stdout, Exit { stderr, status }))
}

/// One-shot read: all of stdout (at most `cap` bytes kept), then the exit verdict.
pub(super) fn output(
    site: &Site,
    args: &[&str],
    cancel: &Arc<AtomicBool>,
    cap: usize,
    timeout: Duration,
) -> Result<Vec<u8>, GitError> {
    let (stdout, exit) = spawn(site, args, cancel, Some(timeout))?;
    let drained = drain(stdout, cap);
    exit.finish()?;
    let (bytes, overflow) = drained.map_err(|e| GitError::Io(e.to_string()))?;
    if overflow {
        return Err(GitError::TooLarge);
    }
    Ok(bytes)
}

/// Worker-only write: run `git <args>`, feeding `stdin` if any. Returns
/// stdout then stderr, trimmed; a non-zero exit is `Failed` with the same
/// text, since hooks and "nothing to commit" print to stdout.
///
/// With a `cancel` flag or a `timeout` the child goes into a kill-on-close
/// job object right after spawn, and cancel or timeout drops it: that kills
/// `git.exe` and everything it spawned (an `ssh`, a credential helper and
/// its sign-in window) in one stroke, where `Child::kill` alone would leave
/// the grandchildren running. Only a push passes either, since killing a
/// push leaves nothing locked locally. A commit or `add` passes neither and
/// simply waits: killed mid-write it would leave `index.lock` behind and
/// wedge the repository.
pub(super) fn write(
    site: &Site,
    args: &[&str],
    stdin: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
    timeout: Option<Duration>,
) -> Result<String, GitError> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(GitError::Cancelled);
    }
    let mut cmd = command(site, args, Access::Write)?;
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().map_err(|e| GitError::Spawn(e.to_string()))?;
    let killable = cancel.is_some() || timeout.is_some();
    // Best-effort (`None` when Windows refuses): then only git.exe itself
    // dies on kill, the pre-job behavior.
    let job = killable
        .then(|| crate::job::Job::assign(child.id()))
        .flatten();
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let text = text.to_owned();
        // Its own thread: a large message must not deadlock against the
        // output pipes. Dropping the pipe closes stdin.
        std::thread::spawn(move || pipe.write_all(text.as_bytes()));
    }
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let stdout = std::thread::spawn(move || {
        drain(out, WRITE_OUTPUT_CAP)
            .map(|(b, _)| b)
            .unwrap_or_default()
    });
    let stderr = std::thread::spawn(move || {
        drain(err, WRITE_OUTPUT_CAP)
            .map(|(b, _)| b)
            .unwrap_or_default()
    });
    let status = if killable {
        let start = Instant::now();
        let verdict = loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(GitError::Cancelled);
            }
            if timeout.is_some_and(|t| start.elapsed() > t) {
                break Err(GitError::TimedOut);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => break Err(GitError::Io(e.to_string())),
            }
        };
        match verdict {
            Ok(status) => status,
            Err(e) => {
                // Kill-on-close takes the tree; `kill` covers a missing job.
                drop(job);
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    } else {
        child.wait().map_err(|e| GitError::Io(e.to_string()))?
    };
    let mut text = String::from_utf8_lossy(&stdout.join().unwrap_or_default()).into_owned();
    let stderr = stderr.join().unwrap_or_default();
    if !stderr.is_empty() {
        if !text.trim().is_empty() {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&stderr));
    }
    let text = text.trim().to_owned();
    if status.success() {
        Ok(text)
    } else {
        Err(GitError::Failed(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_history::tests::git;

    fn big_blob() -> (tempfile::TempDir, String) {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-b", "main"]);
        std::fs::write(repo.path().join("big.txt"), "x".repeat(4 << 20)).unwrap();
        let blob = git(repo.path(), &["hash-object", "-w", "big.txt"]);
        (repo, blob)
    }
    fn flag(v: bool) -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(v))
    }
    fn local(repo: &tempfile::TempDir) -> Site {
        Site::Local(repo.path().to_path_buf())
    }

    #[test]
    fn cancel_kills_a_child_blocked_on_a_full_pipe() {
        let (repo, blob) = big_blob();
        let cancel = flag(false);
        let (stdout, exit) =
            spawn(&local(&repo), &["cat-file", "-p", &blob], &cancel, None).unwrap();
        // Nobody reads stdout, so git blocks once the pipe buffer fills.
        std::thread::sleep(Duration::from_millis(200));
        cancel.store(true, Ordering::Relaxed);
        let start = Instant::now();
        assert_eq!(exit.finish(), Err(GitError::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(stdout);
    }

    #[test]
    fn timeout_kills_a_blocked_child() {
        let (repo, blob) = big_blob();
        let (_stdout, exit) = spawn(
            &local(&repo),
            &["cat-file", "-p", &blob],
            &flag(false),
            Some(Duration::from_millis(200)),
        )
        .unwrap();
        assert_eq!(exit.finish(), Err(GitError::TimedOut));
    }

    #[test]
    fn output_caps_bytes_and_reports_failures_with_stderr() {
        let (repo, blob) = big_blob();
        let read = |args: &[&str], cap| {
            output(
                &local(&repo),
                args,
                &flag(false),
                cap,
                Duration::from_secs(30),
            )
        };
        assert_eq!(
            read(&["cat-file", "-p", &blob], 1024),
            Err(GitError::TooLarge)
        );
        assert_eq!(
            read(&["cat-file", "-p", &blob], 8 << 20).unwrap().len(),
            4 << 20
        );
        match read(&["rev-parse", "--verify", "refs/heads/nope"], 1024) {
            Err(GitError::Failed(stderr)) => assert!(!stderr.is_empty()),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            spawn(&local(&repo), &["status"], &flag(true), None).map(|_| ()),
            Err(GitError::Cancelled)
        );
    }

    // -----------------------------------------------------------------------
    // The Site and the Remote script builder
    // -----------------------------------------------------------------------

    use crate::remote::{Remote, RemoteShell};

    fn remotes(shell: RemoteShell) -> Vec<Remote> {
        vec![Remote {
            name: "box".into(),
            target: "me@box".into(),
            shell,
            base: String::new(),
            dirs: Default::default(),
        }]
    }

    /// A Local Site is the command `git` ran with before Sites: same
    /// program, directory, argv and environment, reads with no optional
    /// locks.
    #[test]
    fn a_local_site_builds_todays_command_exactly() {
        let cwd = PathBuf::from(r"C:\some dir\it's a repo");
        for (access, mut want) in [
            (
                Access::Read,
                vec![("GIT_OPTIONAL_LOCKS", "0"), ("GIT_TERMINAL_PROMPT", "0")],
            ),
            (Access::Write, vec![("GIT_TERMINAL_PROMPT", "0")]),
        ] {
            let cmd = command(&Site::Local(cwd.clone()), &["status", "-z"], access).unwrap();
            assert_eq!(cmd.get_program(), "git");
            assert_eq!(cmd.get_current_dir(), Some(cwd.as_path()));
            let args: Vec<_> = cmd.get_args().collect();
            assert_eq!(args, ["--no-pager", "status", "-z"]);
            let mut env: Vec<_> = cmd
                .get_envs()
                .map(|(k, v)| (k.to_str().unwrap(), v.and_then(|v| v.to_str()).unwrap()))
                .collect();
            env.sort();
            want.sort();
            assert_eq!(env, want, "{access:?}");
        }
    }

    /// Every argument shape the windows pass, each directory form, and the
    /// read and write environments, as the exact script text.
    #[test]
    fn the_remote_script_quotes_every_argument_once() {
        let cases: &[(&str, &[&str], Access, &str)] = &[
            (
                "~/app",
                &["status", "--porcelain=v2", "-z", "--branch"],
                Access::Read,
                "cd -- \"$HOME\"/'app' || exit 1\n\
                 export GIT_TERMINAL_PROMPT=0\n\
                 export GIT_OPTIONAL_LOCKS=0\n\
                 exec git --no-pager 'status' '--porcelain=v2' '-z' '--branch'\n",
            ),
            (
                "/srv/app",
                &[
                    "commit",
                    "-m",
                    "Fix it's \"quoted\"\n\nBody $HOME `x` \\n é\n",
                ],
                Access::Write,
                "cd -- '/srv/app' || exit 1\n\
                 export GIT_TERMINAL_PROMPT=0\n\
                 exec git --no-pager 'commit' '-m' 'Fix it'\\''s \"quoted\"\n\nBody $HOME `x` \\n é\n'\n",
            ),
            (
                "~/my app's",
                &[
                    "--literal-pathspecs",
                    "add",
                    "--",
                    "-dash file.txt",
                    "dir with space/a\"b'c.txt",
                ],
                Access::Write,
                "cd -- \"$HOME\"/'my app'\\''s' || exit 1\n\
                 export GIT_TERMINAL_PROMPT=0\n\
                 exec git --no-pager '--literal-pathspecs' 'add' '--' '-dash file.txt' 'dir with space/a\"b'\\''c.txt'\n",
            ),
            (
                "/srv/my app",
                &["rev-parse", "--absolute-git-dir"],
                Access::Read,
                "cd -- '/srv/my app' || exit 1\n\
                 export GIT_TERMINAL_PROMPT=0\n\
                 export GIT_OPTIONAL_LOCKS=0\n\
                 exec git --no-pager 'rev-parse' '--absolute-git-dir'\n",
            ),
            (
                "~",
                &["log", "-1", "--format=%B"],
                Access::Read,
                "cd -- \"$HOME\" || exit 1\n\
                 export GIT_TERMINAL_PROMPT=0\n\
                 export GIT_OPTIONAL_LOCKS=0\n\
                 exec git --no-pager 'log' '-1' '--format=%B'\n",
            ),
        ];
        for (dir, args, access, want) in cases {
            assert_eq!(remote_script(dir, args, *access), *want, "{dir} {args:?}");
        }
    }

    /// The argv is `remote_browse::ssh_args` for the Remote's target around
    /// the `posix_line` wrap; the name resolves without case.
    #[test]
    fn a_remote_site_is_one_ssh_with_the_wrapped_script() {
        let args = ["status", "-z"];
        let argv = ssh_argv(
            &remotes(RemoteShell::Posix),
            "BOX",
            "~/app",
            &args,
            Access::Read,
        )
        .unwrap();
        let line = crate::remote::posix_line(&remote_script("~/app", &args, Access::Read));
        assert_eq!(argv, crate::remote_browse::ssh_args("me@box", line));
        assert_eq!(
            argv[..7],
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=8",
                "--",
                "me@box"
            ]
        );
        assert_eq!(argv.len(), 8, "the script is one word");
    }

    /// What the builder refuses, each as `GitError::Site` with nothing
    /// started: a deleted Remote, a Windows one, a NUL, a line too long.
    #[test]
    fn the_builder_refuses_what_cannot_run() {
        let posix = remotes(RemoteShell::Posix);
        let refused = |remotes: &[Remote], name, dir, args: &[&str]| match ssh_argv(
            remotes,
            name,
            dir,
            args,
            Access::Write,
        ) {
            Err(GitError::Site(why)) => why,
            other => panic!("{other:?}"),
        };
        assert!(refused(&posix, "gone", "~/app", &["status"]).contains("no Remote named"));
        assert!(refused(&[], "box", "~/app", &["status"]).contains("none are set up"));
        for shell in [RemoteShell::Pwsh, RemoteShell::WindowsPowerShell] {
            assert!(
                refused(&remotes(shell), "box", "~/app", &["status"]).contains("Windows Remote")
            );
        }
        assert!(refused(&posix, "box", "~/a\0b", &["status"]).contains("NUL"));
        assert!(refused(&posix, "box", "~/app", &["add", "a\0b"]).contains("NUL"));
        // The cap binds on the whole local command line: find the longest
        // message that goes, then check it sits right under the cap and one
        // more byte is over it and refused.
        let commit = |n: usize| {
            let m = "m".repeat(n);
            ssh_argv(&posix, "box", "~/app", &["commit", "-m", &m], Access::Write)
        };
        let (mut fits, mut over) = (0, LOCAL_LINE_CAP);
        while over - fits > 1 {
            let mid = (fits + over) / 2;
            if commit(mid).is_ok() {
                fits = mid;
            } else {
                over = mid;
            }
        }
        let longest = commit(fits).unwrap();
        let under = local_line_len(&longest);
        assert!(
            under <= LOCAL_LINE_CAP && under > LOCAL_LINE_CAP - 8,
            "{under}"
        );
        // And Windows really starts it: the bound only ever overestimates.
        // Any local program will do; git refuses `-T` and that is fine.
        assert!(
            Command::new("git")
                .args(&longest)
                .stdin(Stdio::null())
                .output()
                .is_ok(),
            "the longest accepted line did not start"
        );
        // The limit is real: well past it, Windows will not start it at all.
        #[cfg(windows)]
        assert!(
            Command::new("git")
                .arg("x".repeat(LOCAL_LINE_CAP + 1024))
                .stdin(Stdio::null())
                .output()
                .is_err()
        );
        let m = "m".repeat(over);
        let line = crate::remote::posix_line(&remote_script(
            "~/app",
            &["commit", "-m", &m],
            Access::Write,
        ));
        let past = local_line_len(&crate::remote_browse::ssh_args("me@box", line));
        assert!(past > LOCAL_LINE_CAP, "{past}");
        assert!(refused(&posix, "box", "~/app", &["commit", "-m", &m]).contains("too long"));
        // The old 100 KiB cap let a 40 KB message through to a spawn failure.
        let big = "m".repeat(40_000);
        assert!(refused(&posix, "box", "~/app", &["commit", "-m", &big]).contains("too long"));
    }

    /// Under `cfg(test)` a Remote Site never reaches `ssh` (or the settings
    /// file): spawn, output and write all refuse, and each refusal counts.
    #[test]
    fn under_test_a_remote_site_starts_nothing() {
        let site = Site::Remote {
            remote: "box".into(),
            dir: "~/app".into(),
        };
        let before = crate::remote_probe::refused();
        let under_test = Err(GitError::Site(crate::remote_probe::UNDER_TEST.into()));
        assert_eq!(
            spawn(&site, &["status"], &flag(false), None).map(|_| ()),
            under_test
        );
        assert_eq!(
            output(
                &site,
                &["status"],
                &flag(false),
                1024,
                Duration::from_secs(1)
            )
            .map(|_| ()),
            under_test
        );
        assert_eq!(
            write(&site, &["commit"], Some("x"), None, None).map(|_| ()),
            under_test
        );
        assert_eq!(crate::remote_probe::refused(), before + 3);
    }

    /// The wrapped script run by a real `sh`, with `git` swapped for a
    /// printer: the shell lands in a directory with a space and a quote
    /// under `$HOME`, each environment is what it should be, and every
    /// argument arrives as itself. Skips when `sh` is not on PATH.
    #[test]
    fn a_real_sh_receives_every_argument_intact() {
        let have_sh = Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !have_sh {
            eprintln!("skipped: no sh");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("it's my app")).unwrap();
        let args = [
            "commit",
            "-m",
            "Subject with 'single' and \"double\"\n\nBody $HOME `whoami` $(id) \\ é\n",
            "--",
            "-dash file.txt",
            "dir with space/a\"b'c.txt",
            "*",
        ];
        for (access, locks) in [(Access::Read, "0"), (Access::Write, "unset")] {
            let script = remote_script("~/it's my app", &args, access);
            let printer =
                r#"printf '%s\0' "$PWD" "$GIT_TERMINAL_PROMPT" "${GIT_OPTIONAL_LOCKS-unset}""#;
            assert_eq!(script.matches("exec git").count(), 1);
            let script = script.replace("exec git", printer);
            let out = Command::new("sh")
                .args(["-c", &crate::remote::posix_line(&script)])
                .env("HOME", home.path().to_string_lossy().replace('\\', "/"))
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let text = String::from_utf8(out.stdout).unwrap();
            let got: Vec<&str> = text.strip_suffix('\0').unwrap().split('\0').collect();
            assert!(got[0].ends_with("/it's my app"), "{got:?}");
            assert_eq!(got[1..3], ["0", locks]);
            assert_eq!(got[3], "--no-pager");
            assert_eq!(got[4..], args);
        }
    }
}
