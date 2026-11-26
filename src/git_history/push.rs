//! Pushing, JetBrains style: after Commit and Push… (or Push…), a dialog
//! shows where the branch goes and the commits that would leave, then Push
//! or Cancel. One `Target` decides where: the dialog lists what goes there,
//! and the push (a `commit::Write::Push` carrying that same Target) names
//! both refs outright, so the two can never disagree.
//!
//! On a Remote both run there: the dialog's reads share one ssh
//! (`git::Reads`), and the push uses whatever git there is set up with.
//! Nothing of this PC's credentials goes along.
use super::commit::{Job, READ_TIMEOUT, failure};
use super::git::{self, GitError, Site};
use eframe::egui;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;

/// Commits listed; the rest are counted as "more".
const LISTED: usize = 200;
/// Killing a push is harmless (no local lock), unlike a commit. On a
/// Remote it only ends the wait: the push runs on there (see `MAY_LAND`).
const PUSH_TIMEOUT: Duration = Duration::from_secs(300);

/// Where a push of the current branch goes: its upstream when it has one on
/// a remote, else `origin/<branch>`, which the push then sets as upstream.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Target {
    /// The local branch.
    pub(super) branch: String,
    pub(super) remote: String,
    /// The branch's name on the remote.
    pub(super) remote_branch: String,
    /// The remote-tracking ref that mirrors it (`refs/remotes/origin/main`).
    tracking: String,
    /// Already the branch's upstream; otherwise the push sets it (`-u`).
    pub(super) tracked: bool,
    /// The remote branch doesn't exist yet: the push publishes it.
    pub(super) new: bool,
}
impl Target {
    /// `origin/main`.
    pub(super) fn label(&self) -> String {
        format!("{}/{}", self.remote, self.remote_branch)
    }
    /// Both refs named, so neither `push.default` nor a checkout between the
    /// dialog and the push can send it anywhere else.
    fn push_args(&self) -> Vec<String> {
        let mut args = vec!["push".to_owned()];
        if !self.tracked {
            args.push("-u".into());
        }
        args.push(self.remote.clone());
        args.push(format!(
            "refs/heads/{}:refs/heads/{}",
            self.branch, self.remote_branch
        ));
        args
    }
    /// `git log` revisions for the commits the push would send. A new
    /// branch lists what no branch on that remote has yet.
    fn outgoing_range(&self) -> Vec<String> {
        let local = format!("refs/heads/{}", self.branch);
        if self.new {
            vec![local, "--not".into(), format!("--remotes={}", self.remote)]
        } else {
            vec![format!("{}..{local}", self.tracking)]
        }
    }
}

/// Worker-only: where a push from `site` goes.
#[cfg(test)]
pub(super) fn target(site: &Site, cancel: &Arc<AtomicBool>) -> Result<Target, String> {
    resolve(&mut git::Reads::new(site, cancel, READ_TIMEOUT))
}

/// Where a push goes, read through `reads`. Each read needs the one before,
/// which is why they are `Reads`. A read git answered no to is an answer (no
/// branch, no origin, no such ref); an `Err` (ssh, the shell there, a
/// cancel) ends it with its own text, never one of those.
fn resolve(reads: &mut git::Reads) -> Result<Target, String> {
    let ask = |reads: &mut git::Reads, args: &[&str]| reads.ask(args).map_err(|e| e.to_string());
    let Some(branch) = ask(reads, &["symbolic-ref", "--short", "-q", "HEAD"])? else {
        return Err("Detached HEAD: check out a branch to push".to_owned());
    };
    let local = format!("refs/heads/{branch}");
    // Unit separators, not NULs: on a Remote this answer is shell text.
    let upstream = reads
        .ask(&[
            "for-each-ref",
            "--format=%(upstream:remotename)%1f%(upstream:remoteref)%1f%(upstream)",
            &local,
        ])
        .map_err(|e| format!("Cannot read the upstream: {e}"))?
        .ok_or("Cannot read the upstream: Git could not list this branch")?;
    let fields: Vec<&str> = upstream.split('\u{1f}').collect();
    let (remote, remote_branch, tracking, tracked) = match fields[..] {
        [".", ..] => {
            return Err(
                "This branch tracks a local branch: set an upstream on a remote to push".into(),
            );
        }
        [remote, merge, tracking] if !remote.is_empty() => {
            let remote_branch = merge
                .strip_prefix("refs/heads/")
                .ok_or_else(|| format!("Cannot push to the upstream {merge}"))?;
            let names = (remote.to_owned(), remote_branch.to_owned());
            (names.0, names.1, tracking.to_owned(), true)
        }
        _ => {
            if ask(reads, &["remote", "get-url", "origin"])?.is_none() {
                return Err(
                    "This branch has no upstream and there is no remote named origin".into(),
                );
            }
            let tracking = format!("refs/remotes/origin/{branch}");
            ("origin".to_owned(), branch.clone(), tracking, false)
        }
    };
    let new = ask(reads, &["rev-parse", "--verify", "-q", &tracking])?.is_none();
    Ok(Target {
        branch,
        remote,
        remote_branch,
        tracking,
        tracked,
        new,
    })
}

