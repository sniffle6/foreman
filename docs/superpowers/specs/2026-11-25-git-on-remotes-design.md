# Git windows on a Remote — design spec

Direction settled with the user 2026-11-25: Git Changes and Git History show
the repository where the work is happening. In a Project with Remote
Sessions that is often the Remote's checkout, not this PC's. The first cut
is Git Changes complete on a Remote: view, the index writes, commit and
push. Decisions tagged *(proposed)* were written into this spec before
being discussed; the user agreed to all of them the same day.

Three small checks were run against one Linux Remote while writing this;
they are under Results. Nothing else here has been run.

## Problem

A Remote Session opens in the Project's folder on the Remote
(`remote::derived_dir`), and the agent there edits that checkout. Git Changes
and Git History are built with the Project's local directory
(`HistoryView::new`, `ChangesView::new` in `src/wm.rs`) and run `git` on this
PC only. So in a Project whose work is on a Remote, both windows show a
checkout nothing is touching, and the changes the agent just made are
invisible. A window that showed the Remote's files but could not commit them
would be worse than none: it looks like the local one and half of it is
dead.

## Decisions

- **A Git window shows one Site: this PC, or one Remote and a directory
  there.** It follows the Site of the last focused terminal in its Project,
  unless it is pinned.
- **A header strip says which Site**, in both windows, on Local too. Same
  look as the launcher's.
- **On a Remote, Git Changes is whole**: the file list, Add to VCS, Mark
  Resolved, Rollback, Commit, Commit and Push, Push, and the Diff window
  opened from it.
- **One seam runs git at a Site.** Everything above it (status parsing, the
  write queue, the push dialog, the diff parser) does not know which PC it
  is talking to.
- **The transport is one `ssh` per git command**, the system `ssh.exe`, with
  the flags `remote_browse::ssh_args` already uses plus
  `ServerAliveInterval=15` and `ServerAliveCountMax=3`, so a silently dead
  link makes ssh exit on its own instead of holding a write, which is never
  killed locally, for hours. No SSH crate, no agent on the Remote, nothing
  installed there.
- **Foreman holds no credentials and forwards none.** A push from a Remote
  uses whatever git on that Remote is set up with. This PC's credential
  helper never travels.
- **Git never prompts and never hangs.** `GIT_TERMINAL_PROMPT=0` and
  `BatchMode=yes`; a failure shows git's or ssh's own text.
- **The Remote's git name and email are the Settings > Remotes row**
  (`src/remote_git.rs`, already built). The Git windows do not write config.

Written in first, then agreed:

- **The Remote command is a wrapped script, not an argv.** Each git argument
  is quoted with the Posix quoting `remote_git` uses, the script is wrapped
  by `remote_browse::remote_line`, and ssh carries one opaque word. A commit
  message rides inside it as an ordinary `-m` argument. The earlier plan was
  "messages over stdin"; that does not work, because `commit --only` already
  uses stdin for the path list (`commit::over_paths`). *(proposed)*
- **No login shell for git.** The probe uses one to find agent CLIs, and it
  prints rc-file noise that the probe filters by marker lines. Git output is
  NUL-separated and parsed whole; noise would corrupt it. Checked on one
  Remote: git and its credential helper both resolve without it.
  *(proposed)*
- **No timer on a Remote.** There is no file watch across ssh. A Remote
  Changes window re-reads when it becomes active (today's no-watch
  behaviour), after each of its own writes, on a Refresh control in the
  strip, and when a Remote Session of that Remote in its Project goes from
  working to idle. *(proposed)*
- **Delete and Add to .gitignore are not offered on a Remote in the first
  cut.** Delete goes to this PC's Recycle Bin (`commit::recycle`) and has no
  undoable equivalent over ssh; ignore edits the file through the local
  filesystem. Both menu items are disabled there with a reason. Show in
  Explorer likewise. *(proposed)*
- **Posix Remotes only in the first cut.** On a Windows Remote the window
  shows the strip and one line saying Git windows do not work on a Windows
  Remote yet. The Windows half of Remote Sessions has never been run, and a
  second quoting dialect doubles the seam for a path with no test machine.
  *(proposed)* Superseded 2026-12-01, once a Windows Remote existed to test
  against: see Windows Remotes below.
- **Git History follows a Site as Git Changes does**: the strip, the pin,
  following the focused terminal, and its reads through the seam. It was
  built last, after the first cut.
- **The pin is saved with the window.** An unpinned window restores to Local
  and moves on the next terminal focus. *(proposed)*
