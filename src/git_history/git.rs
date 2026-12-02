//! Git subprocesses. Reads (`spawn`, `output`): capped pipe drains and a
//! watchdog that kills and reaps the child on cancel or timeout. Writes
//! (`write`): the Changes window's stage, commit and push; a commit runs to
//! completion, a push can be cancelled or timed out, taking its whole
//! process tree (a credential helper's window included) with it.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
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

#[derive(Clone, Debug, PartialEq)]
pub(super) enum GitError {
    Spawn(String),
    Cancelled,
    TimedOut,
    TooLarge,
    /// Non-zero exit; carries trimmed stderr (may be empty).
    Failed(String),
    /// The Site cannot run git: its Remote is gone, or the command cannot
    /// be sent there. Nothing was started.
    Site(String),
    /// `ssh` itself failed (exit 255: unreachable, host key, sign-in);
    /// carries its stderr as it printed it.
    Ssh(String),
    Io(String),
}
impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "Cannot start Git: {e}"),
            Self::Cancelled => f.write_str("Git cancelled"),
            Self::TimedOut => f.write_str("Git timed out"),
            Self::TooLarge => f.write_str("Git output is too large to display"),
            Self::Ssh(e) if e.is_empty() => f.write_str("ssh failed and printed nothing"),
            Self::Failed(e) | Self::Io(e) | Self::Site(e) | Self::Ssh(e) => f.write_str(e),
        }
    }
}

pub(super) struct Exit {
    stderr: JoinHandle<Vec<u8>>,
    status: mpsc::Receiver<Result<ExitStatus, GitError>>,
    /// Run through `ssh`, whose own failures exit 255.
    ssh: bool,
    /// Tells this child's watchdog alone to kill it (the caller's cancel
    /// flag may be shared with other reads).
    kill: Arc<AtomicBool>,
    /// Lifts the watchdog's timeout from now on.
    lift: Arc<AtomicBool>,
}
impl Exit {
    /// Kill the child (on a Remote: the local `ssh`, which ends the git
    /// there on its closed pipe) and reap it. Its verdict is dropped.
    pub(super) fn end(self) {
        self.kill.store(true, Ordering::Relaxed);
        let _ = self.status.recv();
    }
    /// [`finish`](Self::finish) if the child ends within `wait`; else kill
    /// it and say nothing (`Ok`). For a read that broke off while the child
    /// may still be writing.
    pub(super) fn finish_within(self, wait: Duration) -> Result<(), GitError> {
        match self.status.recv_timeout(wait) {
            Ok(status) => {
                let status = status?;
                let stderr = self.stderr.join().unwrap_or_default();
                verdict(status.code(), status.success(), self.ssh, &stderr)
            }
            Err(_) => {
                self.end();
                Ok(())
            }
        }
    }
    /// End a read whose output went past its cap: kill it rather than let
    /// it stream to its end (over ssh, a huge file would cross the link in
    /// full, or run into the timeout). The verdict is `TooLarge`, never the
    /// kill's own `Cancelled`.
    fn too_large(self) -> GitError {
        self.kill.store(true, Ordering::Relaxed);
        let _ = self.status.recv();
        GitError::TooLarge
    }
    /// Wait for the watchdog's verdict. Callers must have drained or dropped
    /// stdout first, or set a timeout: a child blocked on a full pipe never exits.
    pub(super) fn finish(self) -> Result<(), GitError> {
        self.finish_differ(false)
    }
    /// [`finish`](Self::finish), with exit 1 a success when `differ`.
    fn finish_differ(self, differ: bool) -> Result<(), GitError> {
        let status = self
            .status
            .recv()
            .map_err(|_| GitError::Io("Git watchdog stopped".into()))??;
        let stderr = self.stderr.join().unwrap_or_default();
        if differ && status.code() == Some(1) {
            return Ok(());
        }
        verdict(status.code(), status.success(), self.ssh, &stderr)
    }
}

/// A finished read's exit as an error, if it is one. Over ssh, 255 is ssh's
/// own failure; git exits 128 or 1 and never 255 for the reads made here.
fn verdict(code: Option<i32>, success: bool, ssh: bool, stderr: &[u8]) -> Result<(), GitError> {
    if success {
        return Ok(());
    }
    Err(failed(
        code,
        ssh,
        String::from_utf8_lossy(stderr).trim().to_owned(),
    ))
}

/// A non-zero exit as an error: ssh's own (255 over ssh) or git's.
fn failed(code: Option<i32>, ssh: bool, text: String) -> GitError {
    if ssh && code == Some(255) {
        GitError::Ssh(text)
    } else {
        GitError::Failed(text)
    }
}

/// Up to `limit` bytes of `pipe`, and whether there were more. Reads to EOF
/// (stderr, and a write's output, whose child must never block on a full
/// pipe), unless `stop`: then it stops at the first byte past `limit`, for a
/// read that is ended there ([`Exit::too_large`]).
fn drain(mut pipe: impl Read, limit: usize, stop: bool) -> std::io::Result<(Vec<u8>, bool)> {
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
        if overflow && stop {
            break;
        }
    }
    Ok((bytes, overflow))
}

/// Where a Git window runs git (`CONTEXT.md`: Site).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Site {
    Local(PathBuf),
    /// `remote` is a Remote's name, looked up in Settings each time a
    /// command runs, so an edited target applies and a deleted Remote is an
    /// error. `dir` is in the Remote's own path form (`~/app`, `/srv/app`)
    /// and never goes near this PC's path rules.
    Remote {
        remote: String,
        dir: String,
    },
}

impl Site {
    /// Remote `name` in `dir`, or without one, in the directory a launch
    /// from the Project at `project` runs in there (its mapping, else the
    /// Remote's base). A Remote with no directory to name (gone, or a
    /// Project with none) is still that Remote, with an empty directory:
    /// the window then says why.
    pub(crate) fn on_remote(
        name: &str,
        dir: Option<&str>,
        project: Option<&std::path::Path>,
        remotes: &[crate::remote::Remote],
    ) -> Self {
        let dir = match dir {
            Some(dir) => dir.to_owned(),
            None => crate::remote::find(remotes, name)
                .ok()
                .and_then(|r| {
                    let project = project.map(|p| p.display().to_string());
                    crate::remote::launch_dir(r, None, project.as_deref()).ok()
                })
                .unwrap_or_default(),
        };
        Site::Remote {
            remote: name.to_owned(),
            dir,
        }
    }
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
    let cmd = match site {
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
            return remote_command(|remotes| ssh_argv(remotes, remote, dir, args, access));
        }
    };
    Ok(piped(cmd))
}

/// Whether `site` is a Windows Remote, whose command line is far shorter
/// than a Posix one's. Reads the Remotes in Settings: worker threads only.
/// Under test, where no Remote is ever reached, it reads nothing and says
/// no.
pub(super) fn on_windows(site: &Site) -> bool {
    let Site::Remote { remote, .. } = site else {
        return false;
    };
    if !crate::remote_probe::network_allowed() {
        return false;
    }
    let remotes = crate::config::Settings::load().remotes;
    crate::remote::find(&remotes, remote)
        .is_ok_and(|r| r.shell != crate::remote::RemoteShell::Posix)
}

/// `ssh` with the argv `build` makes from the Remotes in Settings, refused
/// under test before the settings file is read.
fn remote_command(
    build: impl FnOnce(&[crate::remote::Remote]) -> Result<Vec<String>, GitError>,
) -> Result<Command, GitError> {
    if !crate::remote_probe::network_allowed() {
        return Err(GitError::Site(crate::remote_probe::UNDER_TEST.into()));
    }
    let remotes = crate::config::Settings::load().remotes;
    let mut cmd = Command::new("ssh");
    cmd.args(build(&remotes)?);
    Ok(piped(cmd))
}