/// The notice for a push that was cancelled or timed out: the commit it
/// followed is in, only the push is missing.
pub(super) const RETRY: &str =
    "The commit already landed; push it again from Push… in the toolbar above the changes";

/// What follows a push on a Remote that stopped without an answer: killing
/// the local ssh does not stop git there (the spec's experiment 2: the push
/// carried on and landed). Like `RETRY`, it says the commit is in.
pub(super) const MAY_LAND: &str = "The commit already landed, and the push may still \
     complete on the Remote: open Push… in the toolbar again in a minute to see whether \
     anything is left to push";

/// ssh's own failure (exit 255) during a push: it may never have connected
/// (sign-in, host key, the connect timeout), or the link died mid-push (the
/// keep-alive), so the push may or may not have started.
pub(super) const LINK_FAILED: &str = "The connection to the Remote failed, so the push may or \
     may not have started there. The commit already landed: open Push… in the toolbar again \
     to see whether anything is left to push";

/// Worker-only: push `target` at `site`, exactly as the dialog showed it.
/// `cancel` kills the push and its whole process tree; so does
/// `PUSH_TIMEOUT`. On a Remote that tree is the local ssh, so either only
/// stops the wait.
pub(super) fn push(
    site: &Site,
    target: &Target,
    cancel: &Arc<AtomicBool>,
) -> Result<String, String> {
    let args = target.push_args();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = git::write(site, &args, None, Some(cancel), Some(PUSH_TIMEOUT));
    pushed(target, matches!(site, Site::Remote { .. }), result)
}

/// The notice for a push's result, from the same text on both Sites but
/// for a stop without an answer: on a Remote that push may still land.
fn pushed(
    target: &Target,
    remote: bool,
    result: Result<String, GitError>,
) -> Result<String, String> {
    match result {
        Ok(_) => Ok(format!("Pushed {} → {}", target.branch, target.label())),
        Err(GitError::Failed(text)) if rejected(&text) => Err(format!(
            "Push REJECTED: the remote has commits this branch does not. \
             Pull (or rebase), then push again.\n{text}"
        )),
        Err(GitError::TimedOut) if remote => Err(format!(
            "Stopped waiting for the push after {} minutes. {MAY_LAND}",
            PUSH_TIMEOUT.as_secs() / 60
        )),
        Err(GitError::Cancelled) if remote => {
            Err(format!("Stopped waiting for the push. {MAY_LAND}"))
        }
        Err(e @ GitError::Ssh(_)) => Err(format!("{LINK_FAILED}\n{e}")),
        Err(GitError::TimedOut) => Err(format!(
            "The push timed out after {} minutes. {RETRY}",
            PUSH_TIMEOUT.as_secs() / 60
        )),
        Err(GitError::Cancelled) => Err(format!("Push cancelled. {RETRY}")),
        Err(e) => Err(failure("Push failed", e)),
    }
}

fn rejected(text: &str) -> bool {
    text.contains("[rejected]") || text.contains("non-fast-forward") || text.contains("fetch first")
}

#[derive(Debug, PartialEq)]
pub(super) struct Outgoing {
    pub(super) target: Target,
    /// (short hash, subject), newest first.
    pub(super) commits: Vec<(String, String)>,
    /// More commits than listed.
    pub(super) more: bool,
}