- **The commit panel warns when the Remote has no git name or email**, from
  the last Test, and points at Settings > Remotes. It does not block the
  commit. *(proposed)*

Rejected:

- *A persistent helper process on the Remote* (one long-lived ssh running a
  small command loop). Removes the per-command connect cost, but it is a
  protocol to design, a process to supervise, and a thing that can be left
  running. A Remote "needs nothing from foreman" is a decision of the Remote
  Sessions spec; this would break it for a half-second saving.
- *SSH connection sharing* (`ControlMaster`). Not available in the Windows
  OpenSSH client, which is the transport.
- *Reusing the Session's own ssh connection or Tunnel.* The Session's channel
  is the terminal; multiplexing git over it means parsing the PTY stream. The
  Tunnel points the wrong way and exists per Session.
- *Mounting the Remote's folder* (sshfs, SMB) and running local git on it.
  Needs a driver or a share per Remote, and git over a network filesystem is
  slow and gets file modes and line endings wrong.
- *Showing Local and Remote side by side in one window.* Two file lists, two
  commit panels, and every action needs a "which one" answer.
- *A separate "Remote Git" window kind.* A new Content kind for the same
  screen; the Site is a property of the view, not a different view.
- *Read-only on a Remote.* The user's call: a Changes window that cannot
  commit or push confuses people.
- *Pushing with this PC's credentials*, by forwarding a helper or a token.
  It sends a secret to a machine that did not have it.

## Goals and non-goals

Goals:

- In a Project with Remote Sessions, Git Changes shows what the agent on the
  Remote changed, without the user doing anything.
- Commit and push from that window land on the Remote's checkout and its
  origin.
- Local behaviour is unchanged: same speed, same watch, same tests.

Non-goals:

- Moving commits between this PC's checkout and the Remote's. Each has its
  own origin; `git push` and `git pull` are how they meet.
- Fixing a Remote's credentials. If push fails there, the text git printed
  is shown and that is all.
- Any git operation the windows do not already have (pull, fetch, branch
  switch, stash).

## Vocabulary

One new glossary term for `CONTEXT.md`, added with the first card:

**Site**:
Where a Git window runs git: this PC and a directory, or a Remote and a
directory there.
_Avoid_: place (`remote::Place` is where a launch puts its Win; Placement is
taken too), location, target (the ssh address), host.

## The Site

- `Site::Local(PathBuf)` or `Site::Remote { remote, dir }`. `remote` is the
  Remote's name, resolved against Settings at the moment a command runs, so
  an edited ssh target takes effect and a deleted Remote is an error shown in
  the window, not a stale address.
- `dir` on a Remote is a string in that Remote's own path form (`~/app`,
  `/srv/app`). It is never joined, normalised or tested with this PC's path
  rules.
- A terminal's Site is its Session's `remote_dir()` on its Remote for a
  Remote Session, and the Project directory on Local otherwise.

## Following and pinning

- The Project's `WindowManager` already knows its focused terminal. When
  focus lands on a terminal, every unpinned Git window in that Project takes
  that terminal's Site. Focus on a Git window, the Diff window, or anything
  that is not a terminal changes nothing.
- A change of Site cancels the window's in-flight reads the same way a
  directory change would, and starts a fresh read. The checkbox selection
  and the commit message are per Site: switching away and back does not lose
  a half-written message. *(proposed)*
- The pin is a toggle in the strip. Pinned, the window keeps its Site
  whatever is focused.
- The Diff window opened from Changes carries the Site it was opened with and
  keeps it; it does not follow.
- A queued or running write belongs to the Site it was started on. A Site
  change while a commit runs does not redirect or cancel it; its result is
  reported against that Site.

## The seam

`src/git_history/git.rs` `fn command` is the one place a `git` process is
built: `spawn` and `output` for reads, `write` for writes, all taking a local
`cwd`. Those three take a Site instead.

- Local: unchanged.
- Remote: `ssh` with `remote_browse::ssh_args`, and one wrapped script:
  change to `dir`, export `GIT_TERMINAL_PROMPT=0` (and
  `GIT_OPTIONAL_LOCKS=0` for reads), run `git --no-pager` with each argument
  quoted.
- Stdin passes through ssh untouched, so `--pathspec-from-file=-` with
  `--pathspec-file-nul` works as it does locally.
- The script builder is a pure function from (Site, args, read or write) to
  the ssh argv, and is what the tests cover. Under `cfg(test)` the seam
  refuses to start a network process, as `remote_probe::spawn_network` does.