fn piped(mut cmd: Command) -> Command {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Pure: the `ssh` argv (after `ssh`) that runs `git --no-pager <args>` in
/// `dir` on the Remote named `remote`.
fn ssh_argv(
    remotes: &[crate::remote::Remote],
    remote: &str,
    dir: &str,
    args: &[&str],
    access: Access,
) -> Result<Vec<String>, GitError> {
    ssh_wrap(
        remotes,
        remote,
        dir,
        args,
        || remote_script(dir, args, access),
        || ps_remote_script(dir, args, access),
    )
}

/// What git adds to `remote_browse::ssh_args`: a link that dies silently
/// makes ssh exit 255 by itself within about 45 s, instead of holding a
/// write (which is never killed here) for as long as TCP takes to notice.
/// Nothing is killed, so the Remote's git runs on or stops as it would on
/// any dropped connection.
const KEEP_ALIVE: [&str; 4] = [
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// `remote_browse::ssh_args` with [`KEEP_ALIVE`] before the `--`.
fn git_ssh_args(target: &str, line: String) -> Vec<String> {
    let mut argv = crate::remote_browse::ssh_args(target, line);
    let at = argv.iter().position(|a| a == "--").unwrap_or(0);
    argv.splice(at..at, KEEP_ALIVE.iter().map(|s| s.to_string()));
    argv
}

/// Pure: the `ssh` argv for the Remote's script (`posix` or `ps`, by its
/// shell; each runs in `dir` and passes on `args`), after the checks every
/// Remote command gets.
fn ssh_wrap<'a>(
    remotes: &[crate::remote::Remote],
    remote: &str,
    dir: &str,
    args: impl IntoIterator<Item = &'a &'a str>,
    posix: impl FnOnce() -> String,
    ps: impl FnOnce() -> String,
) -> Result<Vec<String>, GitError> {
    let r = crate::remote::find(remotes, remote).map_err(GitError::Site)?;
    if dir.contains('\0') || args.into_iter().any(|a| a.contains('\0')) {
        return Err(GitError::Site("a Git argument holds a NUL byte".into()));
    }
    // A Windows Remote's login shell is cmd, which takes 8,191 characters:
    // a commit message of a few thousand is already past it.
    let line = crate::remote_browse::remote_line(r.shell, posix, ps).ok_or_else(|| {
        GitError::Site("the Git command is too long to send to a Windows Remote".into())
    })?;
    let argv = git_ssh_args(&r.target, line);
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
    let mut s = script_head(dir, access);
    s.push_str("exec ");
    s.push_str(&git_line(args));
    s.push('\n');
    s
}

/// Into `dir` and the environment.
fn script_head(dir: &str, access: Access) -> String {
    let mut s = format!(
        "cd -- {} || exit 1\nexport GIT_TERMINAL_PROMPT=0\n",
        crate::remote_browse::posix_target(dir)
    );
    if access == Access::Read {
        s.push_str("export GIT_OPTIONAL_LOCKS=0\n");
    }
    s
}

/// `git --no-pager` and each argument quoted once.
fn git_line(args: &[&str]) -> String {
    let mut s = "git --no-pager".to_owned();
    for a in args {
        s.push(' ');
        s.push_str(&crate::remote::sh_quote(a));
    }
    s
}

/// The Windows scripts (PowerShell 5.1 and pwsh) start git themselves,
/// through .NET's `Process`, and never through PowerShell's own native
/// command call: 5.1 drops an empty argument and breaks one holding a `"`,
/// and it decodes and re-encodes whatever it captures. Started this way git
/// gets the Remote's own stdin, stdout and stderr handles, so bytes pass
/// untouched both ways. Checked against a real Windows Remote (inbox
/// OpenSSH, cmd as the login shell): `docs/remote-sessions.md`.
///
/// Opens every Windows script: any PowerShell error is one plain line on
/// stderr and exit 1 (uncaught, 5.1 prints XML there), and `$d` is the
/// directory. The scripts end through `[Environment]::Exit`: once `$input`
/// is read, PowerShell's own `exit` waits for stdin to close, and a failed
/// dialogue would hang instead of saying why.
const PS_OPEN: &str = "$ErrorActionPreference='Stop'\n\
$ProgressPreference='SilentlyContinue'\n\
function fail($m){$b=[Text.Encoding]::UTF8.GetBytes($m+\"`n\");[Console]::OpenStandardError().Write($b,0,$b.Length);[Environment]::Exit(1)}\n\
trap{fail ($_.Exception.GetBaseException().Message)}\n\
$d=";

/// After the directory: refuse one that is not there (as `cd` does on a
/// Posix Remote), then `quote`, one argument as `CommandLineToArgvW` reads it
/// back, and the start of `info`, git's start info for the arguments `$a`.
const PS_ENTER: &str = "\n\
if(-not(Test-Path -LiteralPath $d -PathType Container)){fail ('cd: '+$d+': No such directory')}\n\
function quote($a){if($a -ne '' -and $a -notmatch '[\\s\"]'){return $a};'\"'+(($a -replace '(\\\\*)\"','$1$1\\\"') -replace '(\\\\+)\\z','$1$1')+'\"'}\n\
function info($a){\n\
$i=New-Object Diagnostics.ProcessStartInfo\n\
$i.FileName='git'\n\
$i.UseShellExecute=$false\n\
$i.WorkingDirectory=$d\n\
$i.EnvironmentVariables['GIT_TERMINAL_PROMPT']='0'\n";

/// A read's line in `g`.
const PS_NO_LOCKS: &str = "$i.EnvironmentVariables['GIT_OPTIONAL_LOCKS']='0'\n";

const PS_ARGUMENTS: &str = "$i.Arguments=(@('--no-pager')+$a|ForEach-Object{quote $_}) -join ' '\n\
$i}\n";

/// `probe`, one probe's frame as [`probed_script`] writes it (`$both`: stderr
/// kept with stdout and a failure framed as `2<text>`, the dialogue's
/// check), and `last`, the last read: git on the Remote's own stdout, then its
/// exit. Git's stdin is closed in both, so nothing can eat a request. `put`
/// writes an answer without its NULs, as `$(...)` drops them on a Posix
/// Remote: one inside an answer would end its frame early.
const PS_FRAMES: &str = "$o=[Console]::OpenStandardOutput()\n\
function put($s){$b=$s.ToArray();if([Array]::IndexOf($b,[byte]0) -ge 0){$b=[byte[]]@($b -ne 0)};$o.Write($b,0,$b.Length)}\n\
function probe($a,$both){\n\
$i=info $a\n\
$i.RedirectStandardInput=$true\n\
$i.RedirectStandardOutput=$true\n\
$i.RedirectStandardError=$true\n\
$p=[Diagnostics.Process]::Start($i)\n\
$p.StandardInput.Close()\n\
$e=New-Object IO.MemoryStream\n\
$t=$p.StandardError.BaseStream.CopyToAsync($e)\n\
$m=New-Object IO.MemoryStream\n\
$p.StandardOutput.BaseStream.CopyTo($m)\n\
$t.Wait()\n\
$p.WaitForExit()\n\
if($p.ExitCode -eq 0){$o.WriteByte(48);put $m;if($both){put $e}}\n\
elseif($both){$o.WriteByte(50);put $m;put $e}\n\
else{$o.WriteByte(49)}\n\
$o.WriteByte(0)\n\
$o.Flush()}\n\
function last($a){\n\
$i=info $a\n\
$i.RedirectStandardInput=$true\n\
$p=[Diagnostics.Process]::Start($i)\n\
$p.StandardInput.Close()\n\
$p.WaitForExit()\n\
[Environment]::Exit($p.ExitCode)}\n";

/// The request loop of [`ps_dialogue_script`]. The lines come from
/// PowerShell's own `$input`, never from a .NET read of stdin: sshd on
/// Windows hands the script an overlapped pipe, and a .NET read that starts
/// before the next request arrives never returns. `$input` is text in the
/// console's code page, so each argument is base64 ([`Requests::Base64`]).
const PS_DIALOGUE: &str = "$in=$input\n\
while($in.MoveNext()){\n\
$op=[string]$in.Current\n\
$a=@()\n\
while($in.MoveNext() -and ($l=[string]$in.Current) -ne '.'){$a+=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($l.Substring(1)))}\n\
if($op -eq 'x'){last $a}\n\
probe $a ($op -eq 'e')}\n";

/// `dir` as a PowerShell expression: home through `$HOME`, the rest quoted
/// once.
fn ps_dir(dir: &str) -> String {
    match crate::remote::home_relative(dir) {
        Some("") => "$HOME".to_owned(),
        Some(rest) => format!("(Join-Path $HOME {})", crate::remote::ps_quote(rest)),
        None if dir.is_empty() => "$HOME".to_owned(),
        None => crate::remote::ps_quote(dir),
    }
}

/// What every Windows script starts with: into `dir`, and `g` with the
/// environment.
fn ps_head(dir: &str, access: Access) -> String {
    let mut s = format!("{PS_OPEN}{}{PS_ENTER}", ps_dir(dir));
    if access == Access::Read {
        s.push_str(PS_NO_LOCKS);
    }
    s.push_str(PS_ARGUMENTS);
    s
}

/// `args` as a PowerShell array of strings, each quoted once.
fn ps_array(args: &[&str]) -> String {
    let words: Vec<String> = args.iter().map(|a| crate::remote::ps_quote(a)).collect();
    format!("@({})", words.join(","))
}

/// [`remote_script`] for a Windows Remote. Git takes the script's own
/// stdin, so a write's path list reaches it.
fn ps_remote_script(dir: &str, args: &[&str], access: Access) -> String {
    format!(
        "{}$p=[Diagnostics.Process]::Start((info {}))\n$p.WaitForExit()\n[Environment]::Exit($p.ExitCode)\n",
        ps_head(dir, access),
        ps_array(args)
    )
}

/// [`probed_script`] for a Windows Remote: the same frames.
fn ps_probed_script(dir: &str, probes: &[&[&str]], last: &[&str]) -> String {
    let mut s = ps_head(dir, Access::Read);
    s.push_str(PS_FRAMES);
    for probe in probes {
        s.push_str(&format!("probe {} $false\n", ps_array(probe)));
    }
    s.push_str(&format!("last {}\n", ps_array(last)));
    s
}

/// [`dialogue_script`] for a Windows Remote: the same requests and frames.
fn ps_dialogue_script(dir: &str) -> String {
    format!("{}{PS_FRAMES}{PS_DIALOGUE}", ps_head(dir, Access::Read))
}

/// The Remote script for [`output_probed`]: each probe's exit and stdout as
/// one NUL-ended frame (`0<stdout>` on success, `1` otherwise), its stderr
/// dropped, then `last` as `remote_script` runs it. `$(…)` drops trailing
/// newlines, which every probe's caller trims anyway.
fn probed_script(dir: &str, probes: &[&[&str]], last: &[&str]) -> String {
    let mut s = script_head(dir, Access::Read);
    for probe in probes {
        s.push_str(&format!(
            "if o=$({} 2>/dev/null); then printf '0%s\\0' \"$o\"; else printf '1\\0'; fi\n",
            git_line(probe)
        ));
    }
    s.push_str("exec ");
    s.push_str(&git_line(last));
    s.push('\n');
    s
}

/// Split [`probed_script`]'s output into the probes' answers and `last`'s
/// bytes. Anything else in front of them (a shell startup file that prints)
/// is an error, never filtered.
fn split_probes(mut bytes: Vec<u8>, n: usize) -> Result<(Vec<Option<String>>, Vec<u8>), GitError> {
    let mut answers = Vec::with_capacity(n);
    let mut at = 0;
    for _ in 0..n {
        let end = at
            + bytes[at..]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(garbled)?;
        answers.push(frame(&bytes[at..end])?);
        at = end + 1;
    }
    bytes.drain(..at);
    Ok((answers, bytes))
}

/// One probe's frame, its NUL taken off: `0<stdout>` (trimmed) or `1`.
fn frame(bytes: &[u8]) -> Result<Option<String>, GitError> {
    match bytes.split_first() {
        Some((b'0', out)) => Ok(Some(String::from_utf8_lossy(out).trim().to_owned())),
        Some((b'1', [])) => Ok(None),
        _ => Err(garbled()),
    }
}

fn garbled() -> GitError {
    GitError::Io(
        "The Remote's reply did not parse. A shell startup file there that prints \
         (even for a non-interactive shell) would do this."
            .into(),
    )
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
    let cmd = command(site, args, Access::Read)?;
    let (_, stdout, exit) = start(
        cmd,
        matches!(site, Site::Remote { .. }),
        cancel,
        timeout,
        false,
    )?;
    Ok((stdout, exit))
}

/// Start `cmd` under a watchdog. `stdin`: hand back a pipe to its stdin
/// (else it reads nothing).
fn start(
    mut cmd: Command,
    ssh: bool,
    cancel: &Arc<AtomicBool>,
    timeout: Option<Duration>,
    stdin: bool,
) -> Result<(Option<ChildStdin>, ChildStdout, Exit), GitError> {
    cmd.stdin(if stdin { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn().map_err(|e| GitError::Spawn(e.to_string()))?;
    let input = child.stdin.take();
    let stdout = child.stdout.take().unwrap();
    let pipe = child.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        drain(pipe, STDERR_CAP, false)
            .map(|(b, _)| b)
            .unwrap_or_default()
    });
    let (tx, status) = mpsc::channel();
    let stop = cancel.clone();
    let kill = Arc::new(AtomicBool::new(false));
    let killed = kill.clone();
    let lift = Arc::new(AtomicBool::new(false));
    let lifted = lift.clone();
    let start = Instant::now();
    std::thread::spawn(move || {
        let outcome = loop {
            if stop.load(Ordering::Relaxed) || killed.load(Ordering::Relaxed) {
                break Err(GitError::Cancelled);
            }
            if timeout.is_some_and(|t| start.elapsed() > t) && !lifted.load(Ordering::Relaxed) {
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
    Ok((
        input,
        stdout,
        Exit {
            stderr,
            status,
            ssh,
            kill,
            lift,
        },
    ))
}

/// One-shot read: all of stdout (at most `cap` bytes kept), then the exit verdict.
pub(super) fn output(
    site: &Site,
    args: &[&str],
    cancel: &Arc<AtomicBool>,
    cap: usize,
    timeout: Duration,
) -> Result<Vec<u8>, GitError> {
    collect(spawn(site, args, cancel, Some(timeout))?, cap)
}

/// [`output`] for `diff --no-index`, which exits 1 whenever the two sides
/// differ: exit 1 with output is the answer. Exit 1 with none is a failure
/// with its stderr, as any read's (git's "Could not access", or the Remote
/// script's `cd`).
pub(super) fn output_differ(
    site: &Site,
    args: &[&str],
    cancel: &Arc<AtomicBool>,
    cap: usize,
    timeout: Duration,
) -> Result<Vec<u8>, GitError> {
    collect_as(spawn(site, args, cancel, Some(timeout))?, cap, true)
}

fn collect(child: (ChildStdout, Exit), cap: usize) -> Result<Vec<u8>, GitError> {
    collect_as(child, cap, false)
}

/// All of stdout, then the verdict; `differ` as [`output_differ`].
fn collect_as(
    (stdout, exit): (ChildStdout, Exit),
    cap: usize,
    differ: bool,
) -> Result<Vec<u8>, GitError> {
    let drained = drain(stdout, cap, true);
    if drained.as_ref().is_ok_and(|(_, overflow)| *overflow) {
        return Err(exit.too_large());
    }
    let differ = differ && drained.as_ref().is_ok_and(|(b, _)| !b.is_empty());
    exit.finish_differ(differ)?;
    let (bytes, overflow) = drained.map_err(|e| GitError::Io(e.to_string()))?;
    if overflow {
        return Err(GitError::TooLarge);
    }
    Ok(bytes)
}

/// One read that takes several git commands, so a Remote pays one connect
/// for all of them (`ssh` costs about 0.3 s, nearly all of it the connect).
/// Each of `probes` answers with its trimmed stdout, or `None` if it exited
/// non-zero (its stderr is dropped: a probe is a question such as
/// `rev-parse --verify`, and its stdout must be text). Then `last` reads as
/// [`output`] would, failing with its own stderr. Locally each is its own
/// process, as before. `cap` covers everything.
pub(super) fn output_probed(
    site: &Site,
    probes: &[&[&str]],
    last: &[&str],
    cancel: &Arc<AtomicBool>,
    cap: usize,
    timeout: Duration,
) -> Result<(Vec<Option<String>>, Vec<u8>), GitError> {
    match site {
        Site::Local(_) => {
            let mut answers = Vec::with_capacity(probes.len());
            for probe in probes {
                answers.push(match output(site, probe, cancel, cap, timeout) {
                    Ok(out) => Some(String::from_utf8_lossy(&out).trim().to_owned()),
                    Err(GitError::Failed(_)) => None,
                    Err(e) => return Err(e),
                });
            }
            Ok((answers, output(site, last, cancel, cap, timeout)?))
        }
        Site::Remote { remote, dir } => {
            if cancel.load(Ordering::Relaxed) {
                return Err(GitError::Cancelled);
            }
            let every = probes.iter().flat_map(|p| p.iter()).chain(last);
            let cmd = remote_command(|remotes| {
                ssh_wrap(
                    remotes,
                    remote,
                    dir,
                    every,
                    || probed_script(dir, probes, last),
                    || ps_probed_script(dir, probes, last),
                )
            })?;
            let (_, stdout, exit) = start(cmd, true, cancel, Some(timeout), false)?;
            let bytes = collect((stdout, exit), cap)?;
            split_probes(bytes, probes.len())
        }
    }
}

/// Most of one answer a [`Reads`] keeps.
const ANSWER_CAP: usize = 64 * 1024;

/// How long a Remote link that ends in a [`Reads::stream`] has for the
/// reads before it (as Git Changes has for its whole read). The stream
/// itself has no limit, as the local one has none.
const STREAM_PREAMBLE: Duration = Duration::from_secs(30);

/// Reads at one Site where each may need what the one before answered (the
/// push dialog: the branch, then its upstream, then the commits that would
/// go there), so [`output_probed`]'s fixed list cannot carry them. Locally
/// each read is its own git, as [`output`]. On a Remote they share one
/// `ssh`, so the dialog pays one connect, not one per read: its script
/// ([`dialogue_script`]) takes one git command at a time on stdin and
/// answers it on stdout, and ends when stdin closes. Nothing stays behind on
/// the Remote. `timeout` covers each local read, or the whole Remote link.
pub(super) struct Reads<'a> {
    cancel: &'a Arc<AtomicBool>,
    timeout: Duration,
    /// The Remote link's limit. A [`stream`](Self::stream) lifts it: the
    /// reads before it are bounded, the stream is not.
    link_timeout: Duration,
    /// How a Remote link's requests are written.
    requests: Requests,
    at: At,
}

/// How a request's arguments ride to the Remote's script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Requests {
    /// As themselves: a Posix Remote's script reads stdin as bytes.
    Plain,
    /// As base64 of their UTF-8. A Windows Remote's script gets its lines
    /// from PowerShell, which decodes them in the console's code page.
    Base64,
}

enum At {
    Local(Site),
    /// A Remote before its first read: the ssh to start, or why none can.
    Unstarted(Result<Command, GitError>),
    Open(Link),
    /// The link ended: by this failure, which every later read reports
    /// again, or (`None`) handed to a stream.
    Closed(Option<GitError>),
}

struct Link {
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    exit: Option<Exit>,
}
impl Link {
    fn send(&mut self, request: &str) -> Result<(), GitError> {
        let sent = match &mut self.stdin {
            Some(pipe) => pipe
                .write_all(request.as_bytes())
                .and_then(|_| pipe.flush()),
            None => return Err(GitError::Io(CLOSED.into())),
        };
        // A closed pipe: the shell there is gone. Its exit says why.
        sent.map_err(|_| self.fail())
    }
    /// The next frame (at most `cap` bytes), or the link's failure.
    fn answer(&mut self, cap: usize) -> Result<Option<String>, GitError> {
        frame(&self.raw(cap)?)
    }
    /// The next frame's bytes, its NUL taken off.
    fn raw(&mut self, cap: usize) -> Result<Vec<u8>, GitError> {
        let mut bytes = Vec::new();
        let read = (&mut self.stdout)
            .take(cap as u64 + 1)
            .read_until(0, &mut bytes);
        match read {
            Ok(_) if bytes.last() == Some(&0) => {
                bytes.pop();
                Ok(bytes)
            }
            Ok(_) if bytes.len() > cap => Err(GitError::TooLarge),
            _ => Err(self.fail()),
        }
    }
    /// Why the link ended: ssh's or the shell's own verdict, else a reply
    /// that did not parse.
    fn fail(&mut self) -> GitError {
        self.stdin = None;
        match self.exit.take().map(Exit::finish) {
            Some(Err(e)) => e,
            Some(Ok(())) => garbled(),
            None => GitError::Io(CLOSED.into()),
        }
    }
}

const CLOSED: &str = "The link to the Remote is already closed";

impl<'a> Reads<'a> {
    pub(super) fn new(site: &Site, cancel: &'a Arc<AtomicBool>, timeout: Duration) -> Self {
        Self {
            link_timeout: timeout,
            ..Self::streaming(site, cancel, timeout)
        }
    }
    /// Reads that end in a [`stream`](Self::stream): `timeout` covers each
    /// local read; on a Remote the reads before the stream share
    /// [`STREAM_PREAMBLE`], and the stream has no limit (the local stream
    /// has none either). A dead link still ends by itself (`KEEP_ALIVE`),
    /// and cancel ends it.
    pub(super) fn streaming(site: &Site, cancel: &'a Arc<AtomicBool>, timeout: Duration) -> Self {
        let mut requests = Requests::Plain;
        let at = match site {
            Site::Local(_) => At::Local(site.clone()),
            Site::Remote { remote, dir } => At::Unstarted(remote_command(|remotes| {
                let windows = crate::remote::find(remotes, remote)
                    .is_ok_and(|r| r.shell != crate::remote::RemoteShell::Posix);
                if windows {
                    requests = Requests::Base64;
                }
                let none: [&str; 0] = [];
                ssh_wrap(
                    remotes,
                    remote,
                    dir,
                    &none,
                    || dialogue_script(dir),
                    || ps_dialogue_script(dir),
                )
            })),
        };
        Self {
            cancel,
            timeout,
            link_timeout: STREAM_PREAMBLE,
            requests,
            at,
        }
    }
    /// A Remote's reads over `cmd` instead of ssh: a local `sh` in tests.
    #[cfg(test)]
    pub(super) fn over(cmd: Command, cancel: &'a Arc<AtomicBool>, timeout: Duration) -> Self {
        Self {
            cancel,
            timeout,
            link_timeout: timeout,
            requests: Requests::Plain,
            at: At::Unstarted(Ok(piped(cmd))),
        }
    }
    /// [`over`](Self::over) for the Windows script: a local PowerShell.
    #[cfg(test)]
    fn over_windows(cmd: Command, cancel: &'a Arc<AtomicBool>, timeout: Duration) -> Self {
        Self {
            requests: Requests::Base64,
            ..Self::over(cmd, cancel, timeout)
        }
    }
    /// [`over`](Self::over), ending in a stream, as [`streaming`](Self::streaming).
    #[cfg(test)]
    pub(super) fn streaming_over(
        cmd: Command,
        cancel: &'a Arc<AtomicBool>,
        timeout: Duration,
    ) -> Self {
        Self {
            link_timeout: STREAM_PREAMBLE,
            ..Self::over(cmd, cancel, timeout)
        }
    }
    fn link(&mut self) -> Result<&mut Link, GitError> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(GitError::Cancelled);
        }
        if matches!(self.at, At::Unstarted(_)) {
            let At::Unstarted(cmd) = std::mem::replace(&mut self.at, At::Closed(None)) else {
                unreachable!()
            };
            let timeout = Some(self.link_timeout);
            match cmd.and_then(|cmd| start(cmd, true, self.cancel, timeout, true)) {
                Ok((stdin, stdout, exit)) => {
                    self.at = At::Open(Link {
                        stdin,
                        stdout: BufReader::new(stdout),
                        exit: Some(exit),
                    })
                }
                Err(e) => self.at = At::Closed(Some(e)),
            }
        }
        match &mut self.at {
            At::Open(link) => Ok(link),
            At::Closed(Some(e)) => Err(e.clone()),
            _ => Err(GitError::Io(CLOSED.into())),
        }
    }
    /// Run `send` on the link; a failure closes it for good.
    fn over_link<T>(
        &mut self,
        send: impl FnOnce(&mut Link) -> Result<T, GitError>,
    ) -> Result<T, GitError> {
        let answer = self.link().and_then(send);
        if let Err(e) = &answer
            && matches!(self.at, At::Open(_))
        {
            self.at = At::Closed(Some(e.clone()));
        }
        answer
    }
    /// The failure that ended a Remote link, if one did. A caller that let
    /// some reads fail quietly (a probe's "no") asks this after them, so a
    /// dead link is never taken for git's answer. Always `Ok` locally.
    pub(super) fn alive(&self) -> Result<(), GitError> {
        match &self.at {
            At::Closed(Some(e)) => Err(e.clone()),
            _ => Ok(()),
        }
    }
    /// A read answered with its trimmed stdout, which must be text, or
    /// `None` when git exited non-zero (its stderr is dropped, as a probe's
    /// is). An `Err` is never git's answer: the link, the shell there, a
    /// cancel or a timeout ended the read, and it says so.
    pub(super) fn ask(&mut self, args: &[&str]) -> Result<Option<String>, GitError> {
        self.ask_up_to(args, ANSWER_CAP)
    }
    /// [`ask`](Self::ask), keeping at most `cap` bytes of the answer.
    pub(super) fn ask_up_to(
        &mut self,
        args: &[&str],
        cap: usize,
    ) -> Result<Option<String>, GitError> {
        if let At::Local(site) = &self.at {
            return match output(site, args, self.cancel, cap, self.timeout) {
                Ok(out) => Ok(Some(String::from_utf8_lossy(&out).trim().to_owned())),
                Err(GitError::Failed(_)) => Ok(None),
                Err(e) => Err(e),
            };
        }
        let request = request(b'p', args, self.requests)?;
        self.over_link(|link| link.send(&request).and_then(|_| link.answer(cap)))
    }
    /// A read whose failure keeps git's own text on both Sites: a Remote
    /// answers it with stdout and stderr together, so it is for a check
    /// whose success prints nothing on stderr (`rev-parse --git-dir`).
    /// Tells "not a repository" from no git there or a refused directory.
    pub(super) fn check(&mut self, args: &[&str]) -> Result<String, GitError> {
        if let At::Local(site) = &self.at {
            return output(site, args, self.cancel, ANSWER_CAP, self.timeout)
                .map(|b| String::from_utf8_lossy(&b).trim().to_owned());
        }
        let request = request(b'e', args, self.requests)?;
        let bytes =
            self.over_link(|link| link.send(&request).and_then(|_| link.raw(ANSWER_CAP)))?;
        let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_owned();
        match bytes.split_first() {
            Some((b'0', out)) => Ok(text(out)),
            Some((b'2', err)) => Err(GitError::Failed(text(err))),
            _ => Err(garbled()),
        }
    }
    /// A read as [`output`] gives it: locally exactly that, git's stderr
    /// and all. On a Remote it is an [`ask`](Self::ask): trimmed text, and
    /// a non-zero exit is `Failed` with no text (a probe's stderr is
    /// dropped).
    pub(super) fn read(&mut self, args: &[&str], cap: usize) -> Result<Vec<u8>, GitError> {
        if let At::Local(site) = &self.at {
            return output(site, args, self.cancel, cap, self.timeout);
        }
        match self.ask_up_to(args, cap)? {
            Some(text) => Ok(text.into_bytes()),
            None => Err(GitError::Failed(String::new())),
        }
    }
    /// The last read, streamed: its stdout as it comes and its exit, as
    /// [`spawn`] hands them over (with no timeout, as the History log runs
    /// locally). Bound what you read; the caller owns the cap.
    pub(super) fn stream(
        mut self,
        args: &[&str],
    ) -> Result<(BufReader<ChildStdout>, Exit), GitError> {
        if let At::Local(site) = &self.at {
            let (stdout, exit) = spawn(site, args, self.cancel, None)?;
            return Ok((BufReader::new(stdout), exit));
        }
        let request = request(b'x', args, self.requests)?;
        self.over_link(|link| link.send(&request))?;
        let At::Open(mut link) = std::mem::replace(&mut self.at, At::Closed(None)) else {
            return Err(GitError::Io(CLOSED.into()));
        };
        link.stdin = None;
        let exit = link
            .exit
            .take()
            .ok_or_else(|| GitError::Io(CLOSED.into()))?;
        // The reads before it were bounded; the stream is not.
        exit.lift.store(true, Ordering::Relaxed);
        Ok((link.stdout, exit))
    }
    /// The last read: all of its stdout (at most `cap` bytes kept), failing
    /// with git's stderr, as [`output`].
    pub(super) fn last(mut self, args: &[&str], cap: usize) -> Result<Vec<u8>, GitError> {
        if let At::Local(site) = &self.at {
            return output(site, args, self.cancel, cap, self.timeout);
        }
        let request = request(b'x', args, self.requests)?;
        let link = self.link()?;
        link.send(&request)?;
        link.stdin = None;
        let drained = drain(&mut link.stdout, cap, true);
        let overflow = drained.as_ref().is_ok_and(|(_, overflow)| *overflow);
        if let Some(exit) = link.exit.take() {
            if overflow {
                return Err(exit.too_large());
            }
            exit.finish()?;
        }
        let (bytes, overflow) = drained.map_err(|e| GitError::Io(e.to_string()))?;
        if overflow {
            return Err(GitError::TooLarge);
        }
        Ok(bytes)
    }
}

/// The Remote script behind [`Reads`]: into `dir` with the read
/// environment, then one request at a time from stdin, as [`request`]
/// writes them. A probe (`p`) answers as [`probed_script`]'s do, its stderr
/// dropped; a check (`e`) keeps stderr with stdout and fails as `2<text>`;
/// the last (`x`) is exec'd as a plain read. Git's stdin is
/// `/dev/null`, so no command can eat the requests behind it. EOF ends it.
pub(super) fn dialogue_script(dir: &str) -> String {
    let mut s = script_head(dir, Access::Read);
    s.push_str(concat!(
        "while IFS= read -r op; do\n",
        "set --\n",
        "while IFS= read -r a && [ \"$a\" != . ]; do set -- \"$@\" \"${a#:}\"; done\n",
        "if [ \"$op\" = x ]; then exec git --no-pager \"$@\" </dev/null; fi\n",
        "if [ \"$op\" = e ]; then if o=$(git --no-pager \"$@\" 2>&1 </dev/null); ",
        "then printf '0%s\\0' \"$o\"; else printf '2%s\\0' \"$o\"; fi; continue; fi\n",
        "if o=$(git --no-pager \"$@\" 2>/dev/null </dev/null); ",
        "then printf '0%s\\0' \"$o\"; else printf '1\\0'; fi\n",
        "done\n",
    ));
    s
}

/// One request to [`dialogue_script`] or [`ps_dialogue_script`]: `op` on a
/// line, each argument on its own line behind a `:` (so an empty one
/// survives), then `.`. An argument cannot hold a line break or a NUL; none
/// of the dialog's do.
fn request(op: u8, args: &[&str], form: Requests) -> Result<String, GitError> {
    use base64::Engine as _;
    let mut s = format!("{}\n", op as char);
    for a in args {
        if a.contains(['\n', '\0']) {
            return Err(GitError::Site(
                "a Git argument for a Remote holds a line break or a NUL".into(),
            ));
        }
        s.push(':');
        match form {
            Requests::Plain => s.push_str(a),
            Requests::Base64 => {
                s.push_str(&base64::engine::general_purpose::STANDARD.encode(a.as_bytes()))
            }
        }
        s.push('\n');
    }
    s.push_str(".\n");
    Ok(s)
}

/// Worker-only write: run `git <args>`, feeding `stdin` if any. Returns
/// stdout then stderr, trimmed; a non-zero exit is `Failed` with the same
/// text, since hooks and "nothing to commit" print to stdout (`Ssh` for
/// ssh's own exit 255 on a Remote).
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
        drain(out, WRITE_OUTPUT_CAP, false)
            .map(|(b, _)| b)
            .unwrap_or_default()
    });
    let stderr = std::thread::spawn(move || {
        drain(err, WRITE_OUTPUT_CAP, false)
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
        let ssh = matches!(site, Site::Remote { .. });
        Err(failed(status.code(), ssh, text))
    }
}