/// Worker-only: the target and the commits a push would send there.
pub(super) fn outgoing(site: &Site, cancel: &Arc<AtomicBool>) -> Result<Outgoing, String> {
    read_outgoing(git::Reads::new(site, cancel, READ_TIMEOUT))
}

/// [`outgoing`] over any `Reads`: on a Remote, one connection for all of it.
fn read_outgoing(mut reads: git::Reads) -> Result<Outgoing, String> {
    let target = resolve(&mut reads)?;
    let count = format!("-n{}", LISTED + 1);
    let range = target.outgoing_range();
    let mut args = vec!["log", "--no-color", "--format=%h%x1f%s", &count];
    args.extend(range.iter().map(String::as_str));
    let log = reads
        .last(&args, 1 << 20)
        .map_err(|e| format!("Cannot read the outgoing commits: {e}"))?;
    let mut commits: Vec<(String, String)> = String::from_utf8_lossy(&log)
        .lines()
        .filter_map(|l| l.split_once('\u{1f}'))
        .map(|(h, s)| (h.to_owned(), s.to_owned()))
        .collect();
    let more = commits.len() > LISTED;
    commits.truncate(LISTED);
    Ok(Outgoing {
        target,
        commits,
        more,
    })
}

pub(super) enum Choice {
    Pending,
    Cancel,
    /// Push to this target: the one the dialog showed.
    Push(Target),
}

