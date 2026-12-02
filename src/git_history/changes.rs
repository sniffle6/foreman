//! Git Changes: the JetBrains Commit tool window (non-modal, no staging
//! area). One `git status` read per refresh, on a cancellable worker; files
//! sit under Conflicts, Changes and Unversioned Files. Checkboxes are this
//! window's own selection, never Git's index: in Changes they pick what
//! Commit takes (none checked: all of it), in Unversioned Files what Add to
//! VCS takes. While shown, the repository watch (`watch.rs`) triggers the
//! refreshes; without one, becoming active does. The tree's context menu
//! (`menu`) acts on the selection; the writes and the commit panel are
//! `commit.rs`, the push dialog `push.rs`.
//!
//! The window shows one Site (`CONTEXT.md`), named by the strip on top
//! (`strip.rs`). Unpinned it follows the last focused terminal of its
//! Project (`WindowManager`). A Remote has no watch and no timer: it re-reads
//! when the window becomes active, on Refresh, and when an agent there goes
//! idle. Its writes and pushes run there through the seam, at the Site each
//! was started on. Delete, Add to .gitignore and Show in Explorer need this
//! PC's files and are off there with a reason; so is the Diff window, for
//! now.
use super::commit::{self, CommitPanel, Limits, Scope, Write};
use super::file_tree::{self, ChangedFile, FileTree, MenuItem, TreeEvent};
use super::push::{self, PushDialog};
use super::strip::{self, Strip};
use super::toolbar::{self, Choice, Glyph, Tool};
use super::{DiffTarget, HistoryAct, Stage, git, watch};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

/// Without a live watch, becoming active re-reads the status unless the last
/// read started this recently.
const REFOCUS_DEBOUNCE: Duration = Duration::from_secs(1);

/// What a toolbar button does.
#[derive(Clone, Copy, PartialEq)]
enum Bar {
    Add,
    Push,
    /// The eye: a chooser, so its click carries which view.
    View,
    Expand,
    Collapse,
}

/// Section headings in display order, each file's diff, and whether its rows
/// carry checkboxes. Conflicts only appear while a merge has them.
const SECTIONS: [(&str, Stage, bool); 3] = [
    ("Conflicts", Stage::Unstaged, false),
    ("Changes", Stage::Local, true),
    ("Unversioned Files", Stage::Untracked, true),
];
// Indices into `SECTIONS`.
const CONFLICTS: usize = 0;
const CHANGES: usize = 1;
const UNVERSIONED: usize = 2;

#[derive(Debug, PartialEq)]
struct Entry {
    section: usize,
    file: ChangedFile,
}

#[derive(Debug, Default, PartialEq)]
struct Parsed {
    branch: Option<String>,
    /// No commit yet (`branch.oid (initial)`).
    unborn: bool,
    entries: Vec<Entry>,
}

struct Status {
    /// Of the raw `git status` bytes (and the merge state): an identical
    /// re-read keeps this Status.
    hash: u64,
    branch: Option<String>,
    unborn: bool,
    merging: bool,
    tree: FileTree,
    /// Parallel to `tree.files`.
    targets: Vec<DiffTarget>,
}

fn status_char(b: u8) -> Result<char, String> {
    match b {
        b'A' | b'M' | b'D' | b'R' | b'C' | b'T' => Ok(b as char),
        _ => Err("Git returned an invalid file status".into()),
    }
}

/// One letter for a file's whole change since HEAD, from its index (`x`)
/// and working-copy (`y`) letters: gone from disk is a deletion; otherwise
/// a new, renamed or copied file stays that; otherwise the working copy
/// has the last word.
fn combined(x: u8, y: u8) -> Result<char, String> {
    let letter = match (x, y) {
        (_, b'D') => b'D',
        (b'A' | b'R' | b'C', _) => x,
        (_, b'.') => x,
        _ => y,
    };
    status_char(letter)
}

/// Parse `git status --porcelain=v2 -z --branch`. A file that is staged and
/// edited again is one entry: Changes compares the working copy with HEAD.
fn parse_status(bytes: &[u8]) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut records = bytes.split(|b| *b == 0).filter(|r| !r.is_empty());
    let incomplete = || "Git returned an incomplete status entry".to_owned();
    while let Some(record) = records.next() {
        let text = String::from_utf8_lossy(record);
        let (kind, rest) = text.split_at(text.find(' ').ok_or_else(incomplete)?);
        let rest = &rest[1..];
        // Ordinary and rename entries end with the path, which may hold spaces.
        let fields = match kind {
            "1" => 8,
            "2" => 9,
            "u" => 10,
            _ => 0,
        };
        let parts: Vec<&str> = rest.splitn(fields.max(1), ' ').collect();
        let file = |status, path: &str, previous| ChangedFile {
            status,
            path: path.to_owned(),
            previous,
        };
        match kind {
            "#" => {
                if let Some(head) = rest.strip_prefix("branch.head ") {
                    parsed.branch = Some(head.to_owned());
                }
                if rest == "branch.oid (initial)" {
                    parsed.unborn = true;
                }
            }
            "?" => parsed.entries.push(Entry {
                section: UNVERSIONED,
                file: file('?', rest, None),
            }),
            "u" => {
                let path = parts.get(9).ok_or_else(incomplete)?;
                parsed.entries.push(Entry {
                    section: CONFLICTS,
                    file: file('U', path, None),
                });
            }
            "1" | "2" => {
                let xy = parts[0].as_bytes();
                let path = parts.get(fields - 1).ok_or_else(incomplete)?;
                let previous = if kind == "2" {
                    let orig = records.next().ok_or_else(incomplete)?;
                    Some(String::from_utf8_lossy(orig).into_owned())
                } else {
                    None
                };
                if xy.len() != 2 {
                    return Err(incomplete());
                }
                parsed.entries.push(Entry {
                    section: CHANGES,
                    file: file(combined(xy[0], xy[1])?, path, previous),
                });
            }
            "!" => {}
            _ => return Err("Git returned an unknown status entry".into()),
        }
    }
    Ok(parsed)
}

const STATUS: [&str; 6] = [
    "status",
    "--porcelain=v2",
    "-z",
    "--branch",
    "--untracked-files=all",
    "--find-renames",
];

/// What the window says for a failed read. ssh's own failure and a Site
/// that cannot run git are shown as they are.
fn read_error(e: git::GitError) -> String {
    match e {
        git::GitError::TooLarge => "Git status exceeds the 32 MiB display limit".to_owned(),
        git::GitError::Failed(stderr) => format!("Cannot read the working tree: {stderr}"),
        other => other.to_string(),
    }
}

/// Why a Remote Site with no directory cannot be read: the Remote is gone,
/// or nothing names a folder there for this Project.
fn no_directory(remote: &str, remotes: &[crate::remote::Remote]) -> String {
    match crate::remote::find(remotes, remote) {
        Err(gone) => format!("Cannot read {remote}: {gone}"),
        Ok(r) => format!(
            "No directory on {} to read: its Session named none, and this Project has \
             no folder here to map one from (Settings > Remotes)",
            r.name
        ),
    }
}

/// Worker-only: read the status and build the sectioned tree. `Ok(None)` when
/// nothing changed since `unchanged`, so the shown tree is kept as is.
/// Locally `git_dir` is found on the first read and reused, so the merge
/// check is one stat, not another Git spawn. On a Remote the whole read is
/// one `ssh`: the merge question rides along with the status.
fn load(
    site: &git::Site,
    cancel: &Arc<AtomicBool>,
    unchanged: Option<u64>,
    flat: bool,
    git_dir: &mut Option<PathBuf>,
) -> Result<Option<Status>, String> {
    let timeout = Duration::from_secs(30);
    let (bytes, merging) = match site {
        git::Site::Local(_) => {
            let read = |args: &[&str], cap| {
                git::output(site, args, cancel, cap, timeout).map_err(read_error)
            };
            if git_dir.is_none() {
                let dir = read(&["rev-parse", "--absolute-git-dir"], 64 * 1024)?;
                *git_dir = Some(PathBuf::from(String::from_utf8_lossy(&dir).trim()));
            }
            let bytes = read(&STATUS, 32 << 20)?;
            let merging = git_dir
                .as_ref()
                .is_some_and(|d| d.join("MERGE_HEAD").exists());
            (bytes, merging)
        }
        // The git dir there is a path on the Remote, never stat'ed here.
        git::Site::Remote { .. } => {
            let merge: &[&str] = &["rev-parse", "-q", "--verify", "MERGE_HEAD"];
            let (answers, bytes) =
                git::output_probed(site, &[merge], &STATUS, cancel, 32 << 20, timeout)
                    .map_err(read_error)?;
            (bytes, answers[0].is_some())
        }
    };
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        merging.hash(&mut h);
        h.finish()
    };
    if unchanged == Some(hash) {
        return Ok(None);
    }
    let parsed = parse_status(&bytes)?;
    let mut sections: Vec<Vec<ChangedFile>> = SECTIONS.iter().map(|_| Vec::new()).collect();
    for entry in parsed.entries {
        sections[entry.section].push(entry.file);
    }
    // Targets follow the tree's file order: section by section, as listed.
    let targets = sections
        .iter()
        .enumerate()
        .flat_map(|(i, files)| {
            files.iter().map(move |f| DiffTarget {
                stage: SECTIONS[i].1,
                commit: String::new(),
                parent: None,
                status: f.status,
                old_path: f.previous.clone(),
                path: f.path.clone(),
                merge: false,
            })
        })
        .collect();
    let tree = FileTree::grouped(
        SECTIONS
            .iter()
            .zip(sections)
            .map(|((name, _, check), files)| (*name, files, *check))
            .collect(),
        flat,
    );
    Ok(Some(Status {
        hash,
        branch: parsed.branch,
        unborn: parsed.unborn,
        merging,
        tree,
        targets,
    }))
}

/// The tree's context-menu actions. Labels (JetBrains' names) and menu
/// order are in `menu`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    ShowDiff,
    Add,
    Resolve,
    Rollback,
    Delete,
    Ignore,
    CopyPath,
    Reveal,
}

fn changed(t: &DiffTarget) -> bool {
    t.stage == Stage::Local
}
fn unversioned(t: &DiffTarget) -> bool {
    t.stage == Stage::Untracked
}
fn conflict(t: &DiffTarget) -> bool {
    t.stage == Stage::Unstaged && t.status == 'U'
}
/// Still on disk to delete.
fn deletable(t: &DiffTarget) -> bool {
    unversioned(t) || (changed(t) && t.status != 'D')
}

/// Why Commit and Amend are off on a Remote until a read there works.
const NOT_READ: &str = "Commit waits for a read of the working tree there: Refresh, or Retry above";

/// Why Show in Explorer is off on a Remote.
const REVEAL_LOCAL: &str = "Explorer shows this PC's files: not on a Remote";