- Cancel and timeout kill the local `ssh`. For reads that is enough: the
  remote `git` dies on its closed pipe. For a push it is not: experiment 2
  showed the push carries on and lands. On a Remote the push control stops
  the wait, says so, and the window re-reads afterwards.
- A commit is never killed locally because that would leave `index.lock`
  (`git::write`). Over ssh a dropped connection can do the same thing and
  nothing here can prevent it. Accepted: the next command shows git's own
  "index.lock exists" text. No automatic lock removal.
- ssh's own failures (unreachable, host key, auth) come back on stderr with
  exit 255 and are shown as they are. `GitError::Spawn` keeps meaning "could
  not start the process on this PC".

Callers that bypass the seam and must move onto it or be gated by Site:

- `commit::recycle`, `commit::ignore`, `commit::inside` — local filesystem.
- The Explorer launch in `src/git_history/changes.rs`.
- `git_history::watch` — `ReadDirectoryChangesW` on a local root. A Remote
  Site gets what `Follow::off` gives a view today, never a watch on a path that
  happens to parse.
- Any place that reads a working-tree file directly instead of through git,
  in `diff_view.rs` and the AI draft in `commit.rs`. To be found by reading,
  not assumed absent.

## Cost

One ssh connection per git command. Measured on a LAN Remote: about 0.45 s
per command, nearly all of it the connect. So:

- A refresh must stay one command. If the Changes read is more than one
  `git` call today, they are joined into one script on a Remote.
- The push dialog's reads are joined too, but not as fixed probes: each
  needs the one before (the branch, then its upstream, then the range to
  log), so `git::output_probed` cannot carry them. `git::Reads` runs one
  ssh whose script reads one git command at a time from stdin and answers
  it on stdout, and exits when stdin closes. Not the rejected helper: it
  lives for one dialog read and nothing stays on the Remote.
- Nothing on a Remote runs per frame, per keystroke or on hover.
- The window shows that a read is in flight; half a second with no sign of
  life reads as broken.

## UI

- **Strip**, top of both windows: the Site as `Local · <dir>` or
  `<Remote name> · <dir>`, the pin toggle, and Refresh. One line; the
  directory is cut from the left when it does not fit.
- **Unreachable Remote**: the strip stays, the body shows ssh's text and a
  Retry control. The previous file list is not kept on screen under an
  error. A History page that fails while paging keeps the rows already
  loaded, with the error and Retry at the end of the list.
- **Not a repository there**: today's not-a-repository state, with the
  Remote's directory in it.
- **Disabled actions** on a Remote keep their place in the menu and say why.
- **Push dialog**: unchanged, read through the seam. A failed push shows
  what git on the Remote printed, in the same notice a local failure uses.
- **AI draft** of the commit message: the diff is read through the seam and
  the drafting agent runs on this PC, as now.

## Persistence

The window snapshot (`ContentSnap::GitChanges`, `ContentSnap::GitHistory`)
gains the pinned Site, optional and absent by default so older saved layouts
load unchanged. An unpinned window saves nothing new. A pinned Site whose
Remote no longer exists restores as pinned and shows the error; it does not
silently fall back to Local.

## Results, 2026-11-25, one Linux Remote

Run from this PC with Git Bash's `ssh`, not the Windows OpenSSH client
foreman uses. Read-only.

- `git status --porcelain=v2 -z --branch` in a directory with spaces in its
  name returned clean NUL-separated output with no extra bytes. 474 ms; a
  bare connect was 406 ms.
- Without a login shell, `git` and the credential helper were both found
  (the helper is configured by absolute path) and `git ls-remote origin`
  succeeded with `GIT_TERMINAL_PROMPT=0`.
- A NUL-separated path list written to ssh's stdin arrived byte for byte.
- Earlier the same day, a real `git push` of a throwaway branch from that
  Remote succeeded non-interactively and was cleaned up.

## Results, 2026-11-25, experiment 1, Windows OpenSSH

Passed. Same Remote and directory, through
`C:\Windows\System32\OpenSSH\ssh.exe` (OpenSSH_for_Windows_9.5p2) with
`-T -o BatchMode=yes -o ConnectTimeout=8` and the `remote::posix_line` wrap.
ssh was started by a Python process with an argv and byte pipes, no shell
and no PowerShell pipeline, which is how foreman starts it. Read-only; the
checkout was left at `main...origin/main`.