/// The script a write of `args` runs in `dir` on a Remote, for the write
/// shapes' table in `commit`.
#[cfg(test)]
pub(super) fn write_script(dir: &str, args: &[&str]) -> String {
    remote_script(dir, args, Access::Write)
}

/// Whether a read of `args` in `dir` can be sent to a Remote whose target is
/// `target` and whose shell is `shell`.
#[cfg(test)]
pub(super) fn sendable(
    shell: crate::remote::RemoteShell,
    target: &str,
    dir: &str,
    args: &[&str],
) -> bool {
    let remotes = [crate::remote::Remote {
        name: "box".into(),
        target: target.into(),
        shell,
        base: String::new(),
        dirs: Default::default(),
    }];
    ssh_argv(&remotes, "box", dir, args, Access::Read).is_ok()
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

    /// A read past its cap is ended there, not drained to its end: an
    /// endless writer comes back as `TooLarge` at once, not at the timeout
    /// and not as the kill's `Cancelled`, and the caller's cancel flag is
    /// left alone. The same for the last read over a [`Reads`] link.
    #[test]
    fn a_read_past_its_cap_is_ended_at_once() {
        let have_sh = Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !have_sh {
            eprintln!("skipped: no sh");
            return;
        }
        let endless = || {
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                "while :; do echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done",
            ]);
            cmd
        };
        let never = flag(false);
        let begun = Instant::now();
        let (_, stdout, exit) = start(
            piped(endless()),
            false,
            &never,
            Some(Duration::from_secs(20)),
            false,
        )
        .unwrap();
        assert_eq!(collect((stdout, exit), 64 * 1024), Err(GitError::TooLarge));
        let reads = Reads::over(endless(), &never, Duration::from_secs(20));
        assert_eq!(reads.last(&["log"], 64 * 1024), Err(GitError::TooLarge));
        assert!(
            begun.elapsed() < Duration::from_secs(10),
            "{:?}",
            begun.elapsed()
        );
        assert!(
            !never.load(Ordering::Relaxed),
            "the caller's flag is untouched"
        );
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

    /// The argv is `remote_browse::ssh_args` for the Remote's target, plus
    /// the keep-alive pair, around the `posix_line` wrap; the name resolves
    /// without case.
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
        assert_eq!(argv, git_ssh_args("me@box", line.clone()));
        assert_eq!(
            argv[..11],
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=8",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                "me@box"
            ]
        );
        assert_eq!(argv.len(), 12, "the script is one word");
        assert_eq!(argv[11], line);
        // The browser and the probe keep their own flags.
        assert!(
            !crate::remote_browse::ssh_args("me@box", line)
                .iter()
                .any(|a| a.starts_with("ServerAlive"))
        );
    }

    /// What the builder refuses, each as `GitError::Site` with nothing
    /// started: a deleted Remote, a NUL, a line too long.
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
        let past = local_line_len(&git_ssh_args("me@box", line));
        assert!(past > LOCAL_LINE_CAP, "{past}");
        assert!(refused(&posix, "box", "~/app", &["commit", "-m", &m]).contains("too long"));
        // The old 100 KiB cap let a 40 KB message through to a spawn failure.
        let big = "m".repeat(40_000);
        assert!(refused(&posix, "box", "~/app", &["commit", "-m", &big]).contains("too long"));
    }

    /// Under `cfg(test)` a Remote Site never reaches `ssh` (or the settings
    /// file): spawn, output, write and `Reads` all refuse, and each refusal
    /// counts.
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
        assert_eq!(
            output_probed(
                &site,
                &[&["rev-parse"]],
                &["status"],
                &flag(false),
                1024,
                Duration::from_secs(1)
            )
            .map(|_| ()),
            under_test
        );
        let never = flag(false);
        let mut reads = Reads::new(&site, &never, Duration::from_secs(1));
        assert_eq!(reads.ask(&["symbolic-ref", "HEAD"]).map(|_| ()), under_test);
        assert_eq!(crate::remote_probe::refused(), before + 5);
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

    /// Over ssh, exit 255 is ssh's own failure and keeps its text as is;
    /// any other failure, and every local one, is git's.
    #[test]
    fn exit_255_over_ssh_is_ssh_failing() {
        let refused = b"ssh: connect to host box port 22: Connection refused\r\n";
        assert_eq!(
            verdict(Some(255), false, true, refused),
            Err(GitError::Ssh(
                "ssh: connect to host box port 22: Connection refused".into()
            ))
        );
        let not_repo = b"fatal: not a git repository\n";
        assert_eq!(
            verdict(Some(128), false, true, not_repo),
            Err(GitError::Failed("fatal: not a git repository".into()))
        );
        assert_eq!(
            verdict(Some(255), false, false, b"x"),
            Err(GitError::Failed("x".into()))
        );
        assert_eq!(verdict(Some(0), true, true, b"warning"), Ok(()));
        assert_eq!(
            GitError::Ssh(String::new()).to_string(),
            "ssh failed and printed nothing"
        );
    }

    /// The probed script as exact text: one frame per probe, stderr dropped,
    /// then `last` exec'd as a plain read.
    #[test]
    fn the_probed_script_frames_each_probe_then_execs_the_read() {
        assert_eq!(
            probed_script(
                "~/app",
                &[&["rev-parse", "-q", "--verify", "MERGE_HEAD"]],
                &["status", "-z"]
            ),
            "cd -- \"$HOME\"/'app' || exit 1\n\
             export GIT_TERMINAL_PROMPT=0\n\
             export GIT_OPTIONAL_LOCKS=0\n\
             if o=$(git --no-pager 'rev-parse' '-q' '--verify' 'MERGE_HEAD' 2>/dev/null); \
             then printf '0%s\\0' \"$o\"; else printf '1\\0'; fi\n\
             exec git --no-pager 'status' '-z'\n"
        );
        // Every argument of every probe gets the NUL check.
        let posix = remotes(RemoteShell::Posix);
        let every = [&["rev-parse", "a\0b"][..], &["status"]];
        let refused = ssh_wrap(
            &posix,
            "box",
            "~/app",
            every.iter().flat_map(|p| p.iter()),
            String::new,
            String::new,
        );
        assert!(matches!(refused, Err(GitError::Site(why)) if why.contains("NUL")));
    }

    /// The probed script run by a real `sh` with `git` as a shell function:
    /// a probe's stdout comes back trimmed and its stderr is gone, a
    /// failing probe is `None`, and the last read's bytes (NULs and all)
    /// follow untouched. Skips when `sh` is not on PATH.
    #[test]
    fn a_real_sh_frames_the_probes() {
        let have_sh = Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !have_sh {
            eprintln!("skipped: no sh");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let fake = "git() { shift; case \"$1\" in \
            yes) printf 'out put\\n\\n'; echo noise >&2 ;; \
            no) echo nope >&2; return 1 ;; \
            last) printf 'x\\0y z\\0' ;; esac; }\n";
        let script = probed_script("~", &[&["yes"], &["no"], &["yes"]], &["last"]);
        let script = format!("{fake}{}", script.replace("exec git", "git"));
        let out = Command::new("sh")
            .args(["-c", &crate::remote::posix_line(&script)])
            .env("HOME", home.path().to_string_lossy().replace('\\', "/"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let (answers, rest) = split_probes(out.stdout, 3).unwrap();
        assert_eq!(
            answers,
            [Some("out put".to_owned()), None, Some("out put".to_owned())]
        );
        assert_eq!(rest, b"x\0y z\0");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "");
    }

    /// Anything in front of the frames, such as an rc file's greeting, is
    /// an error that says so; it is never skipped over.
    #[test]
    fn a_reply_with_noise_in_front_is_refused() {
        let garbled = |bytes: &[u8], n| match split_probes(bytes.to_vec(), n) {
            Err(GitError::Io(why)) => assert!(why.contains("startup file"), "{why}"),
            other => panic!("{other:?}"),
        };
        garbled(b"Welcome to box!\n0main\0status", 1);
        garbled(b"0main", 1);
        garbled(b"1x\0", 1);
        garbled(b"", 1);
        assert_eq!(
            split_probes(b"0main\x001\0# branch\0".to_vec(), 2).unwrap(),
            (vec![Some("main".to_owned()), None], b"# branch\0".to_vec())
        );
        assert_eq!(
            split_probes(b"raw".to_vec(), 0).unwrap(),
            (vec![], b"raw".to_vec())
        );
    }

    /// Locally each probe is its own git, with the same answers a Remote
    /// gives: trimmed stdout, or `None` for a non-zero exit.
    #[test]
    fn local_probes_answer_like_remote_ones() {
        let (repo, _) = big_blob();
        let dir = repo.path();
        git(dir, &["config", "user.name", "T"]);
        git(dir, &["config", "user.email", "t@example.test"]);
        git(
            dir,
            &["commit", "--allow-empty", "-m", "c", "--no-gpg-sign"],
        );
        let (answers, last) = output_probed(
            &local(&repo),
            &[
                &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
                &["rev-parse", "--abbrev-ref", "HEAD"],
            ],
            &["status", "--porcelain=v2", "-z", "--branch"],
            &flag(false),
            1 << 20,
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(answers, [None, Some("main".to_owned())]);
        assert!(String::from_utf8_lossy(&last).contains("# branch.head main"));
        let not_repo = tempfile::tempdir().unwrap();
        let read = output_probed(
            &Site::Local(not_repo.path().into()),
            &[&["rev-parse", "HEAD"]],
            &["status"],
            &flag(false),
            1024,
            Duration::from_secs(30),
        );
        assert!(matches!(read, Err(GitError::Failed(_))), "{read:?}");
    }

    /// The script behind `Reads` and the requests it reads, as exact text.
    #[test]
    fn the_dialogue_script_and_its_requests_are_exact_text() {
        assert_eq!(
            dialogue_script("~/my app"),
            "cd -- \"$HOME\"/'my app' || exit 1\n\
             export GIT_TERMINAL_PROMPT=0\n\
             export GIT_OPTIONAL_LOCKS=0\n\
             while IFS= read -r op; do\n\
             set --\n\
             while IFS= read -r a && [ \"$a\" != . ]; do set -- \"$@\" \"${a#:}\"; done\n\
             if [ \"$op\" = x ]; then exec git --no-pager \"$@\" </dev/null; fi\n\
             if [ \"$op\" = e ]; then if o=$(git --no-pager \"$@\" 2>&1 </dev/null); \
             then printf '0%s\\0' \"$o\"; else printf '2%s\\0' \"$o\"; fi; continue; fi\n\
             if o=$(git --no-pager \"$@\" 2>/dev/null </dev/null); \
             then printf '0%s\\0' \"$o\"; else printf '1\\0'; fi\n\
             done\n"
        );
        assert_eq!(
            request(
                b'p',
                &["rev-parse", "--verify", "-q", "refs/remotes/origin/it's"],
                Requests::Plain
            )
            .unwrap(),
            "p\n:rev-parse\n:--verify\n:-q\n:refs/remotes/origin/it's\n.\n"
        );
        // An empty argument and one that is just a dot both survive.
        assert_eq!(
            request(b'x', &["", "."], Requests::Plain).unwrap(),
            "x\n:\n:.\n.\n"
        );
        // A Windows Remote's arguments are base64 of their UTF-8, so the
        // console's code page there never touches them.
        assert_eq!(
            request(b'e', &["", ".", "é x"], Requests::Base64).unwrap(),
            "e\n:\n:Lg==\n:w6kgeA==\n.\n"
        );
        for form in [Requests::Plain, Requests::Base64] {
            for bad in ["a\nb", "a\0b"] {
                assert!(matches!(
                    request(b'p', &[bad], form),
                    Err(GitError::Site(_))
                ));
            }
        }
    }

    /// `Reads` over a real `sh` running the dialogue script, `git` swapped
    /// for a shell function: each read gets its arguments intact (empty,
    /// spaced, quoted, a leading dash), its stdout trimmed and its stderr
    /// gone; a read git answers no to is `None`; a later read can use an
    /// earlier answer; the last read's bytes come back untouched, or its
    /// stderr when it fails. A shell that prints first, a directory that is
    /// not there, an answer past the cap, or a shell that dies between
    /// requests fails the read with why, never as a `None`. Skips when `sh`
    /// is not on PATH.
    #[test]
    fn a_real_sh_answers_reads_one_at_a_time() {
        let have_sh = Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !have_sh {
            eprintln!("skipped: no sh");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let fake = "git() { shift; case \"$1\" in \
            args) shift; printf '[%s]' \"$@\"; echo noise >&2 ;; \
            branch) printf 'main\\n\\n' ;; \
            upstream) [ \"$2\" = refs/heads/main ] && printf 'origin' ;; \
            no) echo nope >&2; return 1 ;; \
            log) printf 'a\\0b c\\0' ;; \
            bad) echo 'fatal: bad revision' >&2; return 128 ;; \
            big) printf '%070000d' 0 ;; \
            die) (sleep 0.2; echo 'the shell there went away' >&3; kill $$) >/dev/null & \
                printf 'bye' ;; esac; }\n";
        let exec = "exec git --no-pager \"$@\" </dev/null; fi";
        let never = flag(false);
        let over = |dir: &str, before: &str| {
            let script = dialogue_script(dir).replace(exec, "git --no-pager \"$@\"; exit $?; fi");
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                &crate::remote::posix_line(&format!("{before}{fake}{script}")),
            ])
            .env("HOME", home.path().to_string_lossy().replace('\\', "/"));
            Reads::over(cmd, &never, Duration::from_secs(30))
        };
        let answer = |reads: &mut Reads, args: &[&str]| reads.ask(args).unwrap().unwrap();
        let mut reads = over("~", "");
        assert_eq!(
            answer(&mut reads, &["args", "", "-x y", "it's \"so\"", "."]),
            "[][-x y][it's \"so\"][.]"
        );
        let branch = answer(&mut reads, &["branch"]);
        assert_eq!(branch, "main");
        let local = format!("refs/heads/{branch}");
        assert_eq!(answer(&mut reads, &["upstream", &local]), "origin");
        assert_eq!(reads.ask(&["no"]), Ok(None), "git answered no");
        assert_eq!(reads.last(&["log"], 1024).unwrap(), b"a\0b c\0");
        let mut reads = over("~", "");
        answer(&mut reads, &["branch"]);
        assert_eq!(
            reads.last(&["bad"], 1024),
            Err(GitError::Failed("fatal: bad revision".into()))
        );
        assert_eq!(over("~", "").last(&["log"], 3), Err(GitError::TooLarge));
        let mut noisy = over("~", "echo 'Welcome to box!'\n");
        assert!(
            matches!(noisy.ask(&["branch"]), Err(GitError::Io(why)) if why.contains("startup file"))
        );
        // Every later read says the same, never "no".
        assert!(
            matches!(noisy.ask(&["branch"]), Err(GitError::Io(why)) if why.contains("startup file"))
        );
        assert!(matches!(noisy.alive(), Err(GitError::Io(why)) if why.contains("startup file")));
        // A missing directory is the shell's failure, never a "no".
        let gone = over("~/not here", "").ask(&["branch"]);
        assert!(
            matches!(&gone, Err(GitError::Failed(why)) if why.contains("not here")),
            "{gone:?}"
        );
        // An answer past the cap ends the link.
        let mut big = over("~", "");
        assert_eq!(big.ask(&["big"]), Err(GitError::TooLarge));
        assert_eq!(
            big.ask(&["branch"]),
            Err(GitError::TooLarge),
            "and says so again"
        );
        // The shell dies between two requests: the next read is its
        // failure, with what it printed, not an answer.
        let mut dying = over("~", "exec 3>&2\n");
        assert_eq!(answer(&mut dying, &["die"]), "bye");
        std::thread::sleep(Duration::from_millis(1500));
        let dead = dying.ask(&["branch"]);
        assert!(
            matches!(&dead, Err(GitError::Failed(why)) if why.contains("went away")),
            "{dead:?}"
        );
    }

    // -----------------------------------------------------------------------
    // A Windows Remote: the PowerShell scripts
    // -----------------------------------------------------------------------

    const PS_FLAGS: [&str; 3] = ["-NoLogo", "-NoProfile", "-NonInteractive"];

    /// A PowerShell on this PC (5.1 first: it is what a Windows Remote has
    /// for certain), or `None`.
    fn powershell() -> Option<&'static str> {
        ["powershell", "pwsh"].into_iter().find(|exe| {
            Command::new(exe)
                .args(PS_FLAGS)
                .args(["-Command", "exit 0"])
                .status()
                .is_ok_and(|s| s.success())
        })
    }

    /// `script` as a Windows Remote runs it, minus the ssh.
    fn ps_command(exe: &str, script: &str) -> Command {
        let mut cmd = Command::new(exe);
        cmd.args(PS_FLAGS)
            .args(["-EncodedCommand", &crate::remote::utf16le_b64(script)]);
        cmd
    }

    /// A repository in a folder whose name holds a space and a quote.
    fn odd_repo() -> (tempfile::TempDir, PathBuf, String) {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("it's my app");
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-b", "main"]);
        let text = dir.to_string_lossy().into_owned();
        (home, dir, text)
    }

    /// What each Windows script adds to the shared head, as exact text: the
    /// directory (home through `$HOME`), the read environment, and every
    /// argument quoted once as a PowerShell string.
    #[test]
    fn the_windows_scripts_carry_the_directory_and_arguments_as_strings() {
        let tail = |script: String, head: &str| {
            script
                .strip_prefix(head)
                .unwrap_or_else(|| panic!("{script}"))
                .to_owned()
        };
        let read = ps_head("~/my app", Access::Read);
        let write = ps_head(r"C:\code\it's", Access::Write);
        assert!(read.contains("\n$d=(Join-Path $HOME 'my app')\n"), "{read}");
        assert!(write.contains("\n$d='C:\\code\\it''s'\n"), "{write}");
        assert!(ps_head("~", Access::Read).contains("\n$d=$HOME\n"));
        assert!(read.contains("$i.EnvironmentVariables['GIT_TERMINAL_PROMPT']='0'"));
        assert!(write.contains("$i.EnvironmentVariables['GIT_TERMINAL_PROMPT']='0'"));
        let locks = "$i.EnvironmentVariables['GIT_OPTIONAL_LOCKS']='0'";
        assert!(read.contains(locks) && !write.contains(locks));
        assert_eq!(
            tail(
                ps_remote_script(
                    r"C:\code\it's",
                    &["commit", "-m", "Fix it's \"quoted\"\n\nBody $HOME `x`\n"],
                    Access::Write
                ),
                &write
            ),
            "$p=[Diagnostics.Process]::Start((info @('commit','-m','Fix it''s \"quoted\"\n\nBody $HOME `x`\n')))\n\
             $p.WaitForExit()\n\
             [Environment]::Exit($p.ExitCode)\n"
        );
        assert_eq!(
            tail(
                ps_probed_script(
                    "~/my app",
                    &[&["rev-parse", "-q", "--verify", "MERGE_HEAD"], &[]],
                    &["status", "-z"]
                ),
                &format!("{read}{PS_FRAMES}")
            ),
            "probe @('rev-parse','-q','--verify','MERGE_HEAD') $false\n\
             probe @() $false\n\
             last @('status','-z')\n"
        );
        assert_eq!(
            ps_dialogue_script("~/my app"),
            format!("{read}{PS_FRAMES}{PS_DIALOGUE}")
        );
    }

    /// A Windows Remote's argv is the same `ssh` around `remote_line`'s
    /// PowerShell wrap, for both PowerShells; a line past what its login
    /// shell takes is refused before anything starts.
    #[test]
    fn a_windows_remote_site_is_one_ssh_with_the_encoded_script() {
        let args = ["status", "-z"];
        for (shell, exe) in [
            (RemoteShell::WindowsPowerShell, "powershell"),
            (RemoteShell::Pwsh, "pwsh"),
        ] {
            let argv = ssh_argv(&remotes(shell), "box", r"C:\app", &args, Access::Read).unwrap();
            let line = format!(
                "{exe} -NoLogo -NoProfile -NonInteractive -EncodedCommand {}",
                crate::remote::utf16le_b64(&ps_remote_script(r"C:\app", &args, Access::Read))
            );
            assert_eq!(argv, git_ssh_args("me@box", line));
            assert!(argv[11].len() <= crate::remote::WINDOWS_LINE_CAP);
            // A commit message that fits goes; one past the cap does not.
            let commit = |n: usize| {
                let m = "m".repeat(n);
                ssh_argv(
                    &remotes(shell),
                    "box",
                    r"C:\app",
                    &["commit", "-m", &m],
                    Access::Write,
                )
            };
            assert!(commit(1500).is_ok());
            assert!(
                matches!(commit(4000), Err(GitError::Site(why)) if why.contains("Windows Remote")),
            );
        }
        // The longest script, the dialogue, goes with a long directory.
        let long = format!(r"C:\{}", "d".repeat(260));
        let none: [&str; 0] = [];
        let argv = ssh_wrap(
            &remotes(RemoteShell::WindowsPowerShell),
            "box",
            &long,
            &none,
            || unreachable!(),
            || ps_dialogue_script(&long),
        );
        assert!(argv.is_ok(), "{argv:?}");
    }

    /// The Windows script run by a real PowerShell against a real `git`:
    /// it lands in a directory with a space and a quote, every argument
    /// arrives as itself, the environment is the read's or the write's,
    /// stdin reaches git as bytes, and git's exit and stderr come back as
    /// its own. Skips when no PowerShell is on PATH.
    #[test]
    fn a_real_powershell_hands_git_every_argument_intact() {
        let Some(exe) = powershell() else {
            eprintln!("skipped: no PowerShell");
            return;
        };
        let (_home, dir, text) = odd_repo();
        let odd = [
            "",
            "two words",
            "say \"hi\"",
            "it's",
            "trail\\",
            "trail space\\",
            "q\\\"mix",
            "\\\\\"",
            "*",
            "%PATH%",
            "$HOME",
            "a^b&c|d",
            "`tick",
            "tab\there",
            "line\nbreak",
            "slash then break\\\n",
            "é 日本",
            "-m",
            "{0}",
        ];
        let mut args = vec!["rev-parse", "--sq-quote"];
        args.extend(odd);
        let direct = Command::new("git")
            .current_dir(&dir)
            .args(&args)
            .output()
            .unwrap();
        assert!(direct.status.success() && !direct.stdout.is_empty());
        let env = [
            "-c",
            "alias.env=!echo \"$GIT_TERMINAL_PROMPT/${GIT_OPTIONAL_LOCKS-unset}\"",
            "env",
        ];
        for (access, locks) in [(Access::Read, "0/0"), (Access::Write, "0/unset")] {
            let run = |args: &[&str]| {
                ps_command(exe, &ps_remote_script(&text, args, access))
                    .stdin(Stdio::null())
                    .output()
                    .unwrap()
            };
            let out = run(&args);
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&direct.stdout)
            );
            assert!(out.stderr.is_empty(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&run(&env).stdout).trim(), locks);
            let top = run(&["rev-parse", "--show-toplevel"]);
            assert!(
                String::from_utf8_lossy(&top.stdout)
                    .trim()
                    .ends_with("/it's my app"),
                "{top:?}"
            );
        }
        // Stdin is git's, byte for byte (a commit's path list rides it).
        let bytes = [0u8, 1, 2, 255, b'\r', b'\n', b'x', 0];
        let hash = |mut cmd: Command| {
            cmd.current_dir(&dir).stdin(Stdio::piped());
            let mut child = piped(cmd).spawn().unwrap();
            child.stdin.take().unwrap().write_all(&bytes).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let stdin_args = ["hash-object", "--stdin"];
        let mut direct = Command::new("git");
        direct.args(stdin_args);
        assert_eq!(
            hash(ps_command(
                exe,
                &ps_remote_script(&text, &stdin_args, Access::Write)
            )),
            hash(direct)
        );
        // Git's failure is git's: its exit code and its stderr.
        let bad = ps_command(
            exe,
            &ps_remote_script(&text, &["rev-parse", "--verify", "nope"], Access::Read),
        )
        .stdin(Stdio::null())
        .output()
        .unwrap();
        assert_eq!(bad.status.code(), Some(128), "{bad:?}");
        assert!(String::from_utf8_lossy(&bad.stderr).contains("fatal"));
        assert!(bad.stdout.is_empty());
        // A directory that is not there fails by name, and git never runs.
        let gone = format!("{text}{}not here", std::path::MAIN_SEPARATOR);
        let gone = ps_command(exe, &ps_remote_script(&gone, &["status"], Access::Read))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(gone.status.code(), Some(1), "{gone:?}");
        assert!(String::from_utf8_lossy(&gone.stderr).contains("not here"));
        assert!(gone.stdout.is_empty());
    }

    /// The Windows probed script run by a real PowerShell and `git`: a
    /// probe's stdout comes back trimmed and its stderr is gone, a failing
    /// probe is `None`, and the last read's bytes (NULs and all) follow
    /// untouched. Skips when no PowerShell is on PATH.
    #[test]
    fn a_real_powershell_frames_the_probes() {
        let Some(exe) = powershell() else {
            eprintln!("skipped: no PowerShell");
            return;
        };
        let (_home, dir, text) = odd_repo();
        std::fs::write(dir.join("x y.txt"), "x").unwrap();
        std::fs::write(dir.join("z.txt"), "z").unwrap();
        let script = ps_probed_script(
            &text,
            &[
                &["rev-parse", "--is-inside-work-tree"],
                &["rev-parse", "--verify", "nope"],
                &["rev-parse", "--sq-quote", "a b", ""],
                // A NUL in an answer is dropped, as `$(...)` drops it on a
                // Posix Remote: it would end the frame early.
                &["ls-files", "-z", "--others"],
            ],
            &["ls-files", "-z", "--others"],
        );
        let out = ps_command(exe, &script)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let (answers, rest) = split_probes(out.stdout, 4).unwrap();
        assert_eq!(
            answers,
            [
                Some("true".to_owned()),
                None,
                Some("'a b' ''".to_owned()),
                Some("x y.txtz.txt".to_owned())
            ]
        );
        assert_eq!(rest, b"x y.txt\0z.txt\0");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "");
    }

    /// `Reads` over a real PowerShell running the Windows dialogue script
    /// against a real `git`: each read gets its arguments intact, a read
    /// git answers no to is `None`, a check keeps git's own failure text,
    /// the last read's bytes come back untouched or its stderr when it
    /// fails, and a directory that is not there fails the read with why.
    /// Skips when no PowerShell is on PATH.
    #[test]
    fn a_real_powershell_answers_reads_one_at_a_time() {
        let Some(exe) = powershell() else {
            eprintln!("skipped: no PowerShell");
            return;
        };
        let (_home, dir, text) = odd_repo();
        std::fs::write(dir.join("x y.txt"), "x").unwrap();
        let never = flag(false);
        let over = |dir: &str| {
            Reads::over_windows(
                ps_command(exe, &ps_dialogue_script(dir)),
                &never,
                Duration::from_secs(60),
            )
        };
        let mut reads = over(&text);
        assert_eq!(
            reads.ask(&[
                "rev-parse",
                "--sq-quote",
                "",
                "-x y",
                "it is \"so\"",
                ".",
                "é"
            ]),
            Ok(Some("'' '-x y' 'it is \"so\"' '.' 'é'".to_owned()))
        );
        assert_eq!(
            reads.ask(&["rev-parse", "--is-inside-work-tree"]),
            Ok(Some("true".to_owned()))
        );
        assert_eq!(reads.ask(&["rev-parse", "--verify", "nope"]), Ok(None));
        assert_eq!(
            reads.check(&["rev-parse", "--is-inside-work-tree"]),
            Ok("true".to_owned())
        );
        let no = reads.check(&["rev-parse", "--verify", "nope"]);
        assert!(
            matches!(&no, Err(GitError::Failed(why)) if why.contains("fatal")),
            "{no:?}"
        );
        assert_eq!(
            reads.last(&["ls-files", "-z", "--others"], 1024).unwrap(),
            b"x y.txt\0"
        );
        let bad = over(&text).last(&["rev-parse", "--verify", "nope"], 1024);
        assert!(
            matches!(&bad, Err(GitError::Failed(why)) if why.contains("fatal")),
            "{bad:?}"
        );
        let gone = format!("{text}{}not here", std::path::MAIN_SEPARATOR);
        let gone = over(&gone).ask(&["status"]);
        assert!(
            matches!(&gone, Err(GitError::Failed(why)) if why.contains("not here")),
            "{gone:?}"
        );
    }

    /// The Windows scripts against a real Windows Remote, through the same
    /// `ssh` argv the app builds. Reads only: nothing on the Remote changes.
    /// `FOREMAN_GIT_DIR` is a repository there. `FOREMAN_GIT_IDENTITY` is a
    /// private key file, for a key `ssh` does not offer by itself. Run by
    /// hand:
    /// `FOREMAN_GIT_TARGET=user@pc FOREMAN_GIT_DIR=C:\code\app cargo test
    /// --target-dir target/agent git_history::git::tests::live_windows_reads
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_windows_reads() {
        let target = std::env::var("FOREMAN_GIT_TARGET").expect("FOREMAN_GIT_TARGET");
        let dir = std::env::var("FOREMAN_GIT_DIR").expect("FOREMAN_GIT_DIR");
        let remotes = [Remote {
            name: "box".into(),
            target,
            shell: RemoteShell::WindowsPowerShell,
            base: String::new(),
            dirs: Default::default(),
        }];
        let ssh = |argv: Vec<String>| {
            let mut cmd = Command::new("ssh");
            if let Ok(key) = std::env::var("FOREMAN_GIT_IDENTITY") {
                cmd.args(["-i", &key, "-o", "IdentitiesOnly=yes"]);
            }
            cmd.args(argv);
            piped(cmd)
        };
        let read = |dir: &str, args: &[&str]| {
            ssh(ssh_argv(&remotes, "box", dir, args, Access::Read).unwrap())
                .stdin(Stdio::null())
                .output()
                .unwrap()
        };
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
        // One read: git's bytes, NULs and all, and nothing on stderr.
        let head = read(&dir, &["rev-parse", "HEAD"]);
        assert!(head.status.success(), "{head:?}");
        let head = text(&head.stdout);
        assert_eq!(head.len(), 40, "{head}");
        let log = read(&dir, &["log", "-1", "--format=%H%x00%s%x00"]);
        assert!(log.stderr.is_empty(), "{log:?}");
        let fields: Vec<&[u8]> = log.stdout.split(|&b| b == 0).collect();
        assert_eq!(text(fields[0]), head);
        assert_eq!(fields.len(), 3, "{log:?}");
        // Every argument arrives as itself.
        let odd = ["", "two words", "say \"hi\"", "trail\\", "é 日本", "a\nb"];
        let mut args = vec!["rev-parse", "--sq-quote"];
        args.extend(odd);
        assert_eq!(
            text(&read(&dir, &args).stdout),
            "'' 'two words' 'say \"hi\"' 'trail\\' 'é 日本' 'a\nb'"
        );
        // Git's failure and a missing directory come back as themselves.
        let bad = read(&dir, &["rev-parse", "--verify", "no-such-ref"]);
        assert_eq!(bad.status.code(), Some(128), "{bad:?}");
        assert!(text(&bad.stderr).contains("fatal"), "{bad:?}");
        let gone = read(&format!(r"{dir}\not here"), &["status"]);
        assert_eq!(gone.status.code(), Some(1), "{gone:?}");
        assert!(text(&gone.stderr).contains("not here"), "{gone:?}");
        // The framed probes, then the status Git Changes reads.
        let probes: [&[&str]; 2] = [
            &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
            &["rev-parse", "--is-inside-work-tree"],
        ];
        let last = ["status", "--porcelain=v2", "-z", "--branch"];
        let every = probes.iter().flat_map(|p| p.iter()).chain(&last);
        let argv = ssh_wrap(&remotes, "box", &dir, every, String::new, || {
            ps_probed_script(&dir, &probes, &last)
        })
        .unwrap();
        let out = ssh(argv).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let (answers, status) = split_probes(out.stdout, 2).unwrap();
        assert_eq!(answers, [None, Some("true".to_owned())]);
        assert!(text(&status).contains("# branch.oid"), "{status:?}");
        // The dialogue: several reads over one ssh.
        let none: [&str; 0] = [];
        let argv = ssh_wrap(&remotes, "box", &dir, &none, String::new, || {
            ps_dialogue_script(&dir)
        })
        .unwrap();
        let never = flag(false);
        let mut reads = Reads::over_windows(ssh(argv), &never, Duration::from_secs(60));
        assert_eq!(reads.ask(&["rev-parse", "HEAD"]), Ok(Some(head.clone())));
        assert_eq!(
            reads.ask(&["rev-parse", "--verify", "no-such-ref"]),
            Ok(None)
        );
        assert_eq!(
            reads.ask(&["rev-parse", "--sq-quote", "", "é 日本"]),
            Ok(Some("'' 'é 日本'".to_owned()))
        );
        assert!(reads.check(&["rev-parse", "--git-dir"]).is_ok());
        let log = reads.last(&["log", "-1", "--format=%H"], 1024).unwrap();
        assert_eq!(text(&log), head);
        // A directory that is not there ends the link with why, at once.
        let gone = format!(r"{dir}\not here");
        let argv = ssh_wrap(&remotes, "box", &gone, &none, String::new, || {
            ps_dialogue_script(&gone)
        })
        .unwrap();
        let asked = Instant::now();
        let gone = Reads::over_windows(ssh(argv), &never, Duration::from_secs(60)).ask(&["status"]);
        assert!(
            matches!(&gone, Err(GitError::Failed(why)) if why.contains("not here")),
            "{gone:?}"
        );
        assert!(
            asked.elapsed() < Duration::from_secs(20),
            "{:?}",
            asked.elapsed()
        );
    }

    /// A stage and a commit on a real Windows Remote, as Git Changes sends
    /// them: the path list on stdin, the message as an argument.
    /// `FOREMAN_GIT_SCRATCH` is a folder there that must NOT exist: the
    /// test makes it, works only inside it, and removes it. Run by hand, as
    /// [`live_windows_reads`].
    #[test]
    #[ignore]
    fn live_windows_writes() {
        let target = std::env::var("FOREMAN_GIT_TARGET").expect("FOREMAN_GIT_TARGET");
        let dir = std::env::var("FOREMAN_GIT_SCRATCH").expect("FOREMAN_GIT_SCRATCH");
        let ssh = || {
            let mut cmd = Command::new("ssh");
            if let Ok(key) = std::env::var("FOREMAN_GIT_IDENTITY") {
                cmd.args(["-i", &key, "-o", "IdentitiesOnly=yes"]);
            }
            cmd
        };
        let shell = |line: String| {
            let out = ssh()
                .args(["-T", "-o", "BatchMode=yes", "--", &target, &line])
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(out.status.success(), "{line}: {out:?}");
        };
        shell(format!(
            "if exist \"{dir}\" (exit 1) else (mkdir \"{dir}\" && git -C \"{dir}\" init -q -b main \
             && echo one> \"{dir}\\a b.txt\" && echo two> \"{dir}\\it's.txt\" && echo no> \"{dir}\\left.txt\")"
        ));
        let remotes = [Remote {
            name: "box".into(),
            target: target.clone(),
            shell: RemoteShell::WindowsPowerShell,
            base: String::new(),
            dirs: Default::default(),
        }];
        let run = |args: &[&str], access, stdin: Option<&str>| {
            let mut cmd = ssh();
            cmd.args(ssh_argv(&remotes, "box", &dir, args, access).unwrap())
                .stdin(if stdin.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                });
            let mut child = piped(cmd).spawn().unwrap();
            if let Some(text) = stdin {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(text.as_bytes())
                    .unwrap();
            }
            child.wait_with_output().unwrap()
        };
        let list = ["--pathspec-from-file=-", "--pathspec-file-nul"];
        let paths = "a b.txt\0it's.txt";
        let message = "Subject with 'single' and \"double\"\n\nBody $HOME `x` %PATH% é\n";
        let verdict = (|| {
            let add = run(
                &[&["--literal-pathspecs", "add"][..], &list].concat(),
                Access::Write,
                Some(paths),
            );
            if !add.status.success() {
                return Err(format!("add: {add:?}"));
            }
            let commit = run(
                &[
                    &[
                        "--literal-pathspecs",
                        "-c",
                        "user.name=Foreman Test",
                        "-c",
                        "user.email=test@example.test",
                        "commit",
                        "--no-gpg-sign",
                        "-m",
                        message,
                        "--only",
                    ][..],
                    &list,
                ]
                .concat(),
                Access::Write,
                Some(paths),
            );
            if !commit.status.success() {
                return Err(format!("commit: {commit:?}"));
            }
            let body = run(&["log", "-1", "--format=%B"], Access::Read, None);
            let tree = run(
                &["ls-tree", "-r", "-z", "--name-only", "HEAD"],
                Access::Read,
                None,
            );
            let left = run(&["status", "--porcelain", "-z"], Access::Read, None);
            Ok((body.stdout, tree.stdout, left.stdout))
        })();
        shell(format!("rmdir /s /q \"{dir}\""));
        let (body, tree, left) = verdict.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body).trim_end(),
            message.trim_end()
        );
        assert_eq!(tree, b"a b.txt\0it's.txt\0");
        assert_eq!(left, b"?? left.txt\0");
    }

    /// A stream lifts its link's deadline: the reads before it are bounded,
    /// the stream is not. Skips without `sh`.
    #[test]
    fn a_lifted_deadline_lets_the_child_run_on() {
        let sleeper = || {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 1"]);
            piped(cmd)
        };
        if Command::new("sh").args(["-c", "true"]).status().is_err() {
            eprintln!("skipped: no sh");
            return;
        }
        let never = flag(false);
        let short = Some(Duration::from_millis(200));
        let (_, _out, exit) = start(sleeper(), false, &never, short, false).unwrap();
        assert_eq!(exit.finish(), Err(GitError::TimedOut));
        let (_, _out, exit) = start(sleeper(), false, &never, short, false).unwrap();
        exit.lift.store(true, Ordering::Relaxed);
        assert_eq!(exit.finish(), Ok(()));
    }
}