/// The tree's context menu for the selected `files`. Every item is always
/// listed; each is enabled only if it applies to something selected. On a
/// `remote` the items that need this PC's files are off and say why; the
/// git writes and the Diff window run there.
fn menu(
    targets: &[DiffTarget],
    files: &[usize],
    busy: bool,
    remote: bool,
) -> Vec<MenuItem<Action>> {
    let any = |kind: fn(&DiffTarget) -> bool| files.iter().any(|&f| kind(&targets[f]));
    let item = |action, label, enabled, there: &'static str| MenuItem {
        action,
        label,
        enabled: enabled && !(remote && !there.is_empty()),
        why: (remote && !there.is_empty()).then_some(there),
    };
    vec![
        item(Action::ShowDiff, "Show Diff", files.len() == 1, ""),
        item(Action::Add, "Add to VCS", !busy && any(unversioned), ""),
        item(Action::Resolve, "Mark Resolved", !busy && any(conflict), ""),
        item(Action::Rollback, "Rollback…", !busy && any(changed), ""),
        item(
            Action::Delete,
            "Delete…",
            !busy && any(deletable),
            commit::DELETE_LOCAL,
        ),
        item(
            Action::Ignore,
            "Add to .gitignore",
            !busy && any(unversioned),
            commit::IGNORE_LOCAL,
        ),
        item(Action::CopyPath, "Copy Path", !files.is_empty(), ""),
        item(
            Action::Reveal,
            "Show in Explorer",
            files.len() == 1,
            REVEAL_LOCAL,
        ),
    ]
}

/// The paths of the `files` that are `kind`, sorted.
fn paths_of(targets: &[DiffTarget], files: &[usize], kind: fn(&DiffTarget) -> bool) -> Vec<String> {
    let mut paths: Vec<String> = files
        .iter()
        .map(|&f| &targets[f])
        .filter(|t| kind(t))
        .map(|t| t.path.clone())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// The write `action` starts, over just the selected files it applies
/// to. Rollback and Delete are confirmed first (`Confirm`).
fn write(targets: &[DiffTarget], action: Action, files: &[usize]) -> Option<Write> {
    let paths = |kind| paths_of(targets, files, kind);
    let write = match action {
        Action::Add => Write::Track(paths(unversioned)),
        Action::Resolve => Write::Resolve(paths(conflict)),
        Action::Delete => Write::Delete(paths(deletable)),
        Action::Ignore => Write::Ignore(paths(unversioned)),
        Action::Rollback => {
            // A new file leaves the index (kept on disk); a rename's new
            // side does too, while its old side comes back from HEAD.
            let (mut untrack, mut restore) = (Vec::new(), Vec::new());
            for t in files.iter().map(|&f| &targets[f]).filter(|t| changed(t)) {
                if matches!(t.status, 'A' | 'C' | 'R') {
                    untrack.push(t.path.clone());
                } else {
                    restore.push(t.path.clone());
                }
                restore.extend(t.old_path.clone().filter(|_| t.status == 'R'));
            }
            for list in [&mut untrack, &mut restore] {
                list.sort();
                list.dedup();
            }
            Write::Rollback { untrack, restore }
        }
        _ => return None,
    };
    (!write.is_empty()).then_some(write)
}

/// What the next commit takes: the checked Changes files, or all of them
/// when none is (always all of them while merging).
fn scope(status: &Status, checked: &HashSet<String>) -> Scope {
    let changes: Vec<&DiffTarget> = status.targets.iter().filter(|t| changed(t)).collect();
    let picked: Vec<&DiffTarget> = changes
        .iter()
        .copied()
        .filter(|t| checked.contains(&t.path))
        .collect();
    let any = !picked.is_empty() && !status.merging;
    let taken = if any { picked } else { changes };
    let mut paths: Vec<String> = taken
        .iter()
        .flat_map(|t| std::iter::once(t.path.clone()).chain(t.old_path.clone()))
        .collect();
    paths.sort();
    paths.dedup();
    Scope {
        paths,
        files: taken.len(),
        checked: any,
        conflicts: status.targets.iter().any(conflict),
        merging: status.merging,
        unborn: status.unborn,
    }
}

/// Show `path` selected in Explorer; a file that's gone opens its folder.
fn reveal(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer");
        if path.exists() {
            let shown = path.to_string_lossy().replace('/', "\\");
            // Explorer wants the quotes around the path only, after the comma.
            cmd.raw_arg(format!("/select,\"{shown}\""));
        } else if let Some(dir) = path.parent() {
            cmd.arg(dir);
        }
        let _ = cmd.spawn();
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// A Rollback or Delete waiting on the user's OK.
struct Confirm {
    title: &'static str,
    lead: String,
    button: &'static str,
    paths: Vec<String>,
    write: Write,
}
impl Confirm {
    /// The confirm for `write`; `remote` names the Remote it runs on.
    fn new(write: Write, remote: Option<&str>) -> Option<Self> {
        let (title, button, verb, paths) = match &write {
            Write::Rollback { untrack, restore } => {
                let mut paths: Vec<String> = untrack.iter().chain(restore).cloned().collect();
                paths.sort();
                paths.dedup();
                let verb = match remote {
                    Some(name) => format!("Discard the changes on {name} to"),
                    None => "Discard the local changes to".to_owned(),
                };
                ("Rollback Changes", "Rollback", verb, paths)
            }
            Write::Delete(paths) => (
                "Delete Files",
                "Delete",
                "Move to the Recycle Bin".to_owned(),
                paths.clone(),
            ),
            _ => return None,
        };
        let lead = match paths.len() {
            1 => format!("{verb} this file?"),
            n => format!("{verb} these {n} files?"),
        };
        Some(Self {
            title,
            lead,
            button,
            paths,
            write,
        })
    }
    /// One frame of the modal: `Some(true)` confirmed, `Some(false)` cancelled.
    fn show(&self, ctx: &egui::Context, id: egui::Id) -> Option<bool> {
        let th = crate::theme::live(ctx);
        let mut choice = None;
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
            choice = Some(true);
        }
        let modal = egui::Modal::new(id).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.strong(self.title);
            ui.add_space(4.0);
            ui.label(egui::RichText::new(&self.lead).color(th.dim));
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .max_height(220.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for path in &self.paths {
                        ui.label(
                            egui::RichText::new(file_tree::display_path(path))
                                .color(th.text)
                                .monospace(),
                        );
                    }
                });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .button(egui::RichText::new(self.button).color(th.danger))
                    .clicked()
                {
                    choice = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(false);
                }
            });
        });
        if choice.is_none() && modal.should_close() {
            choice = Some(false);
        }
        choice
    }
}

struct Request {
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<(Result<Option<Status>, String>, Option<PathBuf>)>,
    /// Started by the watch: no spinner.
    quiet: bool,
}
impl Drop for Request {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// A Site's own state while the window shows another: switching away and
/// back loses no checks and no half-written message, and a write running
/// there reports back there.
struct Kept {
    checked: HashSet<String>,
    commit: CommitPanel,
    /// Its list, painted again at once on return.
    status: Option<Result<Status, String>>,
    /// A Local Site's watch, left running so a return opens nothing.
    follow: watch::Follow,
    git_dir: Option<PathBuf>,
    /// The watch generation `status` covers.
    seen: Option<u64>,
}

/// Why nothing can be read at `site`, known without starting an ssh: a
/// Remote with no directory. Both Git windows show it with no Retry.
pub(super) fn unreadable(site: &git::Site, remotes: &[crate::remote::Remote]) -> Option<String> {
    let git::Site::Remote { remote, dir } = site else {
        return None;
    };
    dir.is_empty().then(|| no_directory(remote, remotes))
}

/// This PC's directory while `site` is Local.
fn local_dir(site: &Option<git::Site>) -> Option<&Path> {
    match site {
        Some(git::Site::Local(dir)) => Some(dir),
        _ => None,
    }
}

fn remote_name(site: &Option<git::Site>) -> Option<&str> {
    match site {
        Some(git::Site::Remote { remote, .. }) => Some(remote),
        _ => None,
    }
}

/// The commit panel's warning for the Remote shown, from its last Test's
/// git name and email (`remote_git::commit_warning`). Read again only when
/// the Remote, its target or that Test changes, so a frame clones nothing.
#[derive(Default)]
struct Identity {
    /// The Remote's name and target, and the Test generation read.
    key: Option<(String, String, Option<u64>)>,
    warning: Option<String>,
}
impl Identity {
    fn update(&mut self, ctx: &egui::Context, remote: Option<&str>) {
        let Some(name) = remote else {
            if self.key.take().is_some() {
                self.warning = None;
            }
            return;
        };
        let settings = crate::config::live(ctx);
        let Some(r) = settings
            .remotes
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(name))
        else {
            // A Remote that is gone: the read says so.
            self.key = None;
            self.warning = None;
            return;
        };
        let generation = crate::remote_probe::test_generation(&r.target);
        if self
            .key
            .as_ref()
            .is_some_and(|(n, t, g)| *n == r.name && *t == r.target && *g == generation)
        {
            return;
        }
        self.warning = crate::remote_probe::test_entry(&r.target).and_then(|e| match e.last {
            Some(crate::remote_probe::TestOutcome::Ok(report)) => {
                crate::remote_git::commit_warning(&r.name, report.git.as_ref())
            }
            _ => None,
        });
        self.key = Some((r.name.clone(), r.target.clone(), generation));
    }
    fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }
}