- `git --no-pager status --porcelain=v2 -z --branch` returned the four
  branch records NUL-separated, no CR, nothing before or after, identical
  over five runs, stderr empty. Median 293 ms; a bare connect (`true`) was
  287 ms. So a command costs one connect and git itself is in the noise.
- Without a login shell: `git` is `/usr/bin/git` (2.47.3), PATH is the
  plain system one, and `GIT_TERMINAL_PROMPT=0 git ls-remote --heads origin`
  exited 0 against an https origin. `git credential fill` for the origin's
  host returned a password, so the helper really runs there and the
  ls-remote did not pass only because the repository is readable.
- Correction to the first Results: the helper is not `credential.helper`.
  It is the host-scoped `credential.https://github.com.helper`, set to
  `!/usr/bin/gh auth git-credential` (what `gh auth setup-git` writes). It
  is absolute and executable. Anything that wants to know "can this Remote
  push" must not read `credential.helper` alone; it comes back empty here.
- Stdin arrived byte for byte, compared as hex from `od` on the Remote: a
  NUL-separated path list (spaces, UTF-8, an embedded LF, CR LF, 0x1A, a
  leading dash, shell metacharacters), all 256 byte values, 1 MiB of random
  bytes, and empty input. Nothing added, dropped or translated; 0x1A does
  not end the stream. Paths travel as the spec says.

Not run: git itself consuming the list (`--pathspec-from-file=-`) on the
Remote. Every command that takes it writes, and this run was read-only. It
is the same git reading the same bytes, so it is covered by experiment 3's
commit or the first write card, not assumed here.

## Results, 2026-11-25, experiments 2 and 3

Same Remote, same client and flags as experiment 1. Both ran in a throwaway
repository under `/tmp` on the Remote, since removed; no real checkout or
origin was touched. The script was a Python port of
`git_history::git::remote_script`, asserted equal to the strings that
function's table test pins, not the Rust function itself (the seam refuses
a network process under `cfg(test)`).

Experiment 3, passed:

- A 177-byte message (leading dash, both quote kinds, `$HOME`, backticks,
  `$(id)`, backslashes, UTF-8 up to four bytes, a blank line, an indented
  line with a tab, a `#` line, a `-- ` line, shell metacharacters) went as
  an `-m` argument of `commit --only`. `git log -1 --format=%B` on the
  Remote was byte for byte what git on this PC stores for the same message.
  Neither equals the raw message: git's own cleanup strips trailing
  whitespace, here and there alike.
- This was also git's first read of the NUL path list from ssh's stdin
  (`--pathspec-from-file=- --pathspec-file-nul`, list joined with NUL and
  no trailing one, as `commit::over_paths` sends it). `add
  --intent-to-add` and `commit --only` took three paths (a space, a leading
  dash, UTF-8 with a double quote) from a directory with a space and a
  quote in its name. Exactly those three were committed; a fourth file
  stayed untracked.

Experiment 2, the remote git survives:

- A `git push` held for 25 s by a `pre-receive` hook; the local `ssh` was
  killed (whole tree) 6 s in. On the Remote, `git push`, `receive-pack` and
  the hook all kept running, re-parented to pid 1, and the push **landed**:
  the branch was in the origin afterwards. No lock file was left.
- So on a Remote, killing `ssh` does not cancel a push. The control is
  labelled as stop waiting, and after it the window must re-read, because
  the push may still complete. The push timeout is the same thing: it stops
  the wait, not the push.
- Limits of this run: the origin was a local bare repository, not https,
  and the push was silent while it waited. A push that is writing progress
  when the pipe closes may die on the write. That makes the outcome
  "sometimes cancelled", which is still not something to call Cancel.

## Results, 2026-11-26, the push dialog's read over one link

Same Remote and client as experiment 1, in a throwaway repository under
`/tmp` (since removed). The script was a Python port of
`git::dialogue_script`, the text its test pins, driven with byte pipes,
writing each request only after reading the answer to the one before.

- `/bin/sh` there is dash. Each answer arrived as soon as its request was
  sent: nothing waited for stdin to close, so dash's `printf` is not held
  back and Windows OpenSSH forwards stdin as it is written.
- A new branch (four reads, then the log) took 0.24 s in all and a tracked
  one (three, then the log) 0.35 s; a bare connect was 0.32 s. Every read
  after the first cost 2 to 8 ms. One connect per dialog open, as wanted.