pub(super) struct PushDialog {
    load: Option<Job<Result<Outgoing, String>>>,
    outgoing: Option<Result<Outgoing, String>>,
}
impl PushDialog {
    /// Read what a push at `site` would send. Dropping the dialog cancels
    /// the read (on a Remote, its one ssh).
    pub(super) fn open(ctx: &egui::Context, site: Site) -> Self {
        Self {
            load: Some(Job::start(ctx, move |cancel| outgoing(&site, cancel))),
            outgoing: None,
        }
    }
    /// Block until the read is in, as `show` would take it. Whether it is.
    #[cfg(test)]
    pub(super) fn settle(&mut self) -> bool {
        let deadline = std::time::Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while let Some(load) = &self.load {
            if let Some(reply) = load.poll() {
                self.outgoing = Some(reply.unwrap_or_else(|| Err("Git worker stopped".into())));
                self.load = None;
            } else if std::time::Instant::now() > deadline {
                return false;
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        true
    }
    /// A dialog whose read runs until cancelled, then sets `stopped`.
    #[cfg(test)]
    pub(super) fn hung(ctx: &egui::Context, stopped: Arc<AtomicBool>) -> Self {
        use std::sync::atomic::Ordering;
        Self {
            load: Some(Job::start(ctx, move |cancel| {
                while !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                stopped.store(true, Ordering::Relaxed);
                Err("cancelled".into())
            })),
            outgoing: None,
        }
    }
    /// What Push sends to, if it would send anything: commits, or a
    /// branch to publish.
    fn pushable(&self) -> Option<Target> {
        match &self.outgoing {
            Some(Ok(o)) if o.target.new || !o.commits.is_empty() => Some(o.target.clone()),
            _ => None,
        }
    }
    /// One frame of the modal. Esc or a click outside cancels; Enter pushes.
    pub(super) fn show(&mut self, ctx: &egui::Context, id: egui::Id) -> Choice {
        if let Some(reply) = self.load.as_ref().and_then(Job::poll) {
            self.load = None;
            self.outgoing = Some(reply.unwrap_or_else(|| Err("Git worker stopped".into())));
        }
        let th = crate::theme::live(ctx);
        let pushable = self.pushable();
        let mut choice = Choice::Pending;
        if let Some(target) = &pushable
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
        {
            choice = Choice::Push(target.clone());
        }
        let modal = egui::Modal::new(id).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.strong("Push Commits");
            ui.add_space(6.0);
            match &self.outgoing {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new("Reading outgoing commits…").color(th.dim));
                    });
                }
                Some(Err(e)) => {
                    ui.colored_label(th.danger, e.as_str());
                }
                Some(Ok(o)) => {
                    ui.horizontal(|ui| {
                        let t = &o.target;
                        ui.label(egui::RichText::new(&t.branch).color(th.text).strong());
                        ui.label(egui::RichText::new("→").color(th.dim));
                        ui.label(egui::RichText::new(t.label()).color(th.text).strong());
                        if t.new {
                            ui.label(egui::RichText::new("New").color(th.caret))
                                .on_hover_text(
                                    "The branch isn't on the remote yet: the push publishes it",
                                );
                        }
                        if !t.tracked {
                            ui.label(egui::RichText::new("sets upstream").color(th.dim))
                                .on_hover_text(
                                    "The branch has no upstream: the push makes this its upstream",
                                );
                        }
                    });
                    ui.add_space(4.0);
                    if o.commits.is_empty() {
                        let text = if o.target.new {
                            "No new commits: the push only publishes the branch."
                        } else {
                            "Nothing to push: the remote branch is up to date."
                        };
                        ui.label(egui::RichText::new(text).color(th.dim));
                    } else {
                        egui::ScrollArea::vertical()
                            .max_height(260.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (hash, subject) in &o.commits {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(hash).color(th.dim).monospace(),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(subject).color(th.text),
                                            )
                                            .truncate(),
                                        );
                                    });
                                }
                                if o.more {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "… and more (only {LISTED} listed)"
                                        ))
                                        .color(th.dim),
                                    );
                                }
                            });
                    }
                }
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(pushable.is_some(), egui::Button::new("Push"))
                    .clicked()
                    && let Some(target) = &pushable
                {
                    choice = Choice::Push(target.clone());
                }
                if ui.button("Cancel").clicked() {
                    choice = Choice::Cancel;
                }
            });
        });
        if matches!(choice, Choice::Pending) && modal.should_close() {
            choice = Choice::Cancel;
        }
        choice
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_history::tests::git;
    use std::path::Path;

    fn never() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }
    // The Local Site of `dir`, so the tests from before Sites read as they did.
    fn outgoing(dir: &Path, cancel: &Arc<AtomicBool>) -> Result<Outgoing, String> {
        super::outgoing(&Site::Local(dir.into()), cancel)
    }
    fn target(dir: &Path, cancel: &Arc<AtomicBool>) -> Result<Target, String> {
        super::target(&Site::Local(dir.into()), cancel)
    }
    fn push(dir: &Path, target: &Target, cancel: &Arc<AtomicBool>) -> Result<String, String> {
        super::push(&Site::Local(dir.into()), target, cancel)
    }
    /// A repo whose one commit is `first`, and an empty bare remote (not yet
    /// added). The commit's dates are pinned, so the same `first` is always
    /// the very same commit: repos meant to diverge need different ones.
    fn repo_and_remote(first: &str) -> (tempfile::TempDir, tempfile::TempDir, String) {
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Push Test"],
            &["config", "user.email", "push@example.test"],
            &["config", "commit.gpgsign", "false"],
        ] {
            git(dir, args);
        }
        let date = "2026-01-01T00:00:00Z";
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["commit", "--allow-empty", "-m", first])
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let url = remote.path().to_string_lossy().into_owned();
        (repo, remote, url)
    }

    #[test]
    fn rejected_push_is_recognised() {
        assert!(rejected(" ! [rejected]        main -> main (fetch first)"));
        assert!(rejected(
            "error: failed to push some refs\nhint: ... non-fast-forward"
        ));
        assert!(!rejected(
            "fatal: 'origin' does not appear to be a git repository"
        ));
    }

    #[test]
    fn outgoing_lists_unpushed_commits_and_a_new_branch_target() {
        let (repo, _remote, url) = repo_and_remote("one");
        let dir = repo.path();
        let err = outgoing(dir, &never()).unwrap_err();
        assert!(err.contains("no remote named origin"), "{err}");
        git(dir, &["remote", "add", "origin", &url]);
        let first = outgoing(dir, &never()).unwrap();
        let t = &first.target;
        assert_eq!(
            (t.branch.as_str(), t.label().as_str(), t.new, t.tracked),
            ("main", "origin/main", true, false)
        );
        assert_eq!(first.commits.len(), 1);
        assert_eq!(first.commits[0].1, "one");
        // The dialog's own target is what gets pushed: it publishes and tracks.
        assert_eq!(push(dir, t, &never()).unwrap(), "Pushed main → origin/main");
        assert_eq!(
            git(dir, &["rev-parse", "--abbrev-ref", "@{u}"]),
            "origin/main"
        );
        git(dir, &["commit", "--allow-empty", "-m", "two"]);
        let tracked = outgoing(dir, &never()).unwrap();
        assert!(!tracked.target.new && tracked.target.tracked);
        let subjects: Vec<_> = tracked.commits.iter().map(|c| c.1.as_str()).collect();
        assert_eq!(subjects, ["two"]);
        git(dir, &["checkout", "-q", "--detach"]);
        let err = outgoing(dir, &never()).unwrap_err();
        assert!(err.starts_with("Detached HEAD"), "{err}");
    }

    #[test]
    fn an_upstream_under_another_name_is_where_both_preview_and_push_go() {
        let (repo, remote, url) = repo_and_remote("one");
        let dir = repo.path();
        git(dir, &["remote", "add", "origin", &url]);
        git(dir, &["push", "-q", "-u", "origin", "main"]);
        // topic tracks origin/main. A bare `git push` refuses this under the
        // default push.default=simple; the shared target pushes it there.
        git(
            dir,
            &["checkout", "-q", "-b", "topic", "--track", "origin/main"],
        );
        git(dir, &["commit", "--allow-empty", "-m", "on topic"]);
        let preview = outgoing(dir, &never()).unwrap();
        assert_eq!(preview.target.label(), "origin/main");
        assert_eq!(preview.commits.len(), 1);
        assert_eq!(
            push(dir, &preview.target, &never()).unwrap(),
            "Pushed topic → origin/main"
        );
        let bare = remote.path();
        assert_eq!(git(bare, &["log", "-1", "--format=%s", "main"]), "on topic");
        assert_eq!(git(bare, &["branch", "--list", "topic"]), "");
        // A later checkout doesn't redirect a target already shown.
        git(dir, &["checkout", "-q", "-b", "other"]);
        git(dir, &["commit", "--allow-empty", "-m", "on other"]);
        push(dir, &preview.target, &never()).unwrap();
        assert_eq!(git(bare, &["log", "-1", "--format=%s", "main"]), "on topic");
        // Tracking a local branch has no remote to push to.
        git(dir, &["branch", "-q", "-u", "main"]);
        let err = target(dir, &never()).unwrap_err();
        assert!(err.contains("tracks a local branch"), "{err}");
    }

    #[test]
    fn a_rejected_push_says_so() {
        let (one, _remote, url) = repo_and_remote("one");
        git(one.path(), &["remote", "add", "origin", &url]);
        let t = target(one.path(), &never()).unwrap();
        push(one.path(), &t, &never()).unwrap();
        // Another first commit: the same one would be the same commit, and
        // pushing it is a no-op, not a rejection.
        let (two, _other, _) = repo_and_remote("two");
        git(two.path(), &["remote", "add", "origin", &url]);
        let t = target(two.path(), &never()).unwrap();
        let err = push(two.path(), &t, &never()).unwrap_err();
        assert!(err.starts_with("Push REJECTED"), "{err}");
    }

    fn on_box() -> Site {
        Site::Remote {
            remote: "box".into(),
            dir: "~/app".into(),
        }
    }

    /// The push a Remote runs, as the exact script: both refs named, `-u`
    /// only to set an upstream, and nothing about credentials, which stay
    /// whatever git on the Remote has.
    #[test]
    fn the_push_reaches_a_remote_as_its_exact_script() {
        const HEAD: &str = "cd -- \"$HOME\"/'app' || exit 1\nexport GIT_TERMINAL_PROMPT=0\n";
        let target = |branch: &str, remote: &str, onto: &str, tracked| Target {
            branch: branch.into(),
            remote: remote.into(),
            remote_branch: onto.into(),
            tracking: format!("refs/remotes/{remote}/{onto}"),
            tracked,
            new: !tracked,
        };
        let cases = [
            (
                target("main", "origin", "main", true),
                "exec git --no-pager 'push' 'origin' 'refs/heads/main:refs/heads/main'\n",
            ),
            (
                target("feat/it's", "origin", "feat/it's", false),
                "exec git --no-pager 'push' '-u' 'origin' 'refs/heads/feat/it'\\''s:refs/heads/feat/it'\\''s'\n",
            ),
            (
                target("topic", "upstream", "main", true),
                "exec git --no-pager 'push' 'upstream' 'refs/heads/topic:refs/heads/main'\n",
            ),
        ];
        for (target, want) in cases {
            let args = target.push_args();
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let script = git::write_script("~/app", &args);
            assert_eq!(script, format!("{HEAD}{want}"), "{target:?}");
            assert!(!script.contains("credential"));
        }
    }

    /// The dialog's reads on a Remote, run for real: the Remote's script
    /// under a local `sh` (standing in for ssh) with a `git` that logs each
    /// command and then runs the real one. Every scenario reads the same
    /// target and commits as the Local read of the same repository, and
    /// these are the exact commands it ran, all over the one link. Skips
    /// when `sh` is not on PATH.
    #[test]
    fn the_dialog_reads_over_one_link_exactly_as_it_reads_locally() {
        let have_sh = std::process::Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !have_sh {
            eprintln!("skipped: no sh");
            return;
        }
        let (repo, _remote, url) = repo_and_remote("one");
        let dir = repo.path();
        let home = dir.parent().unwrap().to_string_lossy().replace('\\', "/");
        let leaf = dir.file_name().unwrap().to_string_lossy().into_owned();
        let log = tempfile::tempdir().unwrap();
        let log = log.path().join("git.log");
        let over_sh = |cancel: &Arc<AtomicBool>, leaf: &str| {
            let _ = std::fs::remove_file(&log);
            let script = git::dialogue_script(&format!("~/{leaf}"));
            let exec = "exec git --no-pager \"$@\" </dev/null; fi";
            assert_eq!(script.matches(exec).count(), 1);
            let script = script.replace(exec, "git --no-pager \"$@\" </dev/null; exit $?; fi");
            let fake = "git() { printf '%s\\n' \"$*\" >> \"$GITLOG\"; command git \"$@\"; }\n";
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", &crate::remote::posix_line(&format!("{fake}{script}"))])
                .env("HOME", &home)
                .env("GITLOG", log.to_string_lossy().replace('\\', "/"));
            let read = read_outgoing(git::Reads::over(cmd, cancel, READ_TIMEOUT));
            let ran = std::fs::read_to_string(&log).unwrap_or_default();
            (read, ran)
        };
        let same = |want: &[&str]| {
            let (there, ran) = over_sh(&never(), &leaf);
            assert_eq!(there, outgoing(dir, &never()));
            let want: Vec<String> = want.iter().map(|c| format!("--no-pager {c}")).collect();
            assert_eq!(ran.lines().collect::<Vec<_>>(), want);
            there
        };
        const BRANCH: &str = "symbolic-ref --short -q HEAD";
        const UPSTREAM: &str = "for-each-ref --format=%(upstream:remotename)%1f%(upstream:remoteref)%1f%(upstream) refs/heads/main";
        const ORIGIN: &str = "remote get-url origin";
        const LOG: &str = "log --no-color --format=%h%x1f%s -n201";
        // No origin: the read stops there, with Local's words.
        let err = same(&[BRANCH, UPSTREAM, ORIGIN]).unwrap_err();
        assert!(err.contains("no remote named origin"), "{err}");
        // A branch to publish.
        git(dir, &["remote", "add", "origin", &url]);
        let first = same(&[
            BRANCH,
            UPSTREAM,
            ORIGIN,
            "rev-parse --verify -q refs/remotes/origin/main",
            &format!("{LOG} refs/heads/main --not --remotes=origin"),
        ])
        .unwrap();
        assert!(first.target.new && !first.target.tracked);
        assert_eq!(first.commits.len(), 1);
        // Tracked, one commit ahead.
        git(dir, &["push", "-q", "-u", "origin", "main"]);
        git(dir, &["commit", "--allow-empty", "-m", "two"]);
        let ahead = same(&[
            BRANCH,
            UPSTREAM,
            "rev-parse --verify -q refs/remotes/origin/main",
            &format!("{LOG} refs/remotes/origin/main..refs/heads/main"),
        ])
        .unwrap();
        assert!(!ahead.target.new && ahead.target.tracked);
        assert_eq!(ahead.commits.len(), 1);
        assert_eq!(ahead.commits[0].1, "two");
        // Detached: one read, then the dialog's own words.
        git(dir, &["checkout", "-q", "--detach"]);
        let err = same(&[BRANCH]).unwrap_err();
        assert!(err.starts_with("Detached HEAD"), "{err}");
        // A cancel ends it before anything starts.
        let cancelled = Arc::new(AtomicBool::new(true));
        let (read, ran) = over_sh(&cancelled, &leaf);
        assert_eq!(read.unwrap_err(), "Git cancelled");
        assert_eq!(ran, "");
        // No such directory there: the shell's own words, not "Detached
        // HEAD", and no git ran.
        let (read, ran) = over_sh(&never(), "not here");
        let err = read.unwrap_err();
        assert!(
            err.contains("not here") && !err.contains("Detached"),
            "{err}"
        );
        assert_eq!(ran, "");
    }

    /// From a Remote, the dialog and the push go to the seam (which under
    /// test refuses the network), never to this PC's checkout.
    #[test]
    fn on_a_remote_the_dialog_and_the_push_go_to_the_seam() {
        let ctx = egui::Context::default();
        let mut dialog = PushDialog::open(&ctx, on_box());
        let deadline = std::time::Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while dialog.outgoing.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                dialog.show(ui.ctx(), egui::Id::new("push-test"));
            });
        }
        match &dialog.outgoing {
            Some(Err(e)) => assert!(e.ends_with(crate::remote_probe::UNDER_TEST), "{e}"),
            other => panic!("{other:?}"),
        }
        let target = Target {
            branch: "main".into(),
            remote: "origin".into(),
            remote_branch: "main".into(),
            tracking: "refs/remotes/origin/main".into(),
            tracked: true,
            new: false,
        };
        let err = super::push(&on_box(), &target, &never()).unwrap_err();
        assert!(err.starts_with("Push failed: "), "{err}");
        assert!(err.ends_with(crate::remote_probe::UNDER_TEST), "{err}");
    }

    /// A push that stops without an answer on a Remote may still land
    /// there, and its notice says so; locally the words are as before. A
    /// push git refused reads the same on both Sites.
    #[test]
    fn a_push_stopped_on_a_remote_says_it_may_still_land() {
        let target = Target {
            branch: "main".into(),
            remote: "origin".into(),
            remote_branch: "main".into(),
            tracking: "refs/remotes/origin/main".into(),
            tracked: true,
            new: false,
        };
        let say = |remote, e| pushed(&target, remote, Err(e)).unwrap_err();
        let stopped = say(true, GitError::TimedOut);
        assert_eq!(
            stopped,
            format!("Stopped waiting for the push after 5 minutes. {MAY_LAND}")
        );
        assert_eq!(
            say(true, GitError::Cancelled),
            format!("Stopped waiting for the push. {MAY_LAND}")
        );
        // Never connected, or the keep-alive ended a dead link: the same
        // words, and ssh's own text after them.
        for ssh in [
            "Timeout, server box not responding.",
            "andy@box: Permission denied (publickey).",
        ] {
            assert_eq!(
                say(true, GitError::Ssh(ssh.into())),
                format!("{LINK_FAILED}\n{ssh}")
            );
        }
        assert!(MAY_LAND.starts_with("The commit already landed"));
        assert_eq!(
            say(false, GitError::TimedOut),
            format!("The push timed out after 5 minutes. {RETRY}")
        );
        assert_eq!(
            say(false, GitError::Cancelled),
            format!("Push cancelled. {RETRY}")
        );
        let auth = "remote: Invalid username or token.\nfatal: Authentication failed";
        for remote in [false, true] {
            assert_eq!(
                say(remote, GitError::Failed(auth.into())),
                format!("Push failed:\n{auth}")
            );
            let refused = say(
                remote,
                GitError::Failed(" ! [rejected] main (fetch first)".into()),
            );
            assert!(refused.starts_with("Push REJECTED"), "{refused}");
            assert_eq!(
                pushed(&target, remote, Ok(String::new())).unwrap(),
                "Pushed main → origin/main"
            );
        }
    }
}