pub struct ChangesView {
    /// Recorded during `show`; the owning manager drains them after the draw.
    pub acts: Vec<HistoryAct>,
    /// The Project's directory on this PC: the Local Site.
    home: Option<PathBuf>,
    /// Where git runs; `None` is a Local Site with no directory.
    site: Option<git::Site>,
    /// Keeps `site` whatever terminal is focused.
    pinned: bool,
    /// The Sites this window showed before, by Site.
    kept: HashMap<git::Site, Kept>,
    /// An agent on this Remote went idle: read on the next show.
    due: bool,
    /// Nothing can be read at this Site (a Windows Remote, or a Remote
    /// with no directory): no ssh starts and there is no Retry.
    stuck: bool,
    /// Found by the first read.
    git_dir: Option<PathBuf>,
    request: Option<Request>,
    status: Option<Result<Status, String>>,
    started: Option<Instant>,
    was_active: bool,
    follow: watch::Follow,
    /// The watch's worktree generation the last read covers; `None` until
    /// the watch arrives, which triggers one read for anything missed.
    seen: Option<u64>,
    /// The watch fired during a read: read again when it lands.
    again: bool,
    /// The checked files, by path: this window's own selection, never
    /// written to Git. Survives re-reads; a path that leaves the list
    /// leaves the set.
    checked: HashSet<String>,
    /// What Commit takes; recomputed when the status or the checks change.
    scope: Scope,
    /// Files in a flat list per section instead of directories.
    flat: bool,
    confirm: Option<Confirm>,
    push: Option<PushDialog>,
    commit: CommitPanel,
    identity: Identity,
    #[cfg(test)]
    tree_top: f32,
    #[cfg(test)]
    panel_top: f32,
    strip_cache: strip::Cache,
}
impl Drop for ChangesView {
    fn drop(&mut self) {
        let request = self.request.take();
        let status = self.status.take();
        let kept = std::mem::take(&mut self.kept);
        if request.is_some() || status.is_some() || !kept.is_empty() {
            std::thread::spawn(move || drop((request, status, kept)));
        }
    }
}
impl ChangesView {
    pub fn new(cwd: Option<PathBuf>) -> Self {
        Self {
            acts: Vec::new(),
            site: cwd.clone().map(git::Site::Local),
            home: cwd,
            pinned: false,
            kept: HashMap::new(),
            due: false,
            stuck: false,
            git_dir: None,
            request: None,
            status: None,
            started: None,
            was_active: false,
            follow: watch::Follow::default(),
            seen: None,
            again: false,
            checked: HashSet::new(),
            scope: Scope::default(),
            flat: false,
            confirm: None,
            push: None,
            commit: CommitPanel::new(),
            identity: Identity::default(),
            #[cfg(test)]
            tree_top: 0.0,
            #[cfg(test)]
            panel_top: 0.0,
            strip_cache: strip::Cache::default(),
        }
    }
    /// The Site shown; `None` for a Project with no directory.
    pub(crate) fn site(&self) -> Option<&git::Site> {
        self.site.as_ref()
    }
    pub fn pinned(&self) -> bool {
        self.pinned
    }
    /// The Local Site, or `None` without a directory.
    pub(crate) fn local(&self) -> Option<git::Site> {
        self.home.clone().map(git::Site::Local)
    }
    /// A terminal's Site, taken unless pinned.
    pub(crate) fn follow(&mut self, site: git::Site) {
        if !self.pinned {
            self.set_site(Some(site));
        }
    }
    /// Stay on this Site whatever is focused. The manager saves it
    /// (`HistoryAct::PinToggled`).
    pub(crate) fn pin(&mut self) {
        if !std::mem::replace(&mut self.pinned, true) {
            self.acts.push(HistoryAct::PinToggled);
        }
    }
    /// Follow again: the manager saves that and hands back the last focused
    /// terminal's Site (`HistoryAct::PinToggled`).
    pub(crate) fn unpin(&mut self) {
        if std::mem::take(&mut self.pinned) {
            self.acts.push(HistoryAct::PinToggled);
        }
    }
    /// A Site chosen from the strip's menu: shown and pinned, or the next
    /// focused terminal would take it back. On a Remote the directory is the
    /// Project's there. The manager saves every pick, one made while
    /// already pinned included (`HistoryAct::PinToggled`).
    fn pick(&mut self, ctx: &egui::Context, pick: strip::Pick) {
        let site = match pick {
            strip::Pick::Local => self.local(),
            strip::Pick::Remote(name) => Some(git::Site::on_remote(
                &name,
                None,
                self.home.as_deref(),
                &crate::config::live(ctx).remotes,
            )),
        };
        self.set_site(site);
        self.pinned = true;
        self.acts.push(HistoryAct::PinToggled);
    }
    /// A saved pin: that Site, pinned, even when its Remote is gone (the
    /// read then says so; it never falls back to Local).
    pub(crate) fn restore_pin(&mut self, site: Option<git::Site>) {
        self.set_site(site);
        self.pinned = true;
    }
    /// An agent on Remote `name` went from working to idle: if that is the
    /// Remote shown, read it again.
    pub fn remote_settled(&mut self, name: &str) {
        if let Some(git::Site::Remote { remote, .. }) = &self.site
            && remote.eq_ignore_ascii_case(name)
        {
            self.due = true;
        }
    }
    /// An idle agent asked for a read that has not started yet.
    #[cfg(test)]
    pub(crate) fn read_due(&self) -> bool {
        self.due
    }
    /// Show `site` from now on. Like a directory change, the read in flight
    /// is cancelled. Everything about the Site left is kept: back on it, its
    /// list shows at once, a Local watch that stayed live says what moved
    /// meanwhile, and anything else re-reads over the kept list. A Site
    /// never shown starts blank with a fresh read on the next frame.
    fn set_site(&mut self, site: Option<git::Site>) {
        if self.site == site {
            return;
        }
        let left = Kept {
            checked: std::mem::take(&mut self.checked),
            commit: std::mem::replace(&mut self.commit, CommitPanel::new()),
            status: self.status.take(),
            follow: std::mem::take(&mut self.follow),
            git_dir: self.git_dir.take(),
            seen: self.seen.take(),
        };
        if let Some(old) = self.site.take() {
            self.kept.insert(old, left);
        }
        let back = site.as_ref().and_then(|s| self.kept.remove(s));
        self.site = site;
        // Dropping the request cancels it.
        self.request = None;
        self.again = false;
        self.due = false;
        self.stuck = false;
        // Both were about the Site left.
        self.confirm = None;
        self.push = None;
        self.started = None;
        if let Some(back) = back {
            self.checked = back.checked;
            self.commit = back.commit;
            self.status = back.status;
            self.follow = back.follow;
            self.git_dir = back.git_dir;
            self.seen = back.seen;
            if let Some(Ok(status)) = &mut self.status {
                // Grouping may have changed while away.
                status.tree.set_flat(self.flat);
            }
            if local_dir(&self.site).is_some() && self.follow.alive() {
                self.started = Some(Instant::now());
            }
        }
        self.recheck();
    }
    /// This PC's directory while the Site is Local: what Explorer uses.
    /// `None` on a Remote, so it never opens this PC there. The git writes
    /// and the push dialog take the Site.
    fn cwd(&self) -> Option<&Path> {
        local_dir(&self.site)
    }
    fn remote(&self) -> Option<&str> {
        remote_name(&self.site)
    }
    /// Start a fresh read, cancelling any in flight. The shown status stays
    /// until the new one arrives, so a refresh never blanks the window.
    /// `quiet` reads (from the watch) hide the spinner; callers only start
    /// one when no read is in flight, since cancelling on every event would
    /// starve under steady churn.
    fn refresh(&mut self, ctx: &egui::Context, quiet: bool) {
        self.again = false;
        let Some(site) = self.site.clone() else {
            self.status = Some(Err("This project has no directory".into()));
            return;
        };
        // Known here, so there is no ssh to start.
        let stuck = unreadable(&site, &crate::config::live(ctx).remotes);
        self.stuck = stuck.is_some();
        if let Some(why) = stuck {
            self.request = None;
            self.status = Some(Err(why));
            self.started = Some(Instant::now());
            return;
        }
        let (tx, receiver) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let ctx = ctx.clone();
        let unchanged = match &self.status {
            Some(Ok(status)) => Some(status.hash),
            _ => None,
        };
        let (flat, mut git_dir) = (self.flat, self.git_dir.clone());
        std::thread::spawn(move || {
            let result = load(&site, &stop, unchanged, flat, &mut git_dir);
            if !stop.load(Ordering::Relaxed) {
                let _ = tx.send((result, git_dir));
                ctx.request_repaint();
            }
        });
        // Replacing the request drops (and so cancels) the previous one.
        self.request = Some(Request {
            cancel,
            receiver,
            quiet,
        });
        self.started = Some(Instant::now());
    }
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(request) = &self.request else { return };
        let mut next = match request.receiver.try_recv() {
            Ok((result, git_dir)) => {
                self.git_dir = git_dir;
                match result {
                    Ok(Some(status)) => Ok(status),
                    // Same bytes as shown: keep the tree, rows and all.
                    Ok(None) => {
                        self.request = None;
                        return self.follow_up(ctx);
                    }
                    Err(e) => Err(e),
                }
            }
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Git status worker stopped".into()),
        };
        self.request = None;
        // Carry collapse state and the selection across the re-read.
        if let (Some(Ok(old)), Ok(new)) = (&self.status, &mut next) {
            new.tree.collapse(&old.tree.collapsed_keys());
            new.tree.keep_selection(&old.tree);
        }
        if let Ok(new) = &mut next {
            // Grouping may have changed while the read ran.
            new.tree.set_flat(self.flat);
        }
        let old = std::mem::replace(&mut self.status, Some(next));
        std::thread::spawn(move || drop(old));
        self.recheck();
        self.follow_up(ctx);
    }
    fn follow_up(&mut self, ctx: &egui::Context) {
        if self.again {
            // Quiet is for the watch's reads; a Remote has none, and its
            // half second always shows.
            let quiet = self.remote().is_none();
            self.refresh(ctx, quiet);
        }
    }
    /// After a re-read or a change to `checked`: drop checks on paths no
    /// longer listed, tick the tree to match, and recompute the scope.
    fn recheck(&mut self) {
        let Some(Ok(status)) = &mut self.status else {
            self.scope = Scope::default();
            return;
        };
        let listed: HashSet<&str> = status
            .targets
            .iter()
            .filter(|t| !conflict(t))
            .map(|t| t.path.as_str())
            .collect();
        self.checked.retain(|p| listed.contains(p.as_str()));
        let ticked = status
            .targets
            .iter()
            .enumerate()
            .filter(|(_, t)| !conflict(t) && self.checked.contains(&t.path))
            .map(|(i, _)| i);
        status.tree.set_checked(ticked);
        self.scope = scope(status, &self.checked);
    }
    /// Start `write` at the Site shown; it stays that Site's write to the
    /// end, whatever is shown when it lands. Files it takes out of their
    /// section (Add to VCS, a rolled-back new file) come back unchecked, as
    /// in JetBrains.
    fn start(&mut self, ctx: &egui::Context, write: Write) {
        let Some(site) = self.site.clone() else {
            return;
        };
        let moved = match &write {
            Write::Track(paths) => paths.clone(),
            Write::Rollback { untrack, .. } => untrack.clone(),
            _ => Vec::new(),
        };
        if self.commit.start(ctx, &site, write) {
            for path in &moved {
                self.checked.remove(path);
            }
            self.recheck();
        }
    }
    /// A context-menu choice over `files` (indices into the shown targets).
    /// On a Remote the local-only ones stop here, before a confirm opens;
    /// `commit::run` refuses them there too.
    fn act(&mut self, ctx: &egui::Context, action: Action, files: &[usize]) {
        let Some(Ok(status)) = &self.status else {
            return;
        };
        let local_only = matches!(action, Action::Delete | Action::Ignore | Action::Reveal);
        if local_only && self.remote().is_some() {
            return;
        }
        let targets = &status.targets;
        match action {
            Action::ShowDiff => {
                if let [file] = files {
                    // The Diff window keeps this Site; it never follows.
                    let site = self.site.clone();
                    self.acts
                        .push(HistoryAct::OpenDiff(targets[*file].clone(), site));
                }
            }
            Action::CopyPath => {
                let paths: Vec<_> = files.iter().map(|&f| targets[f].path.as_str()).collect();
                ctx.copy_text(paths.join("\n"));
            }
            Action::Reveal => {
                if let ([file], Some(cwd)) = (files, self.cwd()) {
                    reveal(&cwd.join(&targets[*file].path));
                }
            }
            Action::Rollback | Action::Delete => {
                let remote = remote_name(&self.site);
                self.confirm = write(targets, action, files).and_then(|w| Confirm::new(w, remote));
            }
            Action::Add | Action::Resolve | Action::Ignore => {
                if let Some(write) = write(targets, action, files) {
                    self.start(ctx, write);
                }
            }
        }
    }
    /// The checked Unversioned files: what the toolbar's Add to VCS takes.
    fn checked_unversioned(&self) -> Vec<String> {
        let Some(Ok(status)) = &self.status else {
            return Vec::new();
        };
        let mut paths: Vec<String> = status
            .targets
            .iter()
            .filter(|t| unversioned(t) && self.checked.contains(&t.path))
            .map(|t| t.path.clone())
            .collect();
        paths.sort();
        paths
    }
    pub fn show(&mut self, ui: &mut egui::Ui, rect: egui::Rect, active: bool, base: egui::Id) {
        // Read on first show; then on every watch change while shown, or,
        // with no live watch, whenever the window becomes active.
        let refocused = active
            && !self.was_active
            && self.started.is_none_or(|t| t.elapsed() >= REFOCUS_DEBOUNCE);
        self.was_active = active;
        if self.started.is_none() {
            self.refresh(ui.ctx(), false);
        }
        if std::mem::take(&mut self.due) {
            if self.request.is_none() {
                self.refresh(ui.ctx(), false);
            } else {
                self.again = true;
            }
        }
        // A Remote gets no watch: that is the no-watch path, focus-driven.
        let generation = self
            .follow
            .live(local_dir(&self.site), ui.ctx())
            .map(|w| w.worktree_gen());
        match generation {
            Some(g) if self.seen != Some(g) => {
                self.seen = Some(g);
                if self.request.is_none() {
                    self.refresh(ui.ctx(), true);
                } else {
                    self.again = true;
                }
            }
            Some(_) => {}
            None if refocused && self.request.is_none() => self.refresh(ui.ctx(), false),
            None => {}
        }
        self.poll(ui.ctx());
        let th = crate::theme::live(ui.ctx());
        let zoom = crate::view_scale::ViewScale::from_ctx(ui.ctx());
        let scale = zoom.factor();
        ui.painter().rect_filled(rect, 0.0, th.bg);
        let outer = rect.shrink(zoom.px(8.0));
        self.strip(ui, outer, zoom, base.with("site_menu"));
        // Fixed height whatever the Site, so nothing under it moves.
        let inner = egui::Rect::from_min_max(
            egui::pos2(
                outer.left(),
                (outer.top() + zoom.px(strip::STRIP_H)).min(outer.bottom()),
            ),
            outer.max,
        );
        self.identity.update(ui.ctx(), remote_name(&self.site));
        let on_remote = self.remote().is_some();
        let read = matches!(self.status, Some(Ok(_)));
        let limits = Limits {
            no_commit: (on_remote && !read).then_some(NOT_READ),
            warning: self.identity.warning(),
        };
        // The commit panel is pinned to the bottom; the tree takes the rest.
        let panel_used = {
            let mut panel = ui.new_child(egui::UiBuilder::new().max_rect(inner));
            panel.set_clip_rect(inner.intersect(ui.clip_rect()));
            zoom.apply(&mut panel);
            let (used, outcome) = self.commit.show(
                &mut panel,
                inner,
                self.site.as_ref(),
                &self.scope,
                base,
                &limits,
            );
            // The watch sees the index change; without one, re-read now.
            if outcome.wrote && generation.is_none() {
                if self.request.is_none() {
                    // A Remote's read is a connect: show it, as `follow_up` does.
                    self.refresh(panel.ctx(), !on_remote);
                } else {
                    self.again = true;
                }
            }
            // The panel is the shown Site's (a parked one is not polled), so
            // the commit that asked for this push ran here.
            if outcome.push
                && let Some(site) = &self.site
            {
                self.push = Some(PushDialog::open(panel.ctx(), site.clone()));
            }
            used
        };
        #[cfg(test)]
        {
            self.panel_top = inner.bottom() - panel_used;
        }
        let tree_rect = egui::Rect::from_min_max(
            inner.min,
            egui::pos2(
                inner.right(),
                (inner.bottom() - panel_used - zoom.px(6.0)).max(inner.top()),
            ),
        );
        let mut ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(base)
                .max_rect(tree_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        ui.set_clip_rect(tree_rect.intersect(ui.clip_rect()));
        zoom.apply(&mut ui);
        self.toolbar(&mut ui, scale);
        let busy = self.commit.busy();
        // A dialog owns Enter and Esc while it's up.
        let keys = active && self.confirm.is_none() && self.push.is_none();
        let mut event = None;
        let mut retry = false;
        match &mut self.status {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    match remote_name(&self.site) {
                        Some(name) => ui.label(format!("Reading the working tree on {name}…")),
                        None => ui.label("Reading working tree…"),
                    }
                });
            }
            // On a Remote: the text as ssh or git printed it, to copy, and
            // Retry. Nothing of an earlier list stays under it.
            Some(Err(error)) if on_remote => {
                ui.add(
                    egui::Label::new(egui::RichText::new(error.as_str()).color(th.text))
                        .wrap()
                        .selectable(true),
                );
                if !self.stuck {
                    ui.add_space(zoom.px(4.0));
                    let reading = self.request.is_some();
                    retry = ui
                        .add_enabled(!reading, egui::Button::new("Retry"))
                        .on_hover_text("Read the working tree on the Remote again")
                        .clicked();
                }
            }
            Some(Err(error)) => {
                ui.colored_label(th.dim, error.as_str());
            }
            Some(Ok(status)) if status.tree.files.is_empty() => {
                ui.colored_label(th.dim, "Nothing to commit — the working tree is clean.");
            }
            Some(Ok(status)) => {
                #[cfg(test)]
                {
                    self.tree_top = ui.cursor().top();
                }
                let targets = &status.targets;
                let menu = |files: &[usize]| menu(targets, files, busy, on_remote);
                event = file_tree::show(&mut ui, &mut status.tree, scale, keys, &menu);
            }
        }
        if retry {
            self.refresh(ui.ctx(), false);
        }
        match event {
            Some(TreeEvent::Open(file)) => self.act(ui.ctx(), Action::ShowDiff, &[file]),
            Some(TreeEvent::Act { action, files }) => self.act(ui.ctx(), action, &files),
            Some(TreeEvent::Check { files, on }) => {
                if let Some(Ok(status)) = &self.status {
                    for f in files {
                        let path = status.targets[f].path.clone();
                        if on {
                            self.checked.insert(path);
                        } else {
                            self.checked.remove(&path);
                        }
                    }
                }
                self.recheck();
            }
            None => {}
        }
        if let Some(confirm) = &self.confirm {
            match confirm.show(ui.ctx(), base.with("confirm")) {
                Some(true) => {
                    if let Some(confirm) = self.confirm.take() {
                        self.start(ui.ctx(), confirm.write);
                    }
                }
                Some(false) => self.confirm = None,
                None => {}
            }
        }
        if let Some(dialog) = &mut self.push {
            match dialog.show(ui.ctx(), base.with("push")) {
                push::Choice::Push(target) => {
                    self.push = None;
                    self.start(ui.ctx(), Write::Push(target));
                }
                push::Choice::Cancel => self.push = None,
                push::Choice::Pending => {}
            }
        }
    }
    /// The Site strip: where git runs, the pin, and Refresh (a spinner while
    /// a read the user waits on is in flight).
    fn strip(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        zoom: crate::view_scale::ViewScale,
        menu: egui::Id,
    ) {
        let (name, dir) = strip::label(self.site.as_ref());
        let on_remote = remote_name(&self.site).is_some();
        let refresh_hint = match on_remote {
            true => {
                "Read the working tree there again (one ssh connection). \
                        Also re-reads when this window is focused and when an agent there goes idle."
            }
            false if self.follow.down() => super::refresh_hint(true),
            false => "Read the working tree again. It also re-reads on every change.",
        };
        let reading = self.request.as_ref().is_some_and(|r| !r.quiet);
        let pin_hint = if self.pinned {
            strip::PINNED_HINT
        } else {
            strip::FOLLOW_HINT
        };
        let bar = Strip {
            name,
            dir: &dir,
            remote: on_remote,
            pin: Some(self.pinned),
            pin_hint,
            refresh: Some(if reading {
                strip::Refresh::Reading
            } else {
                strip::Refresh::Ready(refresh_hint)
            }),
            menu,
        };
        let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        zoom.apply(&mut ui);
        let clicked = strip::show(&mut ui, rect, &bar, zoom.factor(), &mut self.strip_cache);
        if let Some(pick) = clicked.site {
            self.pick(ui.ctx(), pick);
        }
        if clicked.pin {
            if self.pinned {
                self.unpin();
            } else {
                self.pin();
            }
        }
        if clicked.refresh {
            self.refresh(ui.ctx(), false);
        }
    }

    /// The header: an icon toolbar (Add to VCS for checked unversioned
    /// files, Push…, the eye with its view options, Expand/Collapse All)
    /// that folds what doesn't fit behind a ">" menu, then the branch and
    /// change count on one truncating line.
    fn toolbar(&mut self, ui: &mut egui::Ui, scale: f32) {
        let th = crate::theme::live(ui.ctx());
        let add = self.checked_unversioned();
        let busy = self.commit.busy();
        let (mut cmds, mut tools) = (Vec::new(), Vec::new());
        let mut tool = |cmd, glyph, label: &str, hint: &str, enabled, on, choices| {
            let (label, hint) = (label.to_owned(), hint.to_owned());
            cmds.push(cmd);
            tools.push(Tool {
                glyph,
                label,
                hint,
                enabled,
                on,
                choices,
            });
        };
        let remote = self.remote().is_some();
        if let Some(Ok(status)) = &self.status {
            if !add.is_empty() {
                let label = format!("Add to VCS ({})", add.len());
                let hint = "Put the checked unversioned files under version control";
                tool(Bar::Add, Glyph::Add, &label, hint, !busy, false, vec![]);
            }
            // One push at a time; and none while a commit is landing, since
            // the dialog would list the outgoing commits without it.
            let can_push = !busy
                && !self.commit.pushing()
                && self.push.is_none()
                && status.branch.as_deref().is_some_and(|b| b != "(detached)");
            let hint = if remote {
                "Review the outgoing commits, then push from the Remote with its own git setup"
            } else {
                "Review the outgoing commits, then push"
            };
            tool(
                Bar::Push,
                Glyph::Push,
                "Push…",
                hint,
                can_push,
                false,
                vec![],
            );
            // The eye: hover for the two ways to show the files.
            let choice = |label: &str, on| Choice {
                label: label.to_owned(),
                on,
            };
            let views = vec![
                choice("Group by directory", !self.flat),
                choice("Flat list", self.flat),
            ];
            tool(Bar::View, Glyph::View, "View", "", true, false, views);
            let hint = "Expand every section and folder";
            tool(
                Bar::Expand,
                Glyph::Expand,
                "Expand All",
                hint,
                true,
                false,
                vec![],
            );
            let hint = "Collapse every section and folder";
            tool(
                Bar::Collapse,
                Glyph::Collapse,
                "Collapse All",
                hint,
                true,
                false,
                vec![],
            );
        }
        let clicked = toolbar::show(ui, &tools, scale).map(|c| (cmds[c.tool], c.choice));
        ui.horizontal(|ui| {
            let font = egui::TextStyle::Body.resolve(ui.style());
            let part = |color| egui::TextFormat {
                font_id: font.clone(),
                color,
                ..Default::default()
            };
            let mut job = egui::text::LayoutJob::default();
            let mut merging = false;
            match &self.status {
                Some(Ok(status)) => {
                    let branch = match status.branch.as_deref() {
                        Some("(detached)") | None => "Detached HEAD".to_owned(),
                        Some(name) => format!("On {name}"),
                    };
                    job.append(&branch, 0.0, part(th.text));
                    let n = status.tree.files.len();
                    let count = if n == 1 {
                        "1 change".to_owned()
                    } else {
                        format!("{n} changes")
                    };
                    job.append(&count, 8.0 * scale, part(th.dim));
                    if status.merging {
                        merging = true;
                        job.append("Merging", 8.0 * scale, part(th.caret));
                    }
                }
                _ => job.append("Working tree", 0.0, part(th.text)),
            }
            let label = ui.add(egui::Label::new(job).truncate());
            if merging {
                label.on_hover_text(
                    "A merge is in progress: Commit takes every change, checked or not",
                );
            }
        });
        let mut add_now = false;
        match clicked {
            Some((Bar::Add, _)) => add_now = true,
            Some((Bar::Push, _)) => {
                if let Some(site) = &self.site {
                    self.push = Some(PushDialog::open(ui.ctx(), site.clone()));
                }
            }
            Some((Bar::View, choice)) => {
                // Choice 1 is the flat list; picking the current view is a no-op.
                let flat = choice == Some(1);
                if flat != self.flat {
                    self.flat = flat;
                    if let Some(Ok(status)) = &mut self.status {
                        status.tree.set_flat(self.flat);
                    }
                }
            }
            Some((bar @ (Bar::Expand | Bar::Collapse), _)) => {
                if let Some(Ok(status)) = &mut self.status {
                    status.tree.set_all_collapsed(bar == Bar::Collapse);
                }
            }
            None => {}
        }
        if add_now {
            self.start(ui.ctx(), Write::Track(add));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_history::tests::git;

    fn flag() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    #[test]
    fn porcelain_v2_puts_every_versioned_change_in_one_section() {
        let z = "# branch.oid (initial)\0# branch.head main\0\
            1 MM N... 100644 100644 100644 h1 h2 src/both sides.rs\0\
            1 .D N... 100644 100644 000000 h1 h2 gone.rs\0\
            1 .A N... 000000 000000 100644 h1 h2 tracked.rs\0\
            1 AD N... 000000 100644 000000 h1 h2 added then gone.rs\0\
            2 RM N... 100644 100644 100644 h1 h2 R100 new name.rs\0old name.rs\0\
            u UU N... 100644 100644 100644 100644 h1 h2 h3 clash.rs\0\
            ? dir/untracked file.txt\0";
        let parsed = parse_status(z.as_bytes()).unwrap();
        assert_eq!(parsed.branch.as_deref(), Some("main"));
        assert!(parsed.unborn);
        let summary: Vec<_> = parsed
            .entries
            .iter()
            .map(|e| {
                let f = &e.file;
                (e.section, f.status, f.path.as_str(), f.previous.as_deref())
            })
            .collect();
        assert_eq!(
            summary,
            [
                (CHANGES, 'M', "src/both sides.rs", None),
                (CHANGES, 'D', "gone.rs", None),
                (CHANGES, 'A', "tracked.rs", None),
                (CHANGES, 'D', "added then gone.rs", None),
                (CHANGES, 'R', "new name.rs", Some("old name.rs")),
                (CONFLICTS, 'U', "clash.rs", None),
                (UNVERSIONED, '?', "dir/untracked file.txt", None),
            ]
        );
        assert!(parse_status(b"2 R. N... 1 1 1 h h R100 new\0").is_err());
        assert!(parse_status(b"1 M\0").is_err());
        assert!(parse_status(b"z what\0").is_err());
        assert_eq!(parse_status(b"").unwrap(), Parsed::default());
    }

    fn repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Changes Test"],
            &["config", "user.email", "changes@example.test"],
            &["config", "commit.gpgsign", "false"],
        ] {
            git(repo.path(), args);
        }
        repo
    }

    #[test]
    fn real_working_tree_reads_sections_and_targets_without_writes() {
        let repo = repo();
        let dir = repo.path();
        let mut git_dir = None;
        let site = git::Site::Local(dir.to_path_buf());
        let empty = load(&site, &flag(), None, false, &mut git_dir)
            .unwrap()
            .unwrap();
        assert!(empty.tree.files.is_empty());
        assert_eq!(empty.branch.as_deref(), Some("main"));
        assert!(empty.unborn && !empty.merging);
        assert!(git_dir.as_ref().is_some_and(|d| d.ends_with(".git")));
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "a\n").unwrap();
        std::fs::write(dir.join("old.rs"), "rename me\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "base"]);
        std::fs::write(dir.join("src/a.rs"), "staged\n").unwrap();
        git(dir, &["add", "src/a.rs"]);
        std::fs::write(dir.join("src/a.rs"), "staged then edited\n").unwrap();
        git(dir, &["mv", "old.rs", "new.rs"]);
        std::fs::write(dir.join("notes.txt"), "untracked\n").unwrap();
        let before = git(dir, &["status", "--porcelain=v1"]);
        let status = load(&site, &flag(), None, false, &mut git_dir)
            .unwrap()
            .unwrap();
        assert_eq!(git(dir, &["status", "--porcelain=v1"]), before);
        assert!(!status.unborn);
        // An identical re-read keeps the shown tree.
        let again = load(&site, &flag(), Some(status.hash), false, &mut git_dir);
        assert!(again.unwrap().is_none());
        let sections: Vec<_> = status
            .tree
            .rows
            .iter()
            .filter(|r| r.section)
            .map(|r| (r.label.as_str(), r.file_count))
            .collect();
        assert_eq!(sections, [("Changes", 2), ("Unversioned Files", 1)]);
        let targets: Vec<_> = status
            .targets
            .iter()
            .map(|t| (t.stage, t.status, t.path.as_str(), t.old_path.as_deref()))
            .collect();
        assert_eq!(
            targets,
            [
                (Stage::Local, 'R', "new.rs", Some("old.rs")),
                (Stage::Local, 'M', "src/a.rs", None),
                (Stage::Untracked, '?', "notes.txt", None),
            ]
        );
        // Every tree file maps to the target at the same index.
        for (file, target) in status.tree.files.iter().zip(&status.targets) {
            assert_eq!((file.status, &file.path), (target.status, &target.path));
        }
        // Nothing checked: Commit takes every change, both sides of the rename.
        let all = scope(&status, &HashSet::new());
        assert_eq!(all.paths, ["new.rs", "old.rs", "src/a.rs"]);
        assert_eq!((all.files, all.checked), (2, false));
        // Checked: just those; a checked unversioned file is not committed.
        let picked = HashSet::from(["src/a.rs".to_owned(), "notes.txt".to_owned()]);
        let some = scope(&status, &picked);
        assert_eq!(some.paths, ["src/a.rs"]);
        assert_eq!((some.files, some.checked), (1, true));
        let not_repo = tempfile::tempdir().unwrap();
        let not_repo = git::Site::Local(not_repo.path().to_path_buf());
        assert!(load(&not_repo, &flag(), None, false, &mut None).is_err());
        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(load(&site, &cancelled, None, false, &mut git_dir).is_err());
    }

    #[test]
    fn menu_items_follow_the_selection_and_writes_take_only_their_files() {
        let target = |stage, status, path: &str, old: Option<&str>| DiffTarget {
            stage,
            commit: String::new(),
            parent: None,
            status,
            old_path: old.map(Into::into),
            path: path.into(),
            merge: false,
        };
        let targets = [
            target(Stage::Unstaged, 'U', "clash.rs", None),
            target(Stage::Local, 'R', "new.rs", Some("old.rs")),
            target(Stage::Local, 'M', "a.rs", None),
            target(Stage::Untracked, '?', "notes.txt", None),
            target(Stage::Local, 'D', "gone.rs", None),
            target(Stage::Local, 'A', "fresh.rs", None),
        ];
        let enabled = |files: &[usize], busy| -> Vec<bool> {
            menu(&targets, files, busy, false)
                .iter()
                .map(|m| m.enabled)
                .collect()
        };
        // Show Diff, Add to VCS, Mark Resolved, Rollback, Delete,
        // Add to .gitignore, Copy Path, Show in Explorer.
        let f = false;
        assert_eq!(enabled(&[2], f), [true, f, f, true, true, f, true, true]);
        assert_eq!(enabled(&[3], f), [true, true, f, f, true, true, true, true]);
        assert_eq!(enabled(&[0], f), [true, f, true, f, f, f, true, true]);
        assert_eq!(enabled(&[4], f), [true, f, f, true, f, f, true, true]);
        assert_eq!(
            enabled(&[0, 2, 3], f),
            [f, true, true, true, true, true, true, f]
        );
        assert_eq!(enabled(&[0, 2, 3], true), [f, f, f, f, f, f, true, f]);
        assert_eq!(enabled(&[], f), [f; 8]);
        // On a Remote the git writes and Show Diff follow the selection as
        // here; Delete, Add to .gitignore and Show in Explorer keep their
        // place, are off, and say why.
        for files in [&[2][..], &[3], &[0], &[0, 2, 3]] {
            let items = menu(&targets, files, false, true);
            let here = menu(&targets, files, false, false);
            for (m, h) in items.iter().zip(&here) {
                assert_eq!(m.action, h.action);
                let local_only =
                    matches!(m.action, Action::Delete | Action::Ignore | Action::Reveal);
                assert_eq!(m.why.is_some(), local_only, "{}", m.label);
                assert_eq!(m.enabled, h.enabled && !local_only, "{} {files:?}", m.label);
            }
        }
        let why = |action| {
            menu(&targets, &[3], false, true)
                .into_iter()
                .find(|m| m.action == action)
                .and_then(|m| m.why)
        };
        assert_eq!(why(Action::Delete), Some(commit::DELETE_LOCAL));
        assert_eq!(why(Action::Ignore), Some(commit::IGNORE_LOCAL));
        assert_eq!(why(Action::Reveal), Some(REVEAL_LOCAL));
        assert!(
            menu(&targets, &[2], false, false)
                .iter()
                .all(|m| m.why.is_none())
        );
        // A mixed selection: each write takes just the files it applies to.
        let all: Vec<usize> = (0..targets.len()).collect();
        let strings = |p: &[&str]| p.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            write(&targets, Action::Add, &all),
            Some(Write::Track(strings(&["notes.txt"])))
        );
        assert_eq!(
            write(&targets, Action::Resolve, &all),
            Some(Write::Resolve(strings(&["clash.rs"])))
        );
        assert_eq!(
            write(&targets, Action::Rollback, &all),
            Some(Write::Rollback {
                untrack: strings(&["fresh.rs", "new.rs"]),
                restore: strings(&["a.rs", "gone.rs", "old.rs"]),
            })
        );
        assert_eq!(
            write(&targets, Action::Delete, &all),
            Some(Write::Delete(strings(&[
                "a.rs",
                "fresh.rs",
                "new.rs",
                "notes.txt"
            ])))
        );
        assert_eq!(
            write(&targets, Action::Ignore, &all),
            Some(Write::Ignore(strings(&["notes.txt"])))
        );
        assert!(write(&targets, Action::Add, &[2]).is_none());
        assert!(write(&targets, Action::ShowDiff, &all).is_none());
        let rollback = || write(&targets, Action::Rollback, &[1]).unwrap();
        let confirm = Confirm::new(rollback(), None).unwrap();
        assert_eq!(confirm.paths, ["new.rs", "old.rs"]);
        assert_eq!(confirm.lead, "Discard the local changes to these 2 files?");
        // On a Remote the one irreversible write there says where.
        let there = Confirm::new(rollback(), Some("box")).unwrap();
        assert_eq!(there.lead, "Discard the changes on box to these 2 files?");
        assert_eq!(there.paths, confirm.paths);
        assert!(Confirm::new(Write::Resolve(Vec::new()), None).is_none());
    }

    fn frame(ctx: &egui::Context, view: &mut ChangesView, active: bool, events: Vec<egui::Event>) {
        frame_wide(ctx, view, active, events, 700.0);
    }
    fn frame_wide(
        ctx: &egui::Context,
        view: &mut ChangesView,
        active: bool,
        events: Vec<egui::Event>,
        width: f32,
    ) {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 400.0));
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(rect),
                events,
                ..Default::default()
            },
            |ui| view.show(ui, rect, active, egui::Id::new("changes-test")),
        );
    }
    fn settle(ctx: &egui::Context, view: &mut ChangesView, active: bool) {
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while view.request.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            frame(ctx, view, active, vec![]);
        }
        assert!(view.request.is_none(), "status read did not finish");
    }

    fn files(view: &ChangesView) -> Vec<String> {
        match &view.status {
            Some(Ok(s)) => s.tree.files.iter().map(|f| f.path.clone()).collect(),
            _ => panic!("no status"),
        }
    }

    #[test]
    fn watched_edits_appear_while_shown_without_a_focus_change() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut view = ChangesView::new(Some(dir.to_path_buf()));
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        // Until the watch is live and its catch-up read has landed.
        while (view.seen.is_none() || view.request.is_some()) && Instant::now() < deadline {
            frame(&ctx, &mut view, true, vec![]);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(files(&view), ["b.txt"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        let mut quiet = false;
        while files(&view).len() < 2 && Instant::now() < deadline {
            frame(&ctx, &mut view, true, vec![]);
            quiet |= view.request.as_ref().is_some_and(|r| r.quiet);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(files(&view), ["a.txt", "b.txt"]);
        assert!(quiet, "watch reads show no spinner");
    }

    #[test]
    fn any_width_lays_out_without_panicking_and_keeps_the_tree() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(
            repo.path().join("a.txt"),
            "a
",
        )
        .unwrap();
        git(repo.path(), &["init", "-b", "main"]);
        let ctx = egui::Context::default();
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        for width in [700.0, 300.0, 140.0, 40.0, 0.0] {
            frame_wide(&ctx, &mut view, true, vec![], width);
        }
        assert_eq!(files(&view), ["a.txt"]);
    }

    fn click_at(ctx: &egui::Context, view: &mut ChangesView, pos: egui::Pos2) {
        frame(ctx, view, true, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let event = egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(ctx, view, true, vec![event]);
        }
    }

    /// Click visible row `label` at `x`.
    fn click_row(ctx: &egui::Context, view: &mut ChangesView, x: f32, label: &str) {
        let y = view_row_y(view, label);
        click_at(ctx, view, egui::pos2(x, y));
    }

    #[test]
    fn refocus_rereads_keeps_selection_and_double_clicks_open_the_diff() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut view = ChangesView::new(Some(dir.to_path_buf()));
        // Without a watch (a network share), focus drives the re-reads.
        view.follow = watch::Follow::off();
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        assert_eq!(files(&view), ["b.txt"]);
        let pos = egui::pos2(200.0, view_row_y(&view, "b.txt"));
        // A single click only selects; the second click of a double opens.
        click_at(&ctx, &mut view, pos);
        assert!(view.acts.is_empty(), "the first click opened early");
        click_at(&ctx, &mut view, pos);
        let [HistoryAct::OpenDiff(target, site)] = view.acts.as_slice() else {
            panic!("expected one OpenDiff act");
        };
        assert_eq!(
            (target.stage, target.path.as_str()),
            (Stage::Untracked, "b.txt")
        );
        assert_eq!(
            site,
            &Some(git::Site::Local(dir.to_path_buf())),
            "the diff opens at this Site"
        );
        // Focus away and back: a new file appears without pressing Refresh,
        // and the selection follows b.txt to its new index.
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        frame(&ctx, &mut view, false, vec![]);
        view.started = Some(Instant::now() - REFOCUS_DEBOUNCE);
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_some(), "refocus must start a read");
        settle(&ctx, &mut view, true);
        assert_eq!(files(&view), ["a.txt", "b.txt"]);
        let Some(Ok(status)) = &view.status else {
            panic!()
        };
        assert_eq!(status.tree.selected(), [1]);
        // Staying active never re-reads; a quick refocus inside the debounce doesn't either.
        frame(&ctx, &mut view, true, vec![]);
        frame(&ctx, &mut view, false, vec![]);
        // The Git read in settle() may already have consumed the debounce.
        view.started = Some(Instant::now());
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_none());
    }

    /// Until the write and the re-read after it have both landed.
    fn settle_write(ctx: &egui::Context, view: &mut ChangesView) {
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while (view.commit.busy() || view.request.is_some()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            frame(ctx, view, true, vec![]);
        }
        assert!(
            !view.commit.busy() && view.request.is_none(),
            "write did not finish"
        );
    }
    fn key(
        ctx: &egui::Context,
        view: &mut ChangesView,
        key: egui::Key,
        modifiers: egui::Modifiers,
    ) {
        let event = egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        frame(ctx, view, true, vec![event]);
    }
    fn stages(view: &ChangesView) -> Vec<(Stage, char, String)> {
        let Some(Ok(status)) = &view.status else {
            panic!()
        };
        let t = &status.targets;
        t.iter()
            .map(|t| (t.stage, t.status, t.path.clone()))
            .collect()
    }

    #[test]
    fn checks_pick_what_add_to_vcs_and_ctrl_enter_commit_take() {
        let repo = repo();
        let dir = repo.path();
        for f in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(f), "x\n").unwrap();
        }
        let ctx = egui::Context::default();
        let mut view = ChangesView::new(Some(dir.to_path_buf()));
        // No watch: each write itself must trigger the re-read.
        view.follow = watch::Follow::off();
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        // Ctrl+A then Space ticks every unversioned file; clicking c.txt's
        // box unticks it. Checking writes nothing to Git.
        key(&ctx, &mut view, egui::Key::A, egui::Modifiers::COMMAND);
        key(&ctx, &mut view, egui::Key::Space, egui::Modifiers::NONE);
        click_row(&ctx, &mut view, 40.0, "c.txt");
        assert_eq!(view.checked_unversioned(), ["a.txt", "b.txt"]);
        assert_eq!(git(dir, &["ls-files"]), "");
        view.start(&ctx, Write::Track(view.checked_unversioned()));
        settle_write(&ctx, &mut view);
        // Added: versioned, new (A) in Changes, unchecked; nothing staged.
        let a = |s: &str| (Stage::Local, 'A', s.to_owned());
        assert_eq!(
            stages(&view),
            [
                a("a.txt"),
                a("b.txt"),
                (Stage::Untracked, '?', "c.txt".into())
            ]
        );
        assert!(view.checked.is_empty());
        assert_eq!(git(dir, &["diff", "--cached", "--name-only"]), "");
        // Tick a.txt's box; Ctrl+Enter commits only it.
        click_row(&ctx, &mut view, 40.0, "a.txt");
        assert_eq!(view.scope.paths, ["a.txt"]);
        view.commit.message = "feat: add a".into();
        let id = egui::Id::new("changes-test").with("commit-message");
        ctx.memory_mut(|m| m.request_focus(id));
        frame(&ctx, &mut view, true, vec![]);
        key(&ctx, &mut view, egui::Key::Enter, egui::Modifiers::COMMAND);
        assert!(view.commit.busy(), "Ctrl+Enter must start the commit");
        settle_write(&ctx, &mut view);
        assert_eq!(git(dir, &["log", "-1", "--format=%s"]), "feat: add a");
        assert_eq!(git(dir, &["show", "--name-only", "--format="]), "a.txt");
        assert!(
            view.commit.message.is_empty(),
            "a commit clears the message"
        );
        assert_eq!(files(&view), ["b.txt", "c.txt"]);
        // Nothing checked now: Commit would take all of Changes, never c.txt.
        assert_eq!(view.scope.paths, ["b.txt"]);
        assert!(!view.scope.checked);
    }

    #[test]
    fn flat_grouping_and_collapse_all_keep_selection_and_checks() {
        let repo = repo();
        let dir = repo.path();
        std::fs::create_dir(dir.join("src")).unwrap();
        for f in ["src/a.rs", "src/b.rs", "top.txt"] {
            std::fs::write(dir.join(f), "x\n").unwrap();
        }
        let ctx = egui::Context::default();
        let mut view = ChangesView::new(Some(dir.to_path_buf()));
        view.follow = watch::Follow::off();
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        click_row(&ctx, &mut view, 200.0, "b.rs");
        click_row(&ctx, &mut view, 58.0, "b.rs");
        let labels = |view: &ChangesView| -> Vec<String> {
            let Some(Ok(s)) = &view.status else { panic!() };
            s.tree
                .visible
                .iter()
                .map(|&r| s.tree.rows[r].label.clone())
                .collect()
        };
        assert_eq!(
            labels(&view),
            ["Unversioned Files", "src", "a.rs", "b.rs", "top.txt"]
        );
        view.flat = true;
        if let Some(Ok(s)) = &mut view.status {
            s.tree.set_flat(true);
        }
        assert_eq!(
            labels(&view),
            ["Unversioned Files", "a.rs", "b.rs", "top.txt"]
        );
        let Some(Ok(s)) = &mut view.status else {
            panic!()
        };
        let paths = |ix: Vec<usize>| -> Vec<String> {
            ix.into_iter()
                .map(|f| s.tree.files[f].path.clone())
                .collect()
        };
        assert_eq!(paths(s.tree.selected()), ["src/b.rs"]);
        assert_eq!(paths(s.tree.checked()), ["src/b.rs"]);
        s.tree.set_all_collapsed(true);
        assert_eq!(labels(&view), ["Unversioned Files"]);
        // A re-read in flat mode stays flat.
        std::fs::write(dir.join("new.txt"), "x\n").unwrap();
        view.refresh(&ctx, false);
        settle(&ctx, &mut view, true);
        let Some(Ok(s)) = &view.status else { panic!() };
        assert!(s.tree.flat);
        assert_eq!(view.checked, HashSet::from(["src/b.rs".to_owned()]));
    }

    /// Screen y of the visible tree row labelled `label` (20px rows at scale
    /// 1), below the toolbar.
    fn view_row_y(view: &ChangesView, label: &str) -> f32 {
        let Some(Ok(status)) = &view.status else {
            panic!()
        };
        let visible = status
            .tree
            .visible
            .iter()
            .position(|&i| status.tree.rows[i].label == label)
            .unwrap();
        view.tree_top + 20.0 * visible as f32 + 10.0
    }

    fn on_box(dir: &str) -> git::Site {
        git::Site::Remote {
            remote: "box".into(),
            dir: dir.into(),
        }
    }

    /// A read in flight, as `refresh` leaves one; returns its cancel flag.
    fn in_flight(view: &mut ChangesView) -> Arc<AtomicBool> {
        let cancel = flag();
        let (_tx, receiver) = mpsc::sync_channel(1);
        view.request = Some(Request {
            cancel: cancel.clone(),
            receiver,
            quiet: false,
        });
        view.started = Some(Instant::now());
        cancel
    }

    /// A pick from the Site menu is a pin: the Site moves at once, focus no
    /// longer moves it, and every pick is saved, a second one included.
    #[test]
    fn a_picked_site_is_shown_and_pinned() {
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let home = PathBuf::from(r"H:\src\app");
        let local = git::Site::Local(home.clone());
        let mut view = ChangesView::new(Some(home));
        view.pick(&ctx, strip::Pick::Remote("box".into()));
        assert_eq!((view.site(), view.pinned()), (Some(&on_box("~/app")), true));
        assert!(matches!(view.acts.as_slice(), [HistoryAct::PinToggled]));
        view.follow(local.clone());
        assert_eq!(view.site(), Some(&on_box("~/app")));
        // Already pinned: the new Site still has to be saved.
        view.acts.clear();
        view.pick(&ctx, strip::Pick::Local);
        assert_eq!((view.site(), view.pinned()), (Some(&local), true));
        assert!(matches!(view.acts.as_slice(), [HistoryAct::PinToggled]));
    }

    /// Follow and pin as pure state: a new Site cancels the read and drops
    /// the old list; each Site keeps its own checks and message; a pin
    /// holds the Site; the same Site again changes nothing.
    #[test]
    fn follow_moves_an_unpinned_site_and_a_pin_holds_it() {
        let home = PathBuf::from(r"H:\src\app");
        let local = git::Site::Local(home.clone());
        let mut view = ChangesView::new(Some(home.clone()));
        assert_eq!(view.site(), Some(&local));
        assert!(!view.pinned());
        let read = in_flight(&mut view);
        view.checked.insert("a.txt".into());
        view.commit.message = "half a message".into();
        // The same Site: the read runs on.
        view.follow(local.clone());
        assert!(!read.load(Ordering::Relaxed) && view.request.is_some());
        view.follow(on_box("~/app"));
        assert_eq!(view.site(), Some(&on_box("~/app")));
        assert!(read.load(Ordering::Relaxed), "the Local read is cancelled");
        assert!(view.request.is_none() && view.status.is_none() && view.started.is_none());
        assert!(view.checked.is_empty() && view.commit.message.is_empty());
        view.commit.message = "box's own".into();
        // Back on Local: its checks and message are as they were.
        view.follow(local.clone());
        assert_eq!(view.checked, HashSet::from(["a.txt".to_owned()]));
        assert_eq!(view.commit.message, "half a message");
        view.follow(on_box("~/app"));
        assert_eq!(view.commit.message, "box's own");
        // Another directory on the same Remote is another Site.
        view.follow(on_box("/srv/app"));
        assert!(view.commit.message.is_empty());
        // Pinned, focus moves nothing; unpinned, the manager is asked for
        // the last terminal's Site.
        view.restore_pin(Some(on_box("/srv/app")));
        view.follow(local.clone());
        assert_eq!(view.site(), Some(&on_box("/srv/app")));
        assert!(view.acts.is_empty());
        view.unpin();
        assert!(!view.pinned());
        assert!(matches!(view.acts.as_slice(), [HistoryAct::PinToggled]));
        view.follow(local.clone());
        assert_eq!(view.site(), Some(&local));
        // A pin on a Remote that is gone stays pinned there.
        let mut restored = ChangesView::new(Some(home));
        let gone = git::Site::Remote {
            remote: "gone".into(),
            dir: "~/app".into(),
        };
        restored.restore_pin(Some(gone.clone()));
        assert_eq!((restored.site(), restored.pinned()), (Some(&gone), true));
    }

    fn seed_remotes(ctx: &egui::Context) {
        let remote = |name: &str, shell| crate::remote::Remote {
            name: name.into(),
            target: format!("me@{name}"),
            shell,
            base: String::new(),
            dirs: Default::default(),
        };
        let settings = crate::config::Settings {
            remotes: vec![
                remote("box", crate::remote::RemoteShell::Posix),
                remote("winbox", crate::remote::RemoteShell::Pwsh),
            ],
            ..Default::default()
        };
        crate::config::seed_live(ctx, &settings);
    }

    /// On a Remote: one read per trigger (becoming active, an agent there
    /// going idle), nothing per frame; a failure replaces the list; a
    /// Windows Remote reads as a Posix one. Under test the seam refuses the
    /// network, so every read there fails as an unreachable Remote would.
    #[test]
    fn a_remote_reads_only_on_its_triggers_and_shows_failures_alone() {
        let repo = repo();
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        assert_eq!(files(&view), ["a.txt"]);
        view.follow(on_box("~/app"));
        frame(&ctx, &mut view, true, vec![]);
        assert!(
            view.request.as_ref().is_some_and(|r| !r.quiet),
            "shown as reading"
        );
        settle(&ctx, &mut view, true);
        let failed = |view: &ChangesView| match &view.status {
            Some(Err(text)) => text.clone(),
            _ => panic!("the old list is still up"),
        };
        assert_eq!(failed(&view), crate::remote_probe::UNDER_TEST);
        // Staying active, and frames, start nothing.
        for _ in 0..5 {
            frame(&ctx, &mut view, true, vec![]);
        }
        assert!(view.request.is_none() && view.seen.is_none());
        // Becoming active again reads (past the debounce).
        frame(&ctx, &mut view, false, vec![]);
        view.started = Some(Instant::now() - REFOCUS_DEBOUNCE);
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_some(), "refocus reads the Remote");
        settle(&ctx, &mut view, true);
        // Another Remote's agent going idle reads nothing; this one's does.
        view.remote_settled("winbox");
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_none());
        view.remote_settled("BOX");
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_some(), "an idle agent there reads it");
        settle(&ctx, &mut view, true);
        // A Windows Remote reads as any Remote does.
        view.follow(git::Site::Remote {
            remote: "winbox".into(),
            dir: r"C:\app".into(),
        });
        frame(&ctx, &mut view, true, vec![]);
        assert!(
            view.request.is_some() && !view.stuck,
            "a Windows Remote is read"
        );
        settle(&ctx, &mut view, true);
        assert_eq!(failed(&view), crate::remote_probe::UNDER_TEST);
        // Back to Local reads its list again, watch and all.
        view.follow(git::Site::Local(repo.path().to_path_buf()));
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        assert_eq!(files(&view), ["a.txt"]);
    }

    /// Frames until the shown commit panel's write lands.
    fn settle_panel(ctx: &egui::Context, view: &mut ChangesView) {
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while view.commit.busy() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            frame(ctx, view, true, vec![]);
        }
        assert!(!view.commit.busy(), "the write did not land");
    }

    /// A write started on a Remote belongs to that Site: a Site change while
    /// it runs neither cancels nor redirects it, the Site shown meanwhile
    /// never hears of it, and its result is waiting on the Remote's own
    /// panel on return. Under test the seam refuses the network, so the
    /// result is that refusal, which also proves it went to the Remote and
    /// not to this PC's checkout.
    #[test]
    fn a_running_write_keeps_its_site_across_a_site_change() {
        let repo = repo();
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let local = git::Site::Local(repo.path().to_path_buf());
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        view.follow(on_box("~/app"));
        view.start(&ctx, Write::Track(vec!["a.txt".into()]));
        assert!(view.commit.busy(), "a Remote write starts");
        // Focus moves to a Local terminal while it runs.
        view.follow(local.clone());
        assert!(!view.commit.busy() && view.commit.notice().is_none());
        assert!(view.kept[&on_box("~/app")].commit.busy());
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        assert_eq!(files(&view), ["a.txt"], "Local is untouched");
        assert!(view.commit.notice().is_none(), "Local never hears of it");
        // Back on the Remote, its result is there.
        view.follow(on_box("~/app"));
        settle_panel(&ctx, &mut view);
        let notice = view.commit.notice().expect("the Remote's result");
        assert!(notice.error, "{notice:?}");
        assert!(notice.text.starts_with("Cannot add to Git"), "{notice:?}");
        assert!(
            notice.text.ends_with(crate::remote_probe::UNDER_TEST),
            "{notice:?}"
        );
        // Local still knows nothing of it, and a.txt was never added here.
        view.follow(local);
        assert!(view.commit.notice().is_none());
        assert!(
            git::output(
                &git::Site::Local(repo.path().to_path_buf()),
                &["ls-files"],
                &flag(),
                1024,
                Duration::from_secs(30)
            )
            .unwrap()
            .is_empty()
        );
    }

    /// An open Rollback confirm belongs to the Site it was asked on: a Site
    /// change drops it, and coming back does not bring it back, so an OK
    /// can never apply to another Site. On a Remote it names the Remote.
    #[test]
    fn a_site_change_drops_an_open_rollback_confirm() {
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(dir, &["add", "a.txt"]);
        git(dir, &["commit", "-m", "base"]);
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        let local = git::Site::Local(dir.to_path_buf());
        let list = || {
            load(&local, &flag(), None, false, &mut None)
                .unwrap()
                .unwrap()
        };
        let mut view = ChangesView::new(Some(dir.to_path_buf()));
        view.follow = watch::Follow::off();
        view.status = Some(Ok(list()));
        view.started = Some(Instant::now());
        view.act(&egui::Context::default(), Action::Rollback, &[0]);
        let confirm = view.confirm.as_ref().expect("a confirm");
        assert!(
            confirm.lead.starts_with("Discard the local changes"),
            "{}",
            confirm.lead
        );
        view.follow(on_box("~/app"));
        assert!(view.confirm.is_none(), "dropped on the Site change");
        // The same list on the Remote asks with the Remote's name.
        view.status = Some(Ok(list()));
        view.act(&egui::Context::default(), Action::Rollback, &[0]);
        let confirm = view.confirm.as_ref().expect("a confirm there");
        assert_eq!(confirm.lead, "Discard the changes on box to this file?");
        view.follow(local);
        assert!(view.confirm.is_none(), "not carried back either");
    }

    /// A Local write parked while a Remote is shown reports against Local:
    /// its failure is on Local's panel on return, and the Remote's panel
    /// never shows it.
    #[test]
    fn a_parked_local_write_reports_against_local() {
        let repo = repo();
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let local = git::Site::Local(repo.path().to_path_buf());
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        view.start(&ctx, Write::Resolve(vec!["never-was.txt".into()]));
        assert!(view.commit.busy());
        view.follow(on_box("~/app"));
        assert!(!view.commit.busy());
        assert!(view.kept[&local].commit.busy(), "parked, still Local's");
        // Frames on the Remote while it finishes; parked, nothing polls it.
        for _ in 0..20 {
            frame(&ctx, &mut view, true, vec![]);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            view.commit.notice().is_none(),
            "the Remote never hears of it"
        );
        view.follow(local);
        settle_panel(&ctx, &mut view);
        let notice = view.commit.notice().expect("Local's result");
        assert!(notice.error, "{notice:?}");
        assert!(
            notice.text.starts_with("Cannot mark resolved"),
            "{notice:?}"
        );
        assert!(notice.text.contains("never-was.txt"), "{notice:?}");
    }

    /// The commit panel on a Remote: no Commit, Commit and Push… or Amend
    /// until a read there has worked, whatever the message says; Local is
    /// not gated by its read.
    #[test]
    fn a_remote_commits_only_over_a_list_it_read() {
        let repo = repo();
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        git(repo.path(), &["add", "a.txt"]);
        git(repo.path(), &["commit", "-m", "base"]);
        std::fs::write(repo.path().join("a.txt"), "b\n").unwrap();
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let local = git::Site::Local(repo.path().to_path_buf());
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        view.follow(on_box("~/app"));
        view.commit.message = "reword".into();
        view.commit.amend = true;
        // The read fails under test, as an unreachable Remote would.
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        assert!(matches!(view.status, Some(Err(_))));
        let ctrl_enter = |view: &mut ChangesView| {
            let id = egui::Id::new("changes-test").with("commit-message");
            ctx.memory_mut(|m| m.request_focus(id));
            frame(&ctx, view, true, vec![]);
            frame(
                &ctx,
                view,
                true,
                vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
            );
        };
        ctrl_enter(&mut view);
        assert!(!view.commit.busy(), "no commit into a checkout not shown");
        // The same list read, and the same keys commit there.
        view.status = Some(Ok(load(&local, &flag(), None, false, &mut None)
            .unwrap()
            .unwrap()));
        view.recheck();
        ctrl_enter(&mut view);
        assert!(
            view.commit.busy(),
            "a read list lets Commit go to the Remote"
        );
        settle_panel(&ctx, &mut view);
        let notice = view.commit.notice().expect("its result");
        assert!(
            notice.text.ends_with(crate::remote_probe::UNDER_TEST),
            "{notice:?}"
        );
    }

    /// On a Remote, Delete, Add to .gitignore and Show in Explorer cannot
    /// run by any route: the menu has them off, a choice that reaches `act`
    /// anyway stops there (no confirm, no write), Explorer has no local
    /// directory to open, and `commit::run` refuses them too.
    #[test]
    fn on_a_remote_the_local_only_actions_reach_nothing() {
        let repo = repo();
        std::fs::write(repo.path().join("notes.txt"), "n\n").unwrap();
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let local = git::Site::Local(repo.path().to_path_buf());
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        // The list a read on the Remote would bring.
        let there = load(&local, &flag(), None, false, &mut None)
            .unwrap()
            .unwrap();
        view.follow(on_box("~/app"));
        view.status = Some(Ok(there));
        view.started = Some(Instant::now());
        view.recheck();
        for action in [Action::Delete, Action::Ignore, Action::Reveal] {
            view.act(&ctx, action, &[0]);
            assert!(view.confirm.is_none() && !view.commit.busy(), "{action:?}");
        }
        assert!(view.cwd().is_none(), "nothing local for Explorer to open");
        // And the git writes do start there.
        view.act(&ctx, Action::Rollback, &[0]);
        assert!(view.confirm.is_none(), "nothing versioned to roll back");
        view.act(&ctx, Action::Add, &[0]);
        assert!(view.commit.busy(), "Add to VCS runs on the Remote");
        settle_panel(&ctx, &mut view);
        assert!(repo.path().join("notes.txt").exists());
        assert!(!repo.path().join(".gitignore").exists());
    }

    /// The commit panel's warning for a Remote whose last Test found git
    /// with no email, and none on Local or before a Test. It is text only:
    /// `CommitPanel::show` never reads it into `ready`.
    #[test]
    fn a_remote_without_a_git_email_warns_without_blocking() {
        let ctx = egui::Context::default();
        // A target of its own: the Test cache is shared by every test.
        let settings = crate::config::Settings {
            remotes: vec![crate::remote::Remote {
                name: "nameless".into(),
                target: "me@nameless-o4cou3".into(),
                shell: crate::remote::RemoteShell::Posix,
                base: String::new(),
                dirs: Default::default(),
            }],
            ..Default::default()
        };
        crate::config::seed_live(&ctx, &settings);
        let mut view = ChangesView::new(Some(PathBuf::from(r"H:\src\app")));
        view.follow = watch::Follow::off();
        let there = git::Site::Remote {
            remote: "Nameless".into(),
            dir: "~/app".into(),
        };
        view.follow(there.clone());
        frame(&ctx, &mut view, true, vec![]);
        assert_eq!(view.identity.warning(), None, "no Test yet");
        let report = crate::remote_probe::TestReport {
            git: Some(crate::remote_probe::GitInfo {
                version: "2.47.3".into(),
                name: "Ann".into(),
                email: String::new(),
            }),
            shell: crate::remote::RemoteShell::Posix,
            login_shell: None,
            curl: true,
            bash: true,
            agents: vec![],
        };
        crate::remote_probe::put_test_entry(
            "me@nameless-o4cou3",
            crate::remote_probe::TestEntry {
                generation: 1,
                running: false,
                last: Some(crate::remote_probe::TestOutcome::Ok(report)),
            },
        );
        frame(&ctx, &mut view, true, vec![]);
        let warning = view.identity.warning().expect("a warning").to_owned();
        assert!(
            warning.starts_with("nameless has no git email set"),
            "{warning}"
        );
        assert!(warning.contains("Settings > Remotes"), "{warning}");
        view.follow(git::Site::Local(PathBuf::from(r"H:\src\app")));
        frame(&ctx, &mut view, true, vec![]);
        assert_eq!(view.identity.warning(), None);
        view.follow(there);
        frame(&ctx, &mut view, true, vec![]);
        assert_eq!(view.identity.warning(), Some(warning.as_str()));
    }

    /// The strip at the window's smallest width, on both Sites: the tree and
    /// the commit panel sit where they did, and the directory is cut from
    /// the left so its end stays.
    #[test]
    fn the_strip_keeps_the_tree_and_panel_in_place_between_sites() {
        // `wm::MIN_W`, the narrowest a window may be dragged to.
        const MIN_W: f32 = 240.0;
        let repo = repo();
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        frame(&ctx, &mut view, true, vec![]);
        settle(&ctx, &mut view, true);
        frame_wide(&ctx, &mut view, true, vec![], MIN_W);
        let local = (view.tree_top, view.panel_top);
        let leaf = repo
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            view.strip_cache.shown.starts_with("Local · …"),
            "{}",
            view.strip_cache.shown
        );
        assert!(
            view.strip_cache.shown.ends_with(&leaf),
            "{}",
            view.strip_cache.shown
        );
        // The same list, as a read on the Remote would bring it.
        let status = view.status.take();
        let dir = "~/projects/a rather long directory name/app";
        view.follow(on_box(dir));
        view.status = status;
        view.started = Some(Instant::now());
        frame_wide(&ctx, &mut view, true, vec![], MIN_W);
        frame_wide(&ctx, &mut view, true, vec![], MIN_W);
        assert!(view.request.is_none());
        assert_eq!((view.tree_top, view.panel_top), local);
        assert!(
            view.strip_cache.shown.starts_with("box · …"),
            "{}",
            view.strip_cache.shown
        );
        assert!(
            view.strip_cache.shown.ends_with("/app"),
            "{}",
            view.strip_cache.shown
        );
        // Wide enough, nothing is cut.
        frame_wide(&ctx, &mut view, true, vec![], 900.0);
        assert_eq!(view.strip_cache.shown, format!("box · {dir}"));
        assert_eq!(view.tree_top, local.0);
    }

    /// A terminal on a Remote with no directory to name: the window names
    /// that Remote and says why, and starts no ssh.
    #[test]
    fn a_remote_with_no_directory_says_so_and_starts_nothing() {
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let mut view = ChangesView::new(Some(PathBuf::from(r"H:\src\app")));
        let failed = |view: &ChangesView| match &view.status {
            Some(Err(text)) => text.clone(),
            _ => panic!("no error shown"),
        };
        view.follow(on_box(""));
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_none() && view.stuck);
        assert!(
            failed(&view).starts_with("No directory on box"),
            "{}",
            failed(&view)
        );
        assert_eq!(view.strip_cache.shown, "box · no directory");
        view.follow(git::Site::Remote {
            remote: "gone".into(),
            dir: String::new(),
        });
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_none() && view.stuck);
        assert!(
            failed(&view).contains("no Remote named \"gone\""),
            "{}",
            failed(&view)
        );
        assert_eq!(view.strip_cache.shown, "gone · no directory");
    }

    /// Local, then a Remote, then Local again: Local's list is back at once
    /// and its watch was never dropped, so nothing is read again. Back on
    /// the Remote, its list shows and a re-read runs over it; the failure
    /// it brings then replaces the list.
    #[test]
    fn a_site_flip_keeps_each_sites_list_and_the_local_watch() {
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let local = git::Site::Local(dir.to_path_buf());
        let mut view = ChangesView::new(Some(dir.to_path_buf()));
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while (view.seen.is_none() || view.request.is_some()) && Instant::now() < deadline {
            frame(&ctx, &mut view, true, vec![]);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(view.follow.alive(), "the watch is live");
        assert_eq!(files(&view), ["b.txt"]);
        let seen = view.seen;
        view.follow(on_box("~/app"));
        assert!(view.status.is_none(), "a Site never shown starts blank");
        // The list a read on the Remote would bring.
        let there = load(&local, &flag(), None, false, &mut None)
            .unwrap()
            .unwrap();
        view.status = Some(Ok(there));
        view.started = Some(Instant::now());
        view.follow(local.clone());
        assert_eq!(files(&view), ["b.txt"], "Local's list, at once");
        assert!(view.follow.alive(), "the same watch, still live");
        assert_eq!(view.seen, seen);
        for _ in 0..5 {
            frame(&ctx, &mut view, true, vec![]);
            assert!(
                view.request.as_ref().is_none_or(|r| r.quiet),
                "no read to wait on"
            );
            assert_eq!(files(&view), ["b.txt"]);
        }
        view.follow(on_box("~/app"));
        assert_eq!(files(&view), ["b.txt"], "the Remote's kept list");
        frame(&ctx, &mut view, true, vec![]);
        assert!(view.request.is_some(), "a Remote re-reads on return");
        assert_eq!(files(&view), ["b.txt"], "over the kept list");
        settle(&ctx, &mut view, true);
        assert!(
            matches!(&view.status, Some(Err(_))),
            "the failure replaces it"
        );
    }

    /// A push started on a Remote belongs to it, as any write does: a Site
    /// change while it runs neither redirects nor cancels it, Local never
    /// hears of it, and its result waits on the Remote's own panel. Under
    /// test the seam refuses the network, so that result is the refusal,
    /// which proves the push went to the Remote and not to this checkout.
    #[test]
    fn a_running_push_keeps_its_site_across_a_site_change() {
        let repo = repo();
        git(repo.path(), &["remote", "add", "origin", "nowhere:repo"]);
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let local = git::Site::Local(repo.path().to_path_buf());
        let target = push::target(&local, &flag()).unwrap();
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        view.follow(on_box("~/app"));
        view.start(&ctx, Write::Push(target));
        assert!(view.commit.pushing(), "a Remote push starts");
        view.follow(local.clone());
        assert!(!view.commit.pushing() && view.commit.notice().is_none());
        assert!(
            view.kept[&on_box("~/app")].commit.pushing(),
            "parked, still the Remote's"
        );
        for _ in 0..20 {
            frame(&ctx, &mut view, true, vec![]);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(view.commit.notice().is_none(), "Local never hears of it");
        view.follow(on_box("~/app"));
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while view.commit.pushing() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            frame(&ctx, &mut view, true, vec![]);
        }
        let notice = view.commit.notice().expect("the Remote's result");
        assert!(notice.error, "{notice:?}");
        assert!(notice.text.starts_with("Push failed: "), "{notice:?}");
        assert!(
            notice.text.ends_with(crate::remote_probe::UNDER_TEST),
            "{notice:?}"
        );
        view.follow(local);
        assert!(view.commit.notice().is_none(), "nor afterwards");
    }

    /// An open push dialog belongs to the Site it was opened on: a Site
    /// change drops it, whether its read is in or still running, and a
    /// running read is cancelled with it (on a Remote, its ssh), so its Push
    /// can never land on another Site.
    #[test]
    fn a_site_change_drops_an_open_push_dialog() {
        let repo = repo();
        git(repo.path(), &["remote", "add", "origin", "nowhere:repo"]);
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let local = git::Site::Local(repo.path().to_path_buf());
        let mut view = ChangesView::new(Some(repo.path().to_path_buf()));
        view.follow = watch::Follow::off();
        let mut loaded = PushDialog::open(&ctx, local.clone());
        assert!(loaded.settle(), "the dialog's read did not finish");
        view.push = Some(loaded);
        view.follow(on_box("~/app"));
        assert!(view.push.is_none(), "a loaded dialog is dropped");
        let stopped = flag();
        view.push = Some(PushDialog::hung(&ctx, stopped.clone()));
        view.follow(local);
        assert!(view.push.is_none(), "a dialog mid-read is dropped");
        let deadline = Instant::now() + crate::git_history::BACKGROUND_DEADLINE;
        while !stopped.load(Ordering::Relaxed) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stopped.load(Ordering::Relaxed), "its read was cancelled");
    }
}