- A directory that is not there: exit 1 and dash's `can't cd` on stderr,
  which the dialog shows.

Not run: the foreman binary itself against the Remote, and a real `git
push` from it. The push is a plain `git::write`, the same script shape
experiment 3's commit ran; its "stop waiting" wording rests on experiment 2.

## Results, 2026-11-26, checks made while the cards were reviewed

Same Remote and client. Each script was a Python port of the Rust builder,
asserted against the text that builder's test pins. Writes only in
throwaway repositories under `/tmp`, since removed.

- The Changes read (`git::probed_script`: a merge probe, then `status`):
  median 305 ms over five runs, so one connect per refresh. `/bin/sh`
  there is dash and the frames parsed. Not a repository: exit 128 with
  git's text. No such directory: exit 1 with the shell's text.
- ssh's own failures through `ssh.exe` all exit 255 with one line on
  stderr: a refused port (2 s), a wrong user (0.2 s), an unroutable host
  (8 s, the connect timeout).
- `ssh.exe` accepts the keep-alive pair.
- The untracked-file diff (`git diff --no-index -- /dev/null <path>`):
  exit 1 with a diff for CRLF text with no final newline, a spaced,
  dash-led UTF-8 path, a binary file, an empty file and a symlink; exit 1
  with **no** stdout and `Could not access` on stderr for a missing file.
  Local git 2.39 on this PC does the same.
- A `git log` over 40,000 commits, blocked on a full pipe after the first
  200 KB was read: gone from the Remote within 2 s of the local `ssh` being
  killed. So History's idle release leaves nothing running there. This is
  the opposite of experiment 2's push for the expected reason: this git is
  blocked on a write and the push was silent.

Never run, by anyone: the foreman binary itself against a Remote. Every
check above drove `ssh.exe` directly. Before the first cut is called done,
by hand in the app: a Changes refresh, Add to VCS, Rollback, a commit of
two checked files, Push, Commit and Push, Stop waiting during a push, a
network pull mid-commit (ssh should give up in about 45 s), a diff of an
untracked, a modified and a staged-rename file, an untracked file over
16 MiB, History left idle past 60 s and then scrolled, a pinned Remote
that was deleted, and a restart with a pinned window.

## Experiments that gate the build

1. *Passed, see the Results above.* The same three checks through
   `C:\Windows\System32\OpenSSH\ssh.exe`,
   which is what foreman spawns. Its stdin handling is the one that matters.
   A failure of the NUL list changes how paths travel.
2. *Run: the remote git survives, so the relabel applies. See the Results
   above.* Kill the local `ssh` during a slow `git push` on the Remote and
   check what is left running there. If the remote git survives, cancel on a
   Remote push is relabelled as "stop waiting", not hidden.
3. *Passed, see the Results above.* A commit message with quotes, newlines, a leading dash and non-ASCII
   text, through the wrapped script, compared byte for byte with
   `git log -1 --format=%B` on the Remote.
4. A Remote where git is not on the non-login PATH (Homebrew on macOS is the
   likely case). If one exists, Test records the login shell's PATH and the
   script exports it. Not built unless this fails.

## Order of work

1. `Site`, the pure script builder and its tests, the seam taking a Site.
   Local callers pass `Site::Local`; nothing visible changes.
2. Experiments 1 to 3.
3. Changes reads on a Remote, the strip, follow and pin, the refresh
   triggers, the unreachable and Windows-Remote states.
4. Changes writes on a Remote: Add to VCS, Mark Resolved, Rollback, Commit;
   the three local-only actions disabled; the identity warning.
5. Push and the push dialog on a Remote.
6. The Diff window from a Remote Changes window.
7. Git History on a Remote.

Steps 3 to 6 are the first cut and ship together. Step 1 can land alone.

## Windows Remotes (2026-12-01)

Both Git windows work on a Windows Remote. The seam picks the script by the
Remote's shell; nothing above it changed except the AI draft's path budget.

Decisions:

- **Git is started through .NET's `Process`, never by PowerShell's own
  native-command call.** Windows PowerShell 5.1 drops an empty argument,
  breaks one holding a `"`, and re-encodes what it captures. The script
  builds the command line itself, quoted as `CommandLineToArgvW` reads it
  back. Git then holds the Remote's own stdin, stdout and stderr, so bytes
  pass untouched both ways.
- **The dialogue reads its requests from `$input`**, and each argument
  travels as base64. A .NET read of stdin hangs under sshd (Results), and
  `$input` is text in the console's code page.
- **A probe's answer loses its NULs**, as `$(...)` drops them on a Posix
  Remote. Callers already read text answers that way.
- **The scripts end through `[Environment]::Exit`.** Once `$input` is read,
  PowerShell's `exit` waits for stdin to close, and a failed dialogue would
  time out instead of saying why.
- **A command past the Remote's line limit is refused with a plain
  sentence.** The login shell is cmd, which takes 8,191 characters, and the
  script rides in it as base64 of UTF-16. That leaves a commit message
  about 2,000 characters. The AI draft names fewer checked paths there
  (`WINDOWS_DRAFT_BYTES`) and reads the whole diff past that.

Rejected:

- *Running git by `cmd` directly.* No quoting carries a line break, a `%`
  or a `"` through cmd intact, and a commit message holds all three.
- *One ssh per read in place of the dialogue.* It needs no stdin, but each
  ssh to a Windows Remote costs about 0.85 s, and the push dialog asks
  several questions.
- *Sending the script on stdin to lift the line limit.* Stdin already
  carries a write's path list and the dialogue's requests. It would need a
  length-prefixed preamble at every place the seam starts a process. Worth
  doing if the message limit is hit in practice.

Results, against one Windows Remote (Windows 11, inbox OpenSSH 9.5 with cmd
as the login shell, Windows PowerShell 5.1, git 2.56), driven through
`C:\Windows\System32\OpenSSH\ssh.exe`:

- Arguments arrive as themselves: empty, spaces, `"`, a trailing `\`, `\"`,
  `*`, `%PATH%`, `$HOME`, `^ & |`, a backtick, a tab, a line break and
  non-ASCII text, compared with `git rev-parse --sq-quote`.
- A 17 MB binary blob read with `cat-file blob` hashes to its own object
  id. 300 KB of random bytes sent on stdin to `hash-object --stdin` hash
  the same as on this PC.
- Git's exit code and stderr come back as its own. A directory that is not
  there fails with exit 1 and its name, and git never starts.
- A line past 8,191 characters fails on the Remote with cmd's "The command
  line is too long", so `WINDOWS_LINE_CAP` is real.
- One read costs about 0.85 s: about 0.43 s is the ssh, the rest is
  PowerShell starting.
- A `git log --all -p` left blocked on a full pipe is gone from the Remote
  within 2 s of the local reader closing.
- `git diff --no-index -- /dev/null <file>` prints an all-added diff and
  exits 1, as on a Posix Remote. Git for Windows understands `/dev/null`.
- **PowerShell's .NET reads of stdin hang.** A `[Console]` read that starts
  before the data arrives never returns, and never sees stdin close. sshd
  hands the script an overlapped pipe (an async `FileStream` over the same
  handle reads it), and git started by the script reads the same stdin
  without trouble. `-InputFormat None` does not change it. `$input` yields
  each line as it arrives. A relay through `findstr` holds everything until
  stdin closes.
- A stage by a NUL-separated path list on stdin, then `commit --only` with
  a multi-line message holding both quotes, `$HOME`, a backtick, `%PATH%`
  and non-ASCII text: `git log -1 --format=%B` returns the message
  unchanged.

The last four checks and the argument check are also the two ignored tests
`live_windows_reads` and `live_windows_writes` in `src/git_history/git.rs`,
which run the seam's own `ssh` arguments.

In the app, by hand, the same day: Git Changes listed that Remote's
changes and Git History loaded there. Nothing else was tried in the app.

Not run on a Windows Remote: any write from the app (stage, commit, Mark
Resolved, Rollback), the Diff window, the push dialog and a push, a pwsh 7
Remote, and a Remote whose sshd `DefaultShell` is PowerShell.

## Follow-ups

- Delete and Add to .gitignore on a Remote.
- Pull or fetch, which is how a Remote's commits reach this PC's checkout
  and is the first thing a user will want after pushing from one.

## Tests

- The script builder, table-tested: quoting of every argument shape in use
  (paths with spaces and quotes, a multi-line message, a leading dash), the
  directory forms, read versus write environment, and that a Local Site
  produces today's command exactly.
- Follow and pin as pure state: focus moves an unpinned window's Site, not a
  pinned one; non-terminal focus moves nothing; a running write keeps its
  Site.
- A layout test for the strip at the window's minimum width, both Sites, and
  that the strip does not move the tree or the commit panel between Sites.
- Snapshot round trip with and without a pinned Site, and an old snapshot
  with no Site field.
- Every existing `git_history` test passes unchanged against `Site::Local`.
- No automated test reaches a real Remote. The experiments above are run by
  hand and their output is added to this spec under a dated Results heading.
