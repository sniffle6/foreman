//! Read-only Git history: a demand-driven Git stream, pure lane layout, and virtualized native rows.
use eframe::egui;
mod changes;
mod commit;
mod details;
mod diff;
mod diff_view;
mod file_tree;
mod git;
mod push;
mod scope;
mod strip;
mod syntax;
mod toolbar;
pub(crate) mod watch;
pub use changes::ChangesView;
pub use diff_view::{DiffTarget, DiffView, Stage};
pub(crate) use git::Site;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

const BATCH: usize = 512;
const ROW_H: f32 = 28.0;
const LANE_W: f32 = 16.0;
/// Unscaled timeline column widths: the most an author name may take, the
/// spare room over which a metadata column fades out as the subject nears
/// it, the gap after the subject, the tighter gap between name and date, and
/// the subject room a lane graph wider than the pane leaves before the
/// timeline scrolls sideways.
const AUTHOR_W: f32 = 140.0;
const FADE_W: f32 = 32.0;
/// Seconds the subject column takes to slide back left after a wide
/// stretch of graph scrolls off screen.
const EASE_S: f32 = 0.15;
const COL_GAP: f32 = 12.0;
const NAME_GAP: f32 = 6.0;
const MIN_SUBJECT_W: f32 = 120.0;
/// Branch counts above this show a filter field in the scope dropdown.
const FILTER_MIN: usize = 8;
/// Unscaled height of the scope dropdown's menu, fixed from its first frame.
/// The combo's scroll area auto-shrinks to the smaller of last frame's room
/// and this frame's content, so a menu that opens on a spinner and then
/// fills with branches stays spinner-sized and clips every branch row.
const MENU_H: f32 = 360.0;
const COLORS: [egui::Color32; 6] = [
    egui::Color32::from_rgb(116, 176, 164),
    egui::Color32::from_rgb(231, 169, 63),
    egui::Color32::from_rgb(123, 164, 218),
    egui::Color32::from_rgb(205, 133, 161),
    egui::Color32::from_rgb(162, 173, 104),
    egui::Color32::from_rgb(174, 150, 208),
];

#[derive(Debug)]
struct Commit {
    hash: String,
    parents: Vec<String>,
    refs: String,
    author: String,
    date: String,
    /// Committer Unix seconds, for the age shown on recent rows.
    secs: Option<i64>,
    subject: String,
}
#[derive(Debug, PartialEq)]
struct Edge {
    from: usize,
    to: usize,
    color: usize,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Direction {
    Up,
    Down,
}
/// A paint-only stub end on a long edge: ▼ one row below a child whose parent
/// is far away, ▲ one stub above the parent. It carries no jump target.
#[derive(Debug, PartialEq)]
struct Arrow {
    lane: usize,
    color: usize,
    direction: Direction,
    /// ▲ only: the lane it runs down into at the row bottom, when this row's
    /// commit is itself a short child of the parent and has already revived
    /// it. `None` caps a lane that goes live here.
    join: Option<usize>,
}
#[derive(Debug)]
struct Row {
    commit: Commit,
    lane: usize,
    color: usize,
    incoming: Vec<(usize, usize)>,
    outgoing: Vec<Edge>,
    /// ▼ ends a tail lane at this row's bottom; ▲ sits on top of an ordinary
    /// live lane.
    arrows: Vec<Arrow>,
    width: usize,
}
/// A long edge's parent between its stubs: it keeps a color but no lane.
struct Parked {
    color: usize,
}
struct Graph {
    lanes: Vec<(String, usize)>,
    next_color: usize,
    /// Parent distances above this are drawn as stubs, not lanes.
    long: usize,
    /// Rows a ▲ stub runs above its parent.
    stub: usize,
    /// Read but not yet laid out: the lookahead window.
    queue: std::collections::VecDeque<Commit>,
    /// Queue hashes by global read index.
    future: std::collections::HashMap<String, usize>,
    parked: std::collections::HashMap<String, Parked>,
    /// The next commit's lane, opened early so a ▼ tail runs right of it
    /// instead of pushing it aside. It has no edge in from above.
    fresh: Option<String>,
    /// Parked parents a short child revived: they still get a joining ▲ on
    /// the row above them, for the far child's sake.
    revived: std::collections::HashMap<String, usize>,
    read: usize,
    laid: usize,
}
/// Lane key for the one-row tail a ▼ stub runs down below its child. Git
/// hashes never contain NUL, so it cannot match a commit.
const TAIL: &str = "\0tail";
impl Default for Graph {
    fn default() -> Self {
        Self::with_lengths(30, 1)
    }
}
impl Graph {
    fn with_lengths(long: usize, stub: usize) -> Self {
        assert!(long > 0 && stub > 0 && stub < long);
        Self {
            lanes: Vec::new(),
            next_color: 0,
            long,
            stub,
            queue: Default::default(),
            future: Default::default(),
            parked: Default::default(),
            fresh: None,
            revived: Default::default(),
            read: 0,
            laid: 0,
        }
    }
    /// Immediate layout with every edge drawn as a lane.
    #[cfg(test)]
    fn push(&mut self, commit: Commit) -> Row {
        self.layout(commit, false)
    }
    /// Buffers `long` commits of lookahead, so a row is laid out knowing
    /// which of its parents arrive soon; returns at most one final row.
    fn feed(&mut self, commit: Commit) -> Option<Row> {
        self.future.insert(commit.hash.clone(), self.read);
        self.read += 1;
        self.queue.push_back(commit);
        (self.queue.len() > self.long).then(|| self.pop())
    }
    /// Lays out the rest of the window at the end of history. Parents still
    /// parked never arrive and keep only their ▼.
    fn finish(&mut self) -> Vec<Row> {
        let rows = (0..self.queue.len()).map(|_| self.pop()).collect();
        self.parked.clear();
        self.revived.clear();
        rows
    }
    fn pop(&mut self) -> Row {
        let commit = self.queue.pop_front().expect("a buffered commit");
        self.future.remove(&commit.hash);
        let row = self.layout(commit, true);
        self.laid += 1;
        row
    }
    // Before/after frontiers name commits still to be visited. Persistent lanes
    // keep their color when compacted; each parent has exactly one frontier slot.
    // With `collapse`, a parent that is not live and not within `long` rows of
    // lookahead is parked instead of taking a lane.
    fn layout(&mut self, commit: Commit, collapse: bool) -> Row {
        let mut arrows = Vec::new();
        let mut join = None;
        if collapse && let Some(ahead) = self.queue.get(self.stub - 1) {
            // A parked parent `stub` rows ahead goes live under a ▲. If a
            // short child revived it (this row, or one above), it is already
            // live, and the ▲ only runs down into its lane.
            if let Some(&color) = self.revived.get(&ahead.hash) {
                self.revived.remove(&ahead.hash);
                join = Some((ahead.hash.clone(), color));
            } else if commit.parents.contains(&ahead.hash) {
                join = self
                    .parked
                    .get(&ahead.hash)
                    .map(|p| (ahead.hash.clone(), p.color));
            } else if let Some(p) = self.parked.remove(&ahead.hash) {
                arrows.push(Arrow {
                    lane: self.lanes.len(),
                    color: p.color,
                    direction: Direction::Up,
                    join: None,
                });
                self.lanes.push((ahead.hash.clone(), p.color));
            }
        }
        let existing = self.lanes.iter().position(|(h, _)| h == &commit.hash);
        let lane = existing.unwrap_or_else(|| {
            let lane = self.lanes.len();
            let color = match self.parked.remove(&commit.hash) {
                Some(p) => p.color,
                None => {
                    self.next_color += 1;
                    self.next_color - 1
                }
            };
            self.lanes.push((commit.hash.clone(), color));
            lane
        });
        let color = self.lanes[lane].1;
        let fresh = self.fresh.take().is_some_and(|h| h == commit.hash);
        let incoming = self
            .lanes
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != lane || (existing.is_some() && !fresh))
            .map(|(i, (_, c))| (i, *c))
            .collect();
        let before = self.lanes.clone();
        self.lanes.remove(lane);
        // Last row's ▼ tails end here: through the row, arrowhead at the bottom.
        arrows.extend(
            before
                .iter()
                .enumerate()
                .filter(|(_, (h, _))| h == TAIL)
                .map(|(lane, &(_, color))| Arrow {
                    lane,
                    color,
                    direction: Direction::Down,
                    join: None,
                }),
        );
        self.lanes.retain(|(h, _)| h != TAIL);
        let mut down = Vec::new();
        for (i, parent) in commit.parents.iter().enumerate() {
            if self.lanes.iter().any(|(h, _)| h == parent) {
                continue;
            }
            let near = self
                .future
                .get(parent)
                .is_some_and(|&at| at - self.laid <= self.long);
            let parked = self.parked.remove(parent).map(|p| p.color);
            let c = parked.unwrap_or_else(|| {
                if i == 0 {
                    color
                } else {
                    self.next_color += 1;
                    self.next_color - 1
                }
            });
            if collapse && !near {
                self.parked.insert(parent.clone(), Parked { color: c });
                down.push(c);
            } else {
                if parked.is_some() && join.as_ref().is_none_or(|(h, _)| h != parent) {
                    self.revived.insert(parent.clone(), c);
                }
                self.lanes
                    .insert((lane + i).min(self.lanes.len()), (parent.clone(), c));
            }
        }
        let mut outgoing = Vec::new();
        for (from, (hash, c)) in before.iter().enumerate() {
            if from != lane && hash != TAIL {
                let to = self.lanes.iter().position(|(h, _)| h == hash).unwrap();
                outgoing.push(Edge {
                    from,
                    to,
                    color: *c,
                });
            }
        }
        for parent in &commit.parents {
            if let Some(to) = self.lanes.iter().position(|(h, _)| h == parent) {
                outgoing.push(Edge {
                    from: lane,
                    to,
                    color: self.lanes[to].1,
                });
            }
        }
        // A far parent's edge runs into a tail lane right of every continuing
        // lane, and the next row ends it with the ▼. As a real lane for that
        // one row, nothing else is laid out across it. A next commit that
        // would open a new lane opens it now, left of the tail, so the tail
        // never takes its column.
        if !down.is_empty()
            && let Some(next) = self.queue.front()
            && !self.lanes.iter().any(|(h, _)| h == &next.hash)
        {
            let color = match self.parked.remove(&next.hash) {
                Some(p) => p.color,
                None => {
                    self.next_color += 1;
                    self.next_color - 1
                }
            };
            self.lanes.push((next.hash.clone(), color));
            self.fresh = Some(next.hash.clone());
        }
        for color in down {
            outgoing.push(Edge {
                from: lane,
                to: self.lanes.len(),
                color,
            });
            self.lanes.push((TAIL.to_owned(), color));
        }
        // A joining ▲ sits right of every lane at the row top, then runs
        // down into the revived parent's lane at the row bottom.
        if let Some((hash, color)) = join
            && let Some(to) = self.lanes.iter().position(|(h, _)| h == &hash)
        {
            arrows.push(Arrow {
                lane: before.len().max(self.lanes.len()),
                color,
                direction: Direction::Up,
                join: Some(to),
            });
        }
        let stubs = arrows.iter().map(|a| a.lane + 1).max().unwrap_or(0);
        Row {
            width: before.len().max(self.lanes.len()).max(stubs),
            commit,
            lane,
            color,
            incoming,
            outgoing,
            arrows,
        }
    }
}

fn read_commit(reader: &mut impl BufRead) -> Result<Option<Commit>, String> {
    let mut fields = Vec::with_capacity(6);
    for i in 0..6 {
        let mut bytes = Vec::new();
        let n = reader
            .take(1024 * 1024)
            .read_until(0, &mut bytes)
            .map_err(|e| e.to_string())?;
        if n == 0 && i == 0 {
            return Ok(None);
        }
        if bytes.pop() != Some(0) {
            return Err("Git returned an incomplete or oversized history record".into());
        }
        fields.push(String::from_utf8_lossy(&bytes).into_owned());
    }
    let mut f = fields.into_iter();
    let (hash, parents, refs, author, secs) = (
        f.next().unwrap(),
        f.next().unwrap(),
        f.next().unwrap(),
        f.next().unwrap(),
        f.next().unwrap(),
    );
    Ok(Some(Commit {
        hash,
        parents: parents.split_whitespace().map(str::to_owned).collect(),
        refs,
        author,
        date: commit_date(&secs, &chrono::Local),
        secs: secs.trim().parse().ok(),
        subject: f.next().unwrap(),
    }))
}

/// A week: commits younger than this show their age instead of their date.
const AGE_FOR: i64 = 7 * 86400;

/// The date column's text for a commit made `age` seconds ago, while it is
/// recent: `now`, `5m ago`, `3h ago`, `2d ago`, with the seconds until that
/// text changes (never 0). `None` from a week on, and for a commit dated
/// ahead of this PC's clock: those rows show the date.
fn commit_age(age: i64) -> Option<(String, u64)> {
    let (label, unit) = match age {
        i64::MIN..0 | AGE_FOR.. => return None,
        0..60 => return Some(("now".into(), (60 - age) as u64)),
        60..3600 => (format!("{}m ago", age / 60), 60),
        3600..86400 => (format!("{}h ago", age / 3600), 3600),
        _ => (format!("{}d ago", age / 86400), 86400),
    };
    Some((label, (unit - age % unit) as u64))
}

/// Git's `%ct` (committer Unix seconds) as `8/18/2026 10:13 PM` in `tz`.
/// Committer, not author, time: that is what `--date-order` sorts by, so
/// the column reads in the same order as the rows.
fn commit_date<Tz: chrono::TimeZone>(secs: &str, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    secs.trim()
        .parse()
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| {
            t.with_timezone(tz)
                .format("%-m/%-d/%Y %-I:%M %p")
                .to_string()
        })
        .unwrap_or_default()
}

struct Page {
    rows: Vec<Row>,
    end: bool,
    error: Option<String>,
    /// The scope as the worker resolved it; set on a stream's first page.
    resolved: Option<scope::Resolved>,
    /// What the stream was read from, taken before `git log` started; set
    /// on the first page. `None` if Git couldn't say (no pill then).
    fingerprint: Option<scope::Fingerprint>,
    /// A Remote's refs moved while its link was released: the rest cannot
    /// be stitched onto these rows, so read again from the top.
    moved: bool,
}
impl Page {
    fn failed(error: String, end: bool) -> Self {
        Self {
            rows: Vec::new(),
            end,
            error: Some(error),
            resolved: None,
            fingerprint: None,
            moved: false,
        }
    }
}
struct Stream {
    next: mpsc::SyncSender<()>,
    pages: mpsc::Receiver<Page>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// How long a Remote History read keeps its ssh (and `git log` there)
/// waiting for the next page before it lets go. Nothing is left running on
/// the Remote for a window left open; a later scroll reads on in one ssh.
const REMOTE_IDLE: Duration = Duration::from_secs(60);

impl Stream {
    fn start(site: Site, scope: scope::Scope, ctx: egui::Context) -> Self {
        let (next, requests) = mpsc::sync_channel(1);
        let (tx, pages) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        std::thread::spawn(move || {
            let on = place(&site);
            let idle = matches!(site, Site::Remote { .. }).then_some(REMOTE_IDLE);
            let mut open = || git::Reads::streaming(&site, &stop, scope::TIMEOUT);
            let result = stream_history(
                &mut open,
                idle,
                scope,
                on.as_deref(),
                &requests,
                &tx,
                &stop,
                &ctx,
            );
            if let Err(error) = result {
                let _ = tx.send(Page::failed(error, true));
                ctx.request_repaint();
            }
        });
        Self {
            next,
            pages,
            cancel,
        }
    }
}

/// Where a Remote read ran, for its repository check's error: `box, in
/// ~/app`. `None` locally, whose errors read as they always have.
fn place(site: &Site) -> Option<String> {
    match site {
        Site::Local(_) => None,
        Site::Remote { remote, dir } => Some(format!("{remote}, in {dir}")),
    }
}

/// The `git log` a History read streams, after `skip` commits.
fn log_args(revisions: &[String], skip: usize) -> Vec<String> {
    let mut args: Vec<String> = [
        "log",
        // Children before parents, otherwise newest commit first — lines of
        // history interleave by time, as other Git graph clients show them.
        "--date-order",
        "--decorate=short",
        "--no-color",
        "--no-patch",
        "--encoding=UTF-8",
        "--no-show-signature",
        "-z",
        "--format=%H%x00%P%x00%D%x00%an%x00%ct%x00%s",
    ]
    .map(String::from)
    .into();
    if skip > 0 {
        args.push(format!("--skip={skip}"));
    }
    args.extend(revisions.iter().cloned());
    args.push("--".into());
    args
}

type Log = (BufReader<std::process::ChildStdout>, git::Exit);

/// A released Remote read, opened again after the `read` commits it had:
/// `Ok(None)` when the scope's refs moved meanwhile (`first` is the
/// fingerprint the rows were read under), so the rest is another history.
fn reopen<'c>(
    open: &mut dyn FnMut() -> git::Reads<'c>,
    scope: &scope::Scope,
    first: Option<u64>,
    revisions: &[String],
    read: usize,
) -> Result<Option<Log>, String> {
    let mut reads = open();
    let now = scope::read_fingerprint(&mut reads, scope)?;
    if first != Some(now.hash) {
        return Ok(None);
    }
    let args = log_args(revisions, read);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    reads.stream(&args).map(Some).map_err(|e| e.to_string())
}

/// Worker-only: resolve the scope, fingerprint it, then stream `git log` a
/// page per request, all over one link from `open`: a Remote pays one ssh
/// for the whole refresh, later pages included.
///
/// `idle` is a Remote's: after that long with no page asked for, the link
/// is let go (its ssh killed, so nothing waits on the Remote) and the
/// layout so far is kept; the next request opens a new link that goes on
/// after the commits already read (`--skip`), or says the refs moved. A
/// failure past the first page is reported the same resumable way, so the
/// rows stay and a Retry reads on. Locally the stream is held as before.
#[allow(clippy::too_many_arguments)]
fn stream_history<'c>(
    open: &mut dyn FnMut() -> git::Reads<'c>,
    idle: Option<Duration>,
    scope: scope::Scope,
    on: Option<&str>,
    requests: &mpsc::Receiver<()>,
    tx: &mpsc::SyncSender<Page>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let mut reads = open();
    let resolved = scope::resolve(&mut reads, scope, on)?;
    // Before `git log`: refs that move after this are caught by the next
    // watch event, never lost.
    let mut fingerprint = scope::read_fingerprint(&mut reads, &resolved.scope).ok();
    // A link that died is not "Git couldn't say".
    reads.alive().map_err(|e| e.to_string())?;
    if resolved.revisions.is_empty() {
        // An unborn HEAD: nothing to walk, and `git log` would fail on it.
        let _ = tx.send(Page {
            rows: Vec::new(),
            end: true,
            error: None,
            resolved: Some(resolved),
            fingerprint,
            moved: false,
        });
        ctx.request_repaint();
        return Ok(());
    }
    let revisions = resolved.revisions.clone();
    let walked = resolved.scope.clone();
    let first = fingerprint.as_ref().map(|f| f.hash);
    let args = log_args(&revisions, 0);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut log: Option<Log> = Some(reads.stream(&args).map_err(|e| e.to_string())?);
    let mut resolved = Some(resolved);
    // Commits read from git so far: where a reopened log goes on from.
    let mut read = 0;
    // Locally the verdict waits for the end page, as it always has; a
    // Remote's is taken at EOF, so a dead link is never taken for the end.
    let mut verdict: Option<Result<(), git::GitError>> = None;
    let mut graph = Graph::default();
    // Rows `Graph::finish` laid out at EOF that did not fit the page.
    let mut tail = std::collections::VecDeque::new();
    let mut eof = false;
    let release = |log: &mut Option<Log>| {
        if let Some((reader, exit)) = log.take() {
            drop(reader);
            exit.end();
        }
    };
    // The idle wait starts once a page has gone out: the first request is
    // the one that opened the link.
    let mut paged = false;
    let result = (|| {
        loop {
            let asked = match idle {
                Some(wait) if log.is_some() && paged => match if wait.is_zero() {
                    // Zero lets go at once, before looking (tests).
                    Err(mpsc::RecvTimeoutError::Timeout)
                } else {
                    requests.recv_timeout(wait)
                } {
                    Ok(()) => true,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        release(&mut log);
                        requests.recv().is_ok()
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => false,
                },
                _ => requests.recv().is_ok(),
            };
            if !asked || cancel.load(Ordering::Relaxed) {
                break;
            }
            if log.is_none() && !eof {
                match reopen(open, &walked, first, &revisions, read) {
                    Ok(Some(again)) => log = Some(again),
                    Ok(None) => {
                        let _ = tx.send(Page {
                            moved: true,
                            error: None,
                            ..Page::failed(String::new(), false)
                        });
                        ctx.request_repaint();
                        break;
                    }
                    Err(error) => {
                        if tx.send(Page::failed(error, false)).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                        continue;
                    }
                }
            }
            let mut rows = Vec::with_capacity(BATCH);
            let mut failed = None;
            while rows.len() < BATCH {
                if let Some(row) = tail.pop_front() {
                    rows.push(row);
                    continue;
                }
                let Some((reader, _)) = &mut log else { break };
                match read_commit(reader) {
                    Ok(Some(commit)) => {
                        read += 1;
                        rows.extend(graph.feed(commit));
                    }
                    Ok(None) if idle.is_some() => {
                        let (_, exit) = log.take().expect("open");
                        match exit.finish() {
                            Ok(()) => {
                                eof = true;
                                verdict = Some(Ok(()));
                                tail.extend(graph.finish());
                            }
                            Err(e) => {
                                failed = Some(e.to_string());
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        let (_, exit) = log.take().expect("open");
                        eof = true;
                        verdict = Some(exit.finish());
                        tail.extend(graph.finish());
                    }
                    // Locally at once, as it always was.
                    Err(text) if idle.is_none() => return Err(text),
                    Err(text) => {
                        // The real reason first: a dead link or git's own text.
                        let (_, exit) = log.take().expect("open");
                        failed = Some(match exit.finish_within(Duration::from_secs(2)) {
                            Err(e) => e.to_string(),
                            Ok(()) => text,
                        });
                        break;
                    }
                }
            }
            let end = eof && tail.is_empty();
            let error = if end {
                match verdict.take().unwrap_or(Ok(())) {
                    Ok(()) => None,
                    Err(git::GitError::Failed(stderr)) if stderr.is_empty() => {
                        Some("Git history could not be read".into())
                    }
                    Err(e) => Some(e.to_string()),
                }
            } else {
                failed
            };
            if tx
                .send(Page {
                    rows,
                    end,
                    error,
                    resolved: resolved.take(),
                    fingerprint: fingerprint.take(),
                    moved: false,
                })
                .is_err()
            {
                break;
            }
            ctx.request_repaint();
            paged = true;
            if end {
                break;
            }
        }
        Ok(())
    })();
    release(&mut log);
    cancel.store(true, Ordering::Relaxed);
    result
}

/// A running "did the refs move?" read: re-fingerprint, and count new
/// commits if they did. Cancelled on drop.
struct Check {
    cancel: Arc<AtomicBool>,
    /// `None`: same fingerprint. `Some(n)`: changed, `n` new commits.
    result: mpsc::Receiver<Option<usize>>,
}
impl Drop for Check {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl Check {
    /// Both reads over one link: one ssh on a Remote.
    fn start(
        site: Site,
        scope: scope::Scope,
        revisions: Vec<String>,
        old: scope::Fingerprint,
        ctx: egui::Context,
    ) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        std::thread::spawn(move || {
            let mut reads = git::Reads::new(&site, &stop, scope::TIMEOUT);
            let changed = match scope::read_fingerprint(&mut reads, &scope) {
                Ok(now) if now.hash != old.hash => Some(
                    // Reset, rebase, a deleted branch or a tag: changed
                    // with nothing new to count.
                    scope::new_commits(&mut reads, &revisions, &old.tips).unwrap_or(0),
                ),
                _ => None,
            };
            if !stop.load(Ordering::Relaxed) && tx.send(changed).is_ok() {
                ctx.request_repaint();
            }
        });
        Self { cancel, result }
    }
}

/// Why a manual Refresh is on screen: no live watch, or a failed read.
pub(super) fn refresh_hint(unwatched: bool) -> &'static str {
    if unwatched {
        "Live updates are off here (this folder can't be watched right now); \
         re-read by hand. Also re-reads when the window is focused."
    } else {
        "Try the read again"
    }
}

/// The header pill's text for `n` new commits.
fn pill_text(n: usize) -> String {
    match n {
        0 => "↻ History changed".into(),
        1 => "↻ 1 new commit".into(),
        n => format!("↻ {n} new commits"),
    }
}

/// Intents from the Git History or Git Changes window that change sibling
/// windows; drained by `WindowManager::drain_history_acts` after the draw pass.
pub enum HistoryAct {
    /// Show this change in the Diff window, read at this Site (the opening
    /// window's, which the Diff window keeps); `None`: no directory.
    OpenDiff(DiffTarget, Option<Site>),
    /// A Git window was pinned or unpinned, or a pinned one was given
    /// another Site: save the workspace, and give an unpinned window the
    /// last focused terminal's Site.
    PinToggled,
}

/// A Git window that shows one Site and, unpinned, follows the last focused
/// terminal's (`WindowManager::follow_terminal_site`).
pub(crate) trait Follows {
    /// A terminal's Site, taken unless pinned.
    fn follow(&mut self, site: Site);
    /// The Local Site, or `None` without a directory.
    fn local(&self) -> Option<Site>;
    /// An agent on Remote `name` went from working to idle.
    fn remote_settled(&mut self, name: &str);
}
impl Follows for ChangesView {
    fn follow(&mut self, site: Site) {
        ChangesView::follow(self, site)
    }
    fn local(&self) -> Option<Site> {
        ChangesView::local(self)
    }
    fn remote_settled(&mut self, name: &str) {
        ChangesView::remote_settled(self, name)
    }
}
impl Follows for HistoryView {
    fn follow(&mut self, site: Site) {
        HistoryView::follow(self, site)
    }
    fn local(&self) -> Option<Site> {
        HistoryView::local(self)
    }
    fn remote_settled(&mut self, name: &str) {
        HistoryView::remote_settled(self, name)
    }
}

pub struct HistoryView {
    /// Recorded during `show`; the owning manager drains them after the draw.
    pub acts: Vec<HistoryAct>,
    details: details::DetailsView,
    /// The Project's directory on this PC: the Local Site.
    home: Option<PathBuf>,
    /// Where git runs; `None` is a Local Site with no directory.
    site: Option<Site>,
    /// Keeps `site` whatever terminal is focused.
    pinned: bool,
    /// An agent on this Remote went idle: check the refs on the next show.
    due: bool,
    /// Nothing can be read at this Site (a Remote with no directory): no
    /// ssh starts and there is no Retry.
    stuck: bool,
    /// The stream's first page is on its way: the strip shows a spinner
    /// (Local only; a Remote keeps Refresh usable).
    reading: bool,
    /// The next read is the silent re-read at the top: no spinner, as before.
    quiet: bool,
    stream: Option<Stream>,
    pages: Vec<Vec<Row>>,
    count: usize,
    /// `pages` are the previous read's rows, kept painted until this
    /// stream's first page replaces them, so a re-read never blanks.
    stale: bool,
    pending: bool,
    end: bool,
    error: Option<String>,
    /// Graph room shown, in lanes: the widest row on screen, eased down.
    lanes: f32,
    shrink_rate: f32,
    generation: u64,
    /// Theme font size / default, applied to every px dimension below.
    scale: f32,
    /// Last vertical scroll offset, so a zoom keeps the same rows in view.
    scroll_y: f32,
    /// Dragged details pane width in unscaled px; `None` until the first drag.
    /// Clamped when drawn but only written on drag, so a shrink-then-regrow of
    /// the window restores it. Not persisted across restart.
    details_w: Option<f32>,
    /// What the timeline walks. Survives Refresh; a new window starts on
    /// `Current`. Updated from the worker, which may fall back to `Current`.
    scope: scope::Scope,
    /// The resolved scope's name for the header; `None` until the first page.
    label: Option<String>,
    /// The dropdown's branch list, read on a worker each time it opens.
    branches: Option<Result<scope::Branches, String>>,
    branch_rx: Option<mpsc::Receiver<Result<scope::Branches, String>>>,
    /// Whether the dropdown was open last frame, to spot it opening.
    popup_open: bool,
    filter: String,
    /// The shared repository watch of the Local Site; carried across
    /// restarts and Site changes, and never asked while on a Remote, which
    /// has no watch (what `Follow::off` gives: focus drives the checks).
    follow: watch::Follow,
    strip_cache: strip::Cache,
    /// Last frame's `active`; a rising edge re-checks refs when there is no
    /// live watch to say they moved.
    was_active: bool,
    /// The watch's refs generation the shown timeline (or the last check)
    /// covers; `None` makes the next frame check.
    refs_seen: Option<u64>,
    fingerprint: Option<scope::Fingerprint>,
    /// The resolved scope's `git log` revisions, for counting new commits.
    revisions: Vec<String>,
    check: Option<Check>,
    /// Refs moved since the read: `n` new commits (0: changed otherwise).
    pill: Option<usize>,
    #[cfg(test)]
    drawn: std::ops::Range<usize>,
    #[cfg(test)]
    drawn_details_w: f32,
    #[cfg(test)]
    drawn_graph_w: f32,
    #[cfg(test)]
    header_button_h: f32,
    #[cfg(test)]
    refresh_btn: egui::Rect,
    #[cfg(test)]
    scope_rows: Vec<(String, egui::Rect)>,
    #[cfg(test)]
    scope_btn: egui::Rect,
    #[cfg(test)]
    filter_rect: Option<egui::Rect>,
    #[cfg(test)]
    pill_btn: Option<egui::Rect>,
}
impl Drop for HistoryView {
    fn drop(&mut self) {
        // Closing a large history must not free every row on the GUI thread.
        let stream = self.stream.take();
        if let Some(stream) = &stream {
            stream.cancel.store(true, Ordering::Relaxed);
        }
        let pages = std::mem::take(&mut self.pages);
        if stream.is_some() || !pages.is_empty() {
            std::thread::spawn(move || {
                drop(stream);
                drop(pages);
            });
        }
    }
}
impl HistoryView {
    pub fn new(cwd: Option<PathBuf>) -> Self {
        Self {
            acts: Vec::new(),
            details: details::DetailsView::default(),
            site: cwd.clone().map(Site::Local),
            home: cwd,
            pinned: false,
            due: false,
            stuck: false,
            reading: false,
            quiet: false,
            stream: None,
            pages: Vec::new(),
            count: 0,
            stale: false,
            pending: false,
            end: false,
            error: None,
            lanes: 1.0,
            shrink_rate: 0.0,
            generation: 0,
            scale: 1.0,
            scroll_y: 0.0,
            details_w: None,
            scope: scope::Scope::default(),
            label: None,
            branches: None,
            branch_rx: None,
            popup_open: false,
            filter: String::new(),
            follow: watch::Follow::default(),
            strip_cache: strip::Cache::default(),
            was_active: false,
            refs_seen: None,
            fingerprint: None,
            revisions: Vec::new(),
            check: None,
            pill: None,
            #[cfg(test)]
            drawn: 0..0,
            #[cfg(test)]
            drawn_details_w: 0.0,
            #[cfg(test)]
            drawn_graph_w: 0.0,
            #[cfg(test)]
            header_button_h: 0.0,
            #[cfg(test)]
            refresh_btn: egui::Rect::NOTHING,
            #[cfg(test)]
            scope_rows: Vec::new(),
            #[cfg(test)]
            scope_btn: egui::Rect::NOTHING,
            #[cfg(test)]
            filter_rect: None,
            #[cfg(test)]
            pill_btn: None,
        }
    }
    /// The Site shown; `None` for a Project with no directory.
    pub(crate) fn site(&self) -> Option<&Site> {
        self.site.as_ref()
    }
    pub fn pinned(&self) -> bool {
        self.pinned
    }
    pub(crate) fn local(&self) -> Option<Site> {
        self.home.clone().map(Site::Local)
    }
    pub(crate) fn follow(&mut self, site: Site) {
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
            strip::Pick::Remote(name) => Some(Site::on_remote(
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
    pub(crate) fn restore_pin(&mut self, site: Option<Site>) {
        self.set_site(site);
        self.pinned = true;
    }
    /// An agent on Remote `name` went idle: if that is the Remote shown, it
    /// may have committed, so check the refs as a refocus would.
    pub fn remote_settled(&mut self, name: &str) {
        if self.remote().is_some_and(|r| r.eq_ignore_ascii_case(name)) {
            self.due = true;
        }
    }
    /// An idle agent asked for a check that has not run yet.
    #[cfg(test)]
    pub(crate) fn read_due(&self) -> bool {
        self.due
    }
    fn remote(&self) -> Option<&str> {
        match &self.site {
            Some(Site::Remote { remote, .. }) => Some(remote),
            _ => None,
        }
    }
    /// Show `site` from now on: the read in flight is cancelled and a fresh
    /// one starts on the next show, over a blank timeline (another Site's
    /// rows are never shown under this one's strip). The scope carries
    /// over; a branch the new Site lacks falls back to the current one.
    fn set_site(&mut self, site: Option<Site>) {
        if self.site == site {
            return;
        }
        self.site = site;
        self.reset(self.scope.clone(), false);
        self.drop_stale();
        self.label = None;
    }
    /// Ask the worker for the next page. Not after a failure: Retry asks.
    fn request(&mut self) {
        if !self.pending
            && !self.end
            && self.error.is_none()
            && let Some(stream) = &self.stream
        {
            if stream.next.try_send(()).is_ok() {
                self.pending = true;
            }
        }
    }
    fn poll(&mut self, ctx: &egui::Context, refocused: bool) {
        // A Remote gets no watch: that is the no-watch path, focus-driven.
        let refs_gen = match &self.site {
            Some(Site::Local(dir)) => self.follow.live(Some(dir), ctx).map(|w| w.refs_gen()),
            _ => None,
        };
        if self.stream.is_none() && !self.end {
            // Known here, so there is no ssh to start.
            let stuck = match &self.site {
                None => Some("This project has no directory".to_owned()),
                Some(site) => changes::unreadable(site, &crate::config::live(ctx).remotes),
            };
            self.stuck = stuck.is_some();
            if let Some(why) = stuck {
                self.error = Some(why);
                self.end = true;
            } else if let Some(site) = &self.site {
                // Everything after this generation is checked against the
                // fingerprint the stream is about to take.
                self.refs_seen = refs_gen;
                self.stream = Some(Stream::start(site.clone(), self.scope.clone(), ctx.clone()));
                self.reading = !std::mem::take(&mut self.quiet);
                self.request();
            }
        }
        if let Some(stream) = &self.stream {
            match stream.pages.try_recv() {
                Ok(page) if page.moved => {
                    // Refs moved while a Remote's link was let go: the rest
                    // is another history, so read it again from the top.
                    self.restart(ctx, self.scope.clone(), true);
                    return;
                }
                Ok(page) => {
                    self.drop_stale();
                    self.reading = false;
                    self.pending = false;
                    self.end = page.end;
                    self.error = page.error;
                    if let Some(resolved) = page.resolved {
                        self.scope = resolved.scope;
                        self.label = Some(resolved.label);
                        self.revisions = resolved.revisions;
                    }
                    if page.fingerprint.is_some() {
                        self.fingerprint = page.fingerprint;
                    }
                    self.count += page.rows.len();
                    self.join(page.rows);
                }
                Err(mpsc::TryRecvError::Disconnected) if !self.end => {
                    self.drop_stale();
                    self.reading = false;
                    self.pending = false;
                    self.end = true;
                    self.error = Some("Git history worker stopped".into());
                }
                _ => {}
            }
        }
        if let Some(rx) = &self.branch_rx
            && let Ok(branches) = rx.try_recv()
        {
            self.branches = Some(branches);
            self.branch_rx = None;
        }
        self.poll_refs(ctx, refs_gen, refocused);
    }
    /// Add a page's rows. Every page but the last holds `BATCH` rows (rows
    /// are found at `pages[i / BATCH]`), and a page cut short by a failure
    /// does not, so rows are poured into the last page until it is full.
    fn join(&mut self, rows: Vec<Row>) {
        if rows.is_empty() {
            return;
        }
        if self.pages.last().is_none_or(|p| p.len() == BATCH) && rows.len() == BATCH {
            self.pages.push(rows);
            return;
        }
        for row in rows {
            if self.pages.last().is_none_or(|p| p.len() == BATCH) {
                self.pages.push(Vec::with_capacity(BATCH));
            }
            self.pages.last_mut().expect("just pushed").push(row);
        }
    }
    /// Refs moved while shown: re-fingerprint on a worker, and offer the
    /// pill if the timeline is stale. At the top of the timeline there is
    /// nothing to lose, so it just re-reads (JetBrains follows the top the
    /// same way). A generation that moved while hidden is handled here on
    /// the next show. With no live watch, the window becoming active stands
    /// in for a generation change (as Git Changes re-reads on focus).
    fn poll_refs(&mut self, ctx: &egui::Context, refs_gen: Option<u64>, refocused: bool) {
        if let Some(check) = &self.check {
            match check.result.try_recv() {
                Ok(Some(_)) if self.scroll_y <= 0.5 => {
                    self.restart(ctx, self.scope.clone(), true);
                    self.quiet = true;
                    return;
                }
                Ok(changed) => self.pill = changed,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
            self.check = None;
        }
        // An idle agent's ask waits here until it can run, then runs once.
        let due = match refs_gen {
            Some(generation) => self.refs_seen != Some(generation),
            None => refocused || self.due,
        };
        // A Remote read that failed with nothing shown (unreachable, say) is
        // read again, as Git Changes reads again on focus; it has no
        // fingerprint to check.
        if due && self.remote().is_some() && self.count == 0 && self.error.is_some() && !self.stuck
        {
            self.restart(ctx, self.scope.clone(), false);
            return;
        }
        if due && let (Some(old), Some(site)) = (&self.fingerprint, &self.site) {
            self.due = false;
            if refs_gen.is_some() {
                self.refs_seen = refs_gen;
            }
            self.check = Some(Check::start(
                site.clone(),
                self.scope.clone(),
                self.revisions.clone(),
                old.clone(),
                ctx.clone(),
            ));
        }
    }
    /// Start over on `scope`. The old rows stay painted until the new
    /// stream's first page lands (then retire off the GUI thread), and the
    /// details pane keeps its width. A scope change keeps the selected
    /// commit (it is still a valid commit); Refresh clears it.
    fn restart(&mut self, ctx: &egui::Context, scope: scope::Scope, keep_selection: bool) {
        self.reset(scope, keep_selection);
        ctx.request_repaint();
    }
    /// [`restart`](Self::restart) without the repaint.
    fn reset(&mut self, scope: scope::Scope, keep_selection: bool) {
        let generation = self.generation + 1;
        let fresh = Self::new(self.home.clone());
        let mut old = std::mem::replace(self, fresh);
        self.site = old.site.take();
        self.pinned = old.pinned;
        self.acts = std::mem::take(&mut old.acts);
        self.details_w = old.details_w;
        self.follow = std::mem::take(&mut old.follow);
        self.was_active = old.was_active;
        self.pages = std::mem::take(&mut old.pages);
        self.count = std::mem::take(&mut old.count);
        self.stale = true;
        (self.lanes, self.shrink_rate) = (old.lanes, old.shrink_rate);
        self.scope = scope;
        // The old name stays until the worker resolves the new scope.
        self.label = old.label.take();
        if keep_selection {
            std::mem::swap(&mut self.details, &mut old.details);
        }
        if let Some(stream) = &old.stream {
            stream.cancel.store(true, Ordering::Relaxed);
        }
        std::thread::spawn(move || drop(old));
        self.generation = generation;
    }
    /// The new read has its first page: retire the held rows off the GUI
    /// thread.
    fn drop_stale(&mut self) {
        if std::mem::take(&mut self.stale) {
            self.count = 0;
            let pages = std::mem::take(&mut self.pages);
            if !pages.is_empty() {
                std::thread::spawn(move || drop(pages));
            }
        }
    }

    fn load_branches(&mut self, ctx: &egui::Context) {
        self.filter.clear();
        self.branch_rx = None;
        let Some(site) = self.site.clone() else {
            self.branches = Some(Err("This project has no directory".into()));
            return;
        };
        if self.stuck {
            self.branches = self.error.clone().map(Err);
            return;
        }
        self.branches = None;
        let (tx, rx) = mpsc::sync_channel(1);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let cancel = Arc::new(AtomicBool::new(false));
            let mut reads = git::Reads::new(&site, &cancel, scope::TIMEOUT);
            let _ = tx.send(scope::branches(&mut reads));
            ctx.request_repaint();
        });
        self.branch_rx = Some(rx);
    }

    /// The dropdown's rows; returns the scope the human clicked.
    fn scope_menu(&mut self, ui: &mut egui::Ui) -> Option<scope::Scope> {
        use scope::Scope;
        let th = crate::theme::live(ui.ctx());
        let s = crate::view_scale::ViewScale::from_ctx(ui.ctx()).factor();
        ui.set_min_width(220.0 * s);
        ui.set_min_height(MENU_H * s);
        #[cfg(test)]
        {
            self.scope_rows.clear();
            self.filter_rect = None;
        }
        let mut pick = None;
        let current = match &self.branches {
            Some(Ok(b)) => scope::current_row(b.head.as_deref(), b.upstream.as_deref()),
            _ => "Current branch".to_string(),
        };
        for (scope, text) in [
            (Scope::Current, current),
            (Scope::Local, "Local branches".to_string()),
            (Scope::All, "All".to_string()),
        ] {
            let response = menu_row(ui, self.scope == scope, &text);
            #[cfg(test)]
            self.scope_rows.push((text.clone(), response.rect));
            if response.clicked() {
                pick = Some(scope);
            }
        }
        ui.separator();
        let branches = self.branches.take();
        match &branches {
            None => {
                ui.spinner();
            }
            Some(Err(error)) => {
                ui.colored_label(th.dim, error);
            }
            Some(Ok(b)) => {
                if b.local.len() + b.cards.len() + b.remote.len() > FILTER_MIN {
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut self.filter)
                            .hint_text("filter…")
                            .desired_width(f32::INFINITY),
                    );
                    #[cfg(test)]
                    {
                        self.filter_rect = Some(field.rect);
                    }
                    #[cfg(not(test))]
                    let _ = field;
                }
                let needle = self.filter.to_lowercase();
                for (heading, refs) in [
                    ("LOCAL", &b.local),
                    ("CARDS", &b.cards),
                    ("REMOTE", &b.remote),
                ] {
                    let shown: Vec<&String> = refs
                        .iter()
                        .filter(|r| scope::short(r).to_lowercase().contains(&needle))
                        .collect();
                    if shown.is_empty() {
                        continue;
                    }
                    ui.label(egui::RichText::new(heading).small().color(th.dim));
                    for r in shown {
                        let scope = Scope::Branch(r.clone());
                        let response = menu_row(ui, self.scope == scope, scope::short(r));
                        #[cfg(test)]
                        self.scope_rows
                            .push((scope::short(r).to_string(), response.rect));
                        if response.clicked() {
                            pick = Some(scope);
                        }
                    }
                }
            }
        }
        self.branches = branches;
        if pick.is_some() {
            ui.close();
        }
        pick
    }
    /// The Site strip: where git runs, the pin, and Refresh (a spinner while
    /// the first page of a read, or a Remote's ref check, is on its way).
    /// Returns whether Refresh was clicked.
    fn strip(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        zoom: crate::view_scale::ViewScale,
        menu: egui::Id,
    ) -> bool {
        let (name, dir) = strip::label(self.site.as_ref());
        let on_remote = self.remote().is_some();
        let refresh_hint = match on_remote {
            true => {
                "Read the history there again (one ssh connection). Also re-checks \
                 when this window is focused and when an agent there goes idle."
            }
            false if self.follow.down() => refresh_hint(true),
            false => "Read the history again. It also updates when refs move.",
        };
        // A Remote's read can hang on a live link: its Refresh stays a
        // button (the header's spinner shows the read).
        let reading = self.reading && !on_remote;
        let bar = strip::Strip {
            name,
            dir: &dir,
            remote: on_remote,
            pin: Some(self.pinned),
            pin_hint: if self.pinned {
                strip::PINNED_HINT
            } else {
                strip::FOLLOW_HINT
            },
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
        #[cfg(test)]
        {
            self.refresh_btn = clicked.refresh_at.unwrap_or(egui::Rect::NOTHING);
            self.header_button_h = self.refresh_btn.height();
        }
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
        clicked.refresh
    }
    pub fn show(&mut self, ui: &mut egui::Ui, rect: egui::Rect, active: bool, base: egui::Id) {
        let refocused = active && !self.was_active;
        self.was_active = active;
        self.poll(ui.ctx(), refocused);
        let th = crate::theme::live(ui.ctx());
        let zoom = crate::view_scale::ViewScale::from_ctx(ui.ctx());
        let s = zoom.factor();
        let rescroll = (s != self.scale).then(|| self.scroll_y * s / self.scale);
        self.scale = s;
        ui.painter().rect_filled(rect, 0.0, th.bg);
        let outer = rect.shrink(zoom.px(8.0));
        let refresh = self.strip(ui, outer, zoom, base.with("site_menu"));
        let on_remote = self.remote().is_some();
        let body = egui::Rect::from_min_max(
            egui::pos2(
                outer.left(),
                (outer.top() + zoom.px(strip::STRIP_H)).min(outer.bottom()),
            ),
            outer.max,
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(base)
                .max_rect(body)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_clip_rect(rect.intersect(ui.clip_rect()));
        zoom.apply(&mut child);
        let mut reload = false;
        let mut pick = None;
        #[cfg(test)]
        {
            self.pill_btn = None;
        }
        child.horizontal(|ui| {
            let label = self.label.clone().unwrap_or_else(|| "…".into());
            let combo = egui::ComboBox::from_id_salt(base.with("scope"))
                .selected_text(egui::RichText::new(label).color(th.text).strong())
                // Clicks in the filter field must not close it; rows close it
                // themselves with `ui.close()`.
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                // The combo's own scroll area holds the whole list; a second
                // `ScrollArea` nested inside it collapses to a sliver.
                .height(MENU_H * s)
                .popup_style(zoom.popup_style())
                .show_ui(ui, |ui| self.scope_menu(ui));
            #[cfg(test)]
            {
                self.scope_btn = combo.response.rect;
            }
            let open = combo.inner.is_some();
            if open && !self.popup_open {
                self.load_branches(ui.ctx());
            }
            self.popup_open = open;
            pick = combo.inner.flatten();
            ui.label(
                egui::RichText::new(format!(
                    "{} commits{}",
                    self.count,
                    if self.end { "" } else { " loaded" }
                ))
                .color(th.dim),
            );
            if self.pending || (on_remote && self.check.is_some()) {
                ui.spinner();
            }
            if let Some(n) = self.pill {
                let pill = ui
                    .add(
                        egui::Button::new(egui::RichText::new(pill_text(n)).color(th.text))
                            .fill(th.border_focus.gamma_multiply(0.35))
                            .corner_radius(10.0 * s),
                    )
                    .on_hover_text("Refs moved since this was read; click to re-read");
                #[cfg(test)]
                {
                    self.pill_btn = Some(pill.rect);
                }
                reload |= pill.clicked();
            }
        });
        if refresh || reload {
            // The pill keeps the selected commit; Refresh starts clean.
            self.restart(child.ctx(), self.scope.clone(), reload && !refresh);
            return;
        }
        if let Some(scope) = pick
            && scope != self.scope
        {
            self.restart(child.ctx(), scope, true);
            return;
        }
        // On a Remote with nothing read: the text as ssh or git printed it,
        // to copy, and Retry. A failure after rows keeps them, and says so
        // at the end of the list.
        if on_remote
            && self.count == 0
            && let Some(error) = &self.error
        {
            child.add(
                egui::Label::new(egui::RichText::new(error.as_str()).color(th.text))
                    .wrap()
                    .selectable(true),
            );
            if !self.stuck {
                child.add_space(zoom.px(4.0));
                let retry = child
                    .button("Retry")
                    .on_hover_text("Read the history on the Remote again")
                    .clicked();
                if retry {
                    self.restart(child.ctx(), self.scope.clone(), false);
                }
            }
            return;
        }
        let late = on_remote && self.error.is_some();
        if !late && let Some(error) = &self.error {
            child.colored_label(th.dim, error);
        }
        if self.end && self.count == 0 && self.error.is_none() {
            child.label("No commits yet.");
            return;
        }
        let body = child.available_rect_before_wrap();
        // Window growth goes to the timeline; the details pane keeps its px width.
        let half_gap = 6.0 * s;
        let minimum = (220.0 * s).min(body.width() * 0.5);
        let clamp = |w: f32| w.clamp(minimum, (body.width() - minimum).max(minimum));
        let mut details_w = clamp(self.details_w.map_or(body.width() * 0.45, |w| w * s));
        let gap = egui::Rect::from_x_y_ranges(
            body.right() - details_w - half_gap..=body.right() - details_w + half_gap,
            body.y_range(),
        );
        let response = child
            .interact(gap, base.with("timeline-divider"), egui::Sense::drag())
            .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
        if response.dragged()
            && let Some(pos) = response.interact_pointer_pos()
        {
            details_w = clamp(body.right() - pos.x);
            self.details_w = Some(details_w / s);
        }
        #[cfg(test)]
        {
            self.drawn_details_w = details_w;
        }
        let split = body.right() - details_w;
        let timeline =
            egui::Rect::from_min_max(body.min, egui::pos2(split - half_gap, body.bottom()));
        let detail_rect =
            egui::Rect::from_min_max(egui::pos2(split + half_gap, body.top()), body.max);
        child.painter().vline(
            split,
            body.y_range(),
            egui::Stroke::new(
                1.0,
                if response.hovered() || response.dragged() {
                    th.dim
                } else {
                    th.border
                },
            ),
        );
        let mut child = child.new_child(
            egui::UiBuilder::new()
                .id_salt("timeline")
                .max_rect(timeline),
        );
        child.set_clip_rect(timeline.intersect(ui.clip_rect()));
        let mut selected = None;
        let (row_h, lane_w) = (zoom.px(ROW_H), zoom.px(LANE_W));
        let dt = ui.input(|i| i.stable_dt).min(0.1);
        let avail_w = child.available_width() - 12.0 * s;
        let font = egui::FontId::proportional(13.0 * s);
        // Widest a `commit_date` string gets; the column is fixed so it does
        // not jitter as rows scroll.
        let date_w = ["AM", "PM"]
            .map(|m| {
                child
                    .painter()
                    .layout_no_wrap(format!("00/00/0000 00:00 {m}"), font.clone(), th.dim)
                    .size()
                    .x
            })
            .into_iter()
            .fold(0.0, f32::max);
        let mut last = 0;
        // Ages are against one clock reading per frame; `tick` is the
        // soonest a painted age goes stale.
        let now = chrono::Utc::now().timestamp();
        let mut tick = u64::MAX;
        child.spacing_mut().item_spacing.y = 0.0;
        let mut area = egui::ScrollArea::both()
            .id_salt((base, self.generation))
            .auto_shrink([false, false]);
        if let Some(y) = rescroll {
            area = area.vertical_scroll_offset(y);
        }
        // A Remote page that failed after rows: one more row, the error and
        // Retry, which reads on from where the list stopped.
        let mut retry_late = false;
        let shown = self.count + usize::from(late);
        let out = area.show_rows(&mut child, row_h, shown, |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let target = range
                .clone()
                .filter(|&i| i < self.count)
                .map(|i| self.pages[i / BATCH][i % BATCH].width)
                .max()
                .unwrap_or(1) as f32;
            (self.lanes, self.shrink_rate) = ease_lanes(self.lanes, self.shrink_rate, target, dt);
            if self.shrink_rate > 0.0 {
                ui.ctx().request_repaint();
            }
            let graph_w = (self.lanes + 1.0) * lane_w;
            #[cfg(test)]
            {
                self.drawn_graph_w = graph_w;
            }
            // Only a lane graph wider than the pane scrolls sideways; the
            // metadata stays pinned to the visible edge either way.
            let total_w = (graph_w + MIN_SUBJECT_W * s + meta_w(date_w, s)).max(avail_w);
            ui.set_min_width(total_w);
            last = range.end;
            #[cfg(test)]
            {
                self.drawn = range.clone();
            }
            for i in range {
                if i == self.count {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(total_w, row_h), egui::Sense::hover());
                    let left = r.left().max(ui.clip_rect().left()) + 6.0 * s;
                    let button = egui::Rect::from_min_size(
                        egui::pos2(left, r.top() + 3.0 * s),
                        egui::vec2(56.0 * s, row_h - 6.0 * s),
                    );
                    retry_late |= ui
                        .put(button, egui::Button::new("Retry"))
                        .on_hover_text("Read on from here on the Remote")
                        .clicked();
                    let error = self.error.as_deref().unwrap_or_default();
                    let mut job = egui::text::LayoutJob::simple_singleline(
                        error.into(),
                        font.clone(),
                        th.text,
                    );
                    let room = r.right().min(ui.clip_rect().right()) - button.right() - 12.0 * s;
                    job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(0.0));
                    let galley = ui.painter().layout_job(job);
                    let at = egui::pos2(
                        button.right() + 8.0 * s,
                        r.center().y - galley.size().y / 2.0,
                    );
                    ui.painter().galley(at, galley, th.text);
                    ui.interact(r, ui.id().with("late-error"), egui::Sense::hover())
                        .on_hover_text(error);
                    continue;
                }
                let row = &self.pages[i / BATCH][i % BATCH];
                let (r, response) =
                    ui.allocate_exact_size(egui::vec2(total_w, row_h), egui::Sense::click());
                if response.clicked() {
                    selected = Some(row.commit.hash.clone());
                }
                let measure = |text: &str| {
                    ui.painter()
                        .layout_no_wrap(text.into(), font.clone(), th.text)
                        .size()
                        .x
                };
                // Lay the left side out first: the subject gets its natural
                // width and the metadata takes only what is left of the row.
                let visible_right = r.right().min(ui.clip_rect().right()) - 6.0 * s;
                let mut left = r.left() + graph_w;
                let chip_w = (!row.commit.refs.is_empty()).then(|| {
                    measure(&row.commit.refs).min(((visible_right - left) * 0.5).max(0.0))
                });
                if let Some(w) = chip_w {
                    left += w + 18.0 * s;
                }
                let subject_right = left + measure(&row.commit.subject);
                let author_w = measure(&row.commit.author).min(AUTHOR_W * s);
                let cols = columns(r, ui.clip_rect(), date_w, author_w, subject_right, s);
                let painter = ui.painter_at(r.intersect(ui.clip_rect()));
                if i % 2 == 0 {
                    painter.rect_filled(r, 0.0, th.sel_bg.gamma_multiply(0.22));
                }
                if response.hovered() || self.details.selected() == Some(row.commit.hash.as_str()) {
                    painter.rect_filled(r, 0.0, th.sel_bg);
                }
                // Graph, refs, and subject all clip before the metadata columns.
                let p = painter.with_clip_rect(cols.left.intersect(painter.clip_rect()));
                let x = |lane: usize| r.left() + (lane as f32 + 1.0) * lane_w;
                for (lane, color) in &row.incoming {
                    p.line_segment(
                        [
                            egui::pos2(x(*lane), r.top()),
                            egui::pos2(x(*lane), r.center().y),
                        ],
                        egui::Stroke::new(1.7 * s, COLORS[*color % COLORS.len()]),
                    );
                }
                for edge in &row.outgoing {
                    p.line_segment(
                        [
                            egui::pos2(x(edge.from), r.center().y),
                            egui::pos2(x(edge.to), r.bottom()),
                        ],
                        egui::Stroke::new(1.7 * s, COLORS[edge.color % COLORS.len()]),
                    );
                }
                // Long-edge stubs, paint only: a ▼ ending a tail lane at the
                // row bottom, and a ▲ capping a live lane at the row top.
                for arrow in &row.arrows {
                    let color = COLORS[arrow.color % COLORS.len()];
                    let (ax, half, tall) = (x(arrow.lane), 4.0 * s, 7.0 * s);
                    let (tip, base) = match arrow.direction {
                        Direction::Down => (r.bottom(), r.bottom() - tall),
                        Direction::Up => (r.top(), r.top() + tall),
                    };
                    let stroke = egui::Stroke::new(1.7 * s, color);
                    if arrow.direction == Direction::Down {
                        p.line_segment(
                            [egui::pos2(ax, r.center().y), egui::pos2(ax, base)],
                            stroke,
                        );
                    }
                    if let Some(to) = arrow.join {
                        let mid = egui::pos2(ax, r.center().y);
                        p.line_segment([egui::pos2(ax, base), mid], stroke);
                        p.line_segment([mid, egui::pos2(x(to), r.bottom())], stroke);
                    }
                    p.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(ax, tip),
                            egui::pos2(ax - half, base),
                            egui::pos2(ax + half, base),
                        ],
                        color,
                        egui::Stroke::NONE,
                    ));
                }
                p.circle_filled(
                    egui::pos2(x(row.lane), r.center().y),
                    4.0 * s,
                    COLORS[row.color % COLORS.len()],
                );
                if let Some(w) = chip_w {
                    let galley = p.layout_no_wrap(row.commit.refs.clone(), font.clone(), COLORS[0]);
                    let chip = egui::Rect::from_min_size(
                        egui::pos2(r.left() + graph_w, r.top() + 4.0 * s),
                        egui::vec2(w + 10.0 * s, 20.0 * s),
                    );
                    p.rect_filled(chip, 3.0 * s, th.sel_bg);
                    p.with_clip_rect(chip.intersect(p.clip_rect())).galley(
                        chip.min + egui::vec2(5.0, 2.0) * s,
                        galley,
                        COLORS[0],
                    );
                }
                let elided = |text: &str, width: f32, color| {
                    let mut job =
                        egui::text::LayoutJob::simple_singleline(text.into(), font.clone(), color);
                    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
                    p.layout_job(job)
                };
                let subject = elided(&row.commit.subject, cols.left.right() - left, th.text);
                p.galley(
                    egui::pos2(left, r.center().y - subject.size().y / 2.0),
                    subject,
                    th.text,
                );
                if cols.author_alpha > 0.0 {
                    let color = th.dim.gamma_multiply(cols.author_alpha);
                    let author = elided(&row.commit.author, cols.author.width(), color);
                    painter
                        .with_clip_rect(cols.author.intersect(painter.clip_rect()))
                        .galley(
                            egui::pos2(
                                cols.author.right() - author.size().x,
                                r.center().y - author.size().y / 2.0,
                            ),
                            author,
                            color,
                        );
                }
                let age = row.commit.secs.and_then(|t| commit_age(now - t));
                if cols.date_alpha > 0.0 {
                    if let Some((_, left)) = &age {
                        tick = tick.min(*left);
                    }
                    painter.text(
                        egui::pos2(cols.date.right(), r.center().y),
                        egui::Align2::RIGHT_CENTER,
                        age.as_ref().map_or(&row.commit.date, |(label, _)| label),
                        font.clone(),
                        th.dim.gamma_multiply(cols.date_alpha),
                    );
                }
                response.on_hover_ui(|ui| {
                    ui.label(format!(
                        "{}\n{}\n{}\n{} · {}{}",
                        row.commit.hash,
                        row.commit.subject,
                        row.commit.refs,
                        row.commit.author,
                        row.commit.date,
                        age.map(|(label, _)| format!(" ({label})"))
                            .unwrap_or_default()
                    ));
                });
            }
        });
        if tick != u64::MAX {
            ui.ctx().request_repaint_after(Duration::from_secs(tick));
        }
        self.scroll_y = out.state.offset.y;
        if retry_late {
            if self.end {
                // The worker is gone (it stopped): nothing to read on from.
                self.restart(ui.ctx(), self.scope.clone(), true);
                return;
            }
            self.error = None;
        }
        if last + 64 >= self.count {
            self.request();
        }
        if let Some(hash) = selected
            && let Some(site) = &self.site
        {
            // One read per click, never on hover.
            self.details.select(site.clone(), hash, ui.ctx().clone());
        }
        self.details.show(
            ui,
            detail_rect,
            base.with(("details", self.generation)),
            active,
        );
        if let Some(target) = self.details.take_open() {
            // The Diff window reads at History's Site and keeps it.
            self.acts
                .push(HistoryAct::OpenDiff(target, self.site.clone()));
        }
    }
}

/// One dropdown row: the theme's selectable label, with a check on the
/// current choice.
fn menu_row(ui: &mut egui::Ui, on: bool, text: &str) -> egui::Response {
    ui.selectable_label(
        on,
        if on {
            format!("{text}  ✓")
        } else {
            text.to_owned()
        },
    )
}

/// Lanes of graph room to show this frame, and the shrink rate to carry to
/// the next. Growth is instant so a wider row never paints under text. A
/// shrink runs at the speed that closes the largest gap seen in `EASE_S`,
/// so the column glides back instead of jumping.
fn ease_lanes(shown: f32, rate: f32, target: f32, dt: f32) -> (f32, f32) {
    if target >= shown {
        return (target, 0.0);
    }
    let rate = rate.max((shown - target) / EASE_S);
    let next = (shown - rate * dt).max(target);
    (next, if next > target { rate } else { 0.0 })
}
fn meta_w(date_w: f32, s: f32) -> f32 {
    date_w + (AUTHOR_W + COL_GAP + NAME_GAP) * s
}

/// Screen-space columns of one timeline row, with each metadata column's
/// opacity. A column at alpha 0 is not painted.
#[derive(Debug)]
struct Columns {
    /// Clip for graph, refs, and subject.
    left: egui::Rect,
    author: egui::Rect,
    date: egui::Rect,
    author_alpha: f32,
    date_alpha: f32,
}

/// Pins the date to the right edge of the visible pane, however wide the row
/// is or wherever it is scrolled, with the author name right-aligned just
/// before it. The subject wins: metadata only uses room the subject's full
/// text leaves free (`subject_right` is where that text ends). Columns never
/// move or shrink; each fades out across the last `FADE_W` of spare room
/// before the subject would reach it, the name first and then the date.
/// Opacity is a function of width, not time, so dragging the pane fades
/// smoothly both ways. Once both are gone the subject gets the whole row and
/// elides at the visible edge.
fn columns(
    row: egui::Rect,
    visible: egui::Rect,
    date_w: f32,
    author_w: f32,
    subject_right: f32,
    s: f32,
) -> Columns {
    let right = row.right().min(visible.right()) - 6.0 * s;
    let date = egui::Rect::from_x_y_ranges(right - date_w..=right, row.y_range());
    let author_right = date.left() - NAME_GAP * s;
    let author = egui::Rect::from_x_y_ranges(author_right - author_w..=author_right, row.y_range());
    // Spare room between the subject's end (plus its gap) and a column.
    let fade = |column_left: f32| {
        ((column_left - (subject_right + COL_GAP * s)) / (FADE_W * s)).clamp(0.0, 1.0)
    };
    let date_alpha = fade(date.left());
    // The name never outlives the date beside it.
    let author_alpha = fade(author.left()).min(date_alpha);
    let left_right = if author_alpha > 0.0 {
        author.left() - COL_GAP * s
    } else if date_alpha > 0.0 {
        date.left() - COL_GAP * s
    } else {
        right
    };
    let left = egui::Rect::from_x_y_ranges(row.left()..=left_right.max(row.left()), row.y_range());
    Columns {
        left,
        author,
        date,
        author_alpha,
        date_alpha,
    }
}

/// Upper bound for background git work to land, shared by every git_history
/// test module. Each step spawns `git` processes, which cost ~0.1 s apiece on
/// Windows and far more while the full suite runs 24 threads of PTY and git
/// tests. A green test returns as soon as the work lands, so the bound only
/// decides how long a real hang takes to fail; 10 s timed out healthy work
/// under load.
#[cfg(test)]
pub(crate) const BACKGROUND_DEADLINE: Duration = Duration::from_secs(120);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_date_is_unpadded_twelve_hour_local() {
        let utc = chrono::Utc;
        // 2026-08-18 22:13:00 UTC.
        assert_eq!(commit_date("1787091180", &utc), "8/18/2026 10:13 PM");
        // Midnight and noon hours read 12, minutes keep their zero.
        assert_eq!(commit_date("1787011205", &utc), "8/18/2026 12:00 AM");
        let pst = chrono::FixedOffset::west_opt(7 * 3600).unwrap();
        assert_eq!(commit_date("1787091180\n", &pst), "8/18/2026 3:13 PM");
        assert_eq!(commit_date("", &utc), "");
    }
    #[test]
    fn commit_age_reads_minutes_hours_days_then_gives_way_to_the_date() {
        let age = |s| commit_age(s).map(|(label, left)| (label.leak() as &str, left));
        assert_eq!(age(0), Some(("now", 60)));
        assert_eq!(age(59), Some(("now", 1)));
        assert_eq!(age(60), Some(("1m ago", 60)));
        assert_eq!(age(3599), Some(("59m ago", 1)));
        assert_eq!(age(3600), Some(("1h ago", 3600)));
        assert_eq!(age(86399), Some(("23h ago", 1)));
        assert_eq!(age(86400 + 10), Some(("1d ago", 86390)));
        assert_eq!(age(7 * 86400 - 1), Some(("6d ago", 1)));
        // A week old, or dated ahead of the clock: the date shows.
        assert_eq!(age(7 * 86400), None);
        assert_eq!(age(-1), None);
    }
    fn commit(hash: &str, parents: &[&str]) -> Commit {
        Commit {
            hash: hash.into(),
            parents: parents.iter().map(|s| s.to_string()).collect(),
            refs: String::new(),
            author: "Author".into(),
            date: "12/23/2026 10:13 PM".into(),
            secs: None,
            subject: hash.into(),
        }
    }
    #[test]
    fn clicking_rows_changes_selection_and_refresh_clears_it() {
        let mut view = HistoryView::new(Some(PathBuf::new()));
        view.follow = watch::Follow::off(); // Refresh shows only unwatched
        view.end = true;
        let mut graph = Graph::default();
        view.pages.push(vec![
            graph.push(commit("first", &[])),
            graph.push(commit("second", &[])),
        ]);
        view.count = 2;
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let mut frame = |view: &mut HistoryView, events| {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |ui| view.show(ui, rect, true, egui::Id::new("click")),
            );
        };
        frame(&mut view, vec![]);
        let click = |view: &mut HistoryView,
                     frame: &mut dyn FnMut(&mut HistoryView, Vec<egui::Event>),
                     pos| {
            frame(view, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                frame(
                    view,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
        };
        click(
            &mut view,
            &mut frame,
            egui::pos2(250.0, 45.0 + strip::STRIP_H),
        );
        assert_eq!(view.details.selected(), Some("first"));
        click(
            &mut view,
            &mut frame,
            egui::pos2(250.0, 73.0 + strip::STRIP_H),
        );
        assert_eq!(view.details.selected(), Some("second"));
        let refresh = view.refresh_btn.center();
        click(&mut view, &mut frame, refresh);
        assert_eq!(view.details.selected(), None);
        // The old rows stay painted until the re-read's first page.
        assert_eq!((view.count, view.stale), (2, true));
    }

    #[test]
    fn timeline_divider_width_survives_window_shrink() {
        let mut view = HistoryView::new(None);
        view.end = true;
        let mut graph = Graph::default();
        view.pages.push(vec![graph.push(commit("only", &[]))]);
        view.count = 1;
        let ctx = egui::Context::default();
        let frame = |view: &mut HistoryView, width: f32, events| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 600.0));
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |ui| view.show(ui, rect, true, egui::Id::new("split")),
            );
        };
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut view, 1000.0, vec![]);
        let before = view.drawn_details_w;
        // Body spans 8..992 inside the 8px margin.
        let start = egui::pos2(992.0 - before, 300.0);
        let end = start + egui::vec2(-100.0, 0.0);
        frame(&mut view, 1000.0, vec![egui::Event::PointerMoved(start)]);
        frame(&mut view, 1000.0, vec![press(start, true)]);
        frame(&mut view, 1000.0, vec![egui::Event::PointerMoved(end)]);
        frame(&mut view, 1000.0, vec![press(end, false)]);
        let dragged = view.drawn_details_w;
        assert!(
            (dragged - (before + 100.0)).abs() < 1.0,
            "{before} -> {dragged}"
        );
        frame(&mut view, 600.0, vec![]);
        assert!(view.drawn_details_w < dragged, "{}", view.drawn_details_w);
        frame(&mut view, 1000.0, vec![]);
        assert_eq!(view.drawn_details_w, dragged);
    }

    #[test]
    fn metadata_fades_as_the_subject_nears_it_and_never_moves() {
        let rect =
            |x0: f32, x1: f32| egui::Rect::from_min_max(egui::pos2(x0, 0.0), egui::pos2(x1, 28.0));
        let at = |subject_right: f32| {
            columns(
                rect(0.0, 500.0),
                rect(0.0, 500.0),
                80.0,
                40.0,
                subject_right,
                1.0,
            )
        };
        // Date 414..494, name 368..408. Short subject: both fully opaque,
        // the subject clip ending a gap before the name.
        let short = at(200.0);
        assert_eq!((short.date.right(), short.author.width()), (494.0, 40.0));
        assert_eq!(short.author.right(), short.date.left() - NAME_GAP);
        assert_eq!((short.author_alpha, short.date_alpha), (1.0, 1.0));
        assert_eq!(short.left.right(), short.author.left() - COL_GAP);
        // Subject halfway into the name's fade band: name half faded, date
        // untouched, and nothing moved.
        let half = at(368.0 - COL_GAP - FADE_W / 2.0);
        assert!((half.author_alpha - 0.5).abs() < 1e-4, "{half:?}");
        assert_eq!(half.date_alpha, 1.0);
        assert_eq!((half.author, half.date), (short.author, short.date));
        // Subject reaching the name: name gone, date fully shown, and the
        // subject clip now ends a gap before the date.
        let no_name = at(368.0 - COL_GAP);
        assert_eq!((no_name.author_alpha, no_name.date_alpha), (0.0, 1.0));
        assert_eq!(no_name.left.right(), no_name.date.left() - COL_GAP);
        // Subject halfway into the date's band: date half faded.
        let fading = at(414.0 - COL_GAP - FADE_W / 2.0);
        assert!((fading.date_alpha - 0.5).abs() < 1e-4, "{fading:?}");
        assert_eq!(fading.author_alpha, 0.0);
        // Subject past the date: all metadata gone, subject gets the row.
        let long = at(460.0);
        assert_eq!((long.author_alpha, long.date_alpha), (0.0, 0.0));
        assert_eq!(long.left.right(), 494.0);
        // Row scrolled wider than the pane: metadata follows the visible edge.
        let scrolled = columns(
            rect(-300.0, 1200.0),
            rect(0.0, 600.0),
            80.0,
            40.0,
            300.0,
            1.0,
        );
        assert_eq!(scrolled.date.right(), 594.0);
        // Zoom scales every gap and the fade band.
        let zoomed = columns(
            rect(0.0, 1000.0),
            rect(0.0, 1000.0),
            160.0,
            80.0,
            300.0,
            2.0,
        );
        assert_eq!(zoomed.author.right(), zoomed.date.left() - NAME_GAP * 2.0);
        assert_eq!(zoomed.date.right(), 988.0);
    }

    #[test]
    fn narrow_pane_keeps_subjects_whole_and_drops_metadata_first() {
        let mut view = HistoryView::new(None);
        view.end = true;
        let mut graph = Graph::default();
        let mut short = commit("short", &["long"]);
        short.subject = "short subject".into();
        let mut long = commit("long", &[]);
        long.subject = "a very long subject ".repeat(20);
        view.pages.push(vec![graph.push(short), graph.push(long)]);
        view.count = 2;
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(700.0, 400.0));
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ui| view.show(ui, rect, true, egui::Id::new("narrow")),
            ));
        }
        // Body 8..692; timeline ends half a gap left of the divider.
        let timeline_right = 692.0 - view.drawn_details_w - 6.0;
        let mut texts = vec![];
        for clipped in &out.unwrap().shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                texts.push((
                    text.galley.text().to_owned(),
                    text.visual_bounding_rect(),
                    text.galley.elided,
                ));
            }
        }
        let all = |needle: &str| {
            texts
                .iter()
                .filter(|t| t.0.starts_with(needle))
                .collect::<Vec<_>>()
        };
        // Short subject: whole, with the name hugging the date at the edge.
        let (dates, authors) = (all("12/23/2026 10:13 PM"), all("Author"));
        assert_eq!((dates.len(), authors.len()), (1, 1), "{texts:?}");
        let (date, author) = (dates[0], authors[0]);
        let subject = all("short subject")[0];
        assert!(!subject.2, "{subject:?}");
        assert!(
            date.1.right() <= timeline_right && date.1.right() > timeline_right - 20.0,
            "{date:?} vs {timeline_right}"
        );
        assert!(
            date.1.left() - author.1.right() <= NAME_GAP + 2.0,
            "name should hug the date: {author:?} {date:?}"
        );
        assert!(
            subject.1.right() < author.1.left(),
            "{subject:?} {author:?}"
        );
        // Long subject: its row paints no metadata and the subject runs to
        // the visible edge before eliding.
        let long = all("a very long")[0];
        assert!(long.2, "{long:?}");
        assert!(
            long.1.right() > timeline_right - 20.0 && long.1.right() <= timeline_right + 1.0,
            "{long:?} vs {timeline_right}"
        );
    }

    #[test]
    fn linear_history_keeps_one_color_and_ends_at_root() {
        let mut g = Graph::default();
        let a = g.push(commit("a", &["b"]));
        let b = g.push(commit("b", &["c"]));
        let c = g.push(commit("c", &[]));
        assert!(a.incoming.is_empty());
        assert_eq!(
            a.outgoing,
            vec![Edge {
                from: 0,
                to: 0,
                color: a.color
            }]
        );
        assert_eq!((a.color, a.lane), (b.color, b.lane));
        assert_eq!(c.incoming, vec![(0, a.color)]);
        assert!(c.outgoing.is_empty());
        assert!(g.lanes.is_empty());
    }
    #[test]
    fn merge_lanes_split_then_rejoin_without_duplicate_ancestors() {
        let mut g = Graph::default();
        let merge = g.push(commit("merge", &["left", "right"]));
        assert_eq!(merge.outgoing.len(), 2);
        assert_ne!(merge.outgoing[0].color, merge.outgoing[1].color);
        g.push(commit("left", &["root"]));
        let right = g.push(commit("right", &["root"]));
        assert_eq!(right.lane, 1);
        assert_eq!(g.lanes.len(), 1);
        assert_eq!(
            right
                .outgoing
                .iter()
                .map(|e| (e.from, e.to))
                .collect::<Vec<_>>(),
            [(0, 0), (1, 0)]
        );
        let root = g.push(commit("root", &[]));
        assert_eq!(root.lane, 0);
        assert!(g.lanes.is_empty());
    }
    #[test]
    fn octopus_and_disconnected_roots_preserve_frontier_edges() {
        let mut g = Graph::default();
        for (hash, parents) in [
            ("m", vec!["a", "b", "c"]),
            ("other", vec![]),
            ("a", vec!["r"]),
            ("b", vec!["r"]),
            ("c", vec!["r"]),
            ("r", vec![]),
        ] {
            let before = g.lanes.clone();
            let row = g.push(commit(hash, &parents));
            for (lane, (h, c)) in before.iter().enumerate().filter(|(_, (h, _))| h != hash) {
                let target = g.lanes.iter().position(|(s, _)| s == h).unwrap();
                assert!(row.outgoing.contains(&Edge {
                    from: lane,
                    to: target,
                    color: *c
                }));
            }
            let unique: std::collections::HashSet<_> = g.lanes.iter().map(|(h, _)| h).collect();
            assert_eq!(unique.len(), g.lanes.len());
        }
        assert!(g.lanes.is_empty());
    }
    fn collect(g: &mut Graph, commits: Vec<Commit>) -> Vec<Row> {
        let hashes: Vec<_> = commits.iter().map(|c| c.hash.clone()).collect();
        let mut rows: Vec<_> = commits.into_iter().filter_map(|c| g.feed(c)).collect();
        rows.extend(g.finish());
        assert_eq!(
            rows.iter().map(|r| &r.commit.hash).collect::<Vec<_>>(),
            hashes.iter().collect::<Vec<_>>()
        );
        rows
    }
    type Shape<'a> = (
        &'a str,
        usize,
        usize,
        &'a [(usize, usize)],
        &'a [Edge],
        usize,
        &'a [Arrow],
    );
    fn shape(r: &Row) -> Shape<'_> {
        (
            &r.commit.hash,
            r.lane,
            r.color,
            &r.incoming,
            &r.outgoing,
            r.width,
            &r.arrows,
        )
    }
    fn arrows(rows: &[Row], direction: Direction) -> Vec<(usize, &Arrow)> {
        rows.iter()
            .enumerate()
            .flat_map(|(i, r)| r.arrows.iter().map(move |a| (i, a)))
            .filter(|(_, a)| a.direction == direction)
            .collect()
    }
    #[test]
    fn edge_at_threshold_stays_short() {
        let rows = collect(
            &mut Graph::with_lengths(3, 1),
            vec![
                commit("a", &["d"]),
                commit("x", &["y"]),
                commit("y", &[]),
                commit("d", &[]),
            ],
        );
        assert!(rows.iter().all(|r| r.arrows.is_empty()));
        assert!(
            rows[1..3]
                .iter()
                .all(|r| r.incoming.contains(&(0, rows[0].color)))
        );
        assert_eq!((rows[3].lane, rows[3].color), (0, rows[0].color));
    }
    #[test]
    fn long_edge_frees_lane_between_colored_stubs() {
        let rows = collect(
            &mut Graph::with_lengths(3, 1),
            vec![
                commit("card", &["fork"]),
                commit("m0", &["m1"]),
                commit("m1", &["m2"]),
                commit("m2", &["m3"]),
                commit("m3", &["m4"]),
                commit("m4", &[]),
                commit("fork", &[]),
            ],
        );
        // The card's edge runs one row into a tail lane, and the ▼ ends it.
        // `m0` keeps lane 0 with no edge in from above; the tail runs right.
        assert_eq!(rows[0].outgoing.len(), 1);
        assert_eq!(rows[0].outgoing[0].to, 1);
        assert_eq!((rows[1].lane, rows[1].width), (0, 2));
        assert_eq!(
            rows[1].incoming.iter().map(|&(i, _)| i).collect::<Vec<_>>(),
            [1]
        );
        let down = rows[1]
            .arrows
            .iter()
            .find(|a| a.direction == Direction::Down)
            .unwrap();
        assert_eq!(down.lane, 1);
        let up = rows[5]
            .arrows
            .iter()
            .find(|a| a.direction == Direction::Up)
            .unwrap();
        assert_eq!(down.color, up.color);
        assert_eq!(arrows(&rows, Direction::Down).len(), 1);
        assert_eq!(arrows(&rows, Direction::Up).len(), 1);
        assert!(rows[2..5].iter().all(|r| r.width == 1));
        assert!(rows[2..5].iter().all(|r| r.arrows.is_empty()));
        assert!(
            rows[2..5]
                .iter()
                .all(|r| r.incoming.iter().all(|&(_, c)| c != down.color))
        );
        let mut main = Graph::default();
        let baseline: Vec<_> = ["m0", "m1", "m2", "m3"]
            .iter()
            .enumerate()
            .map(|(i, h)| main.push(commit(h, &[&format!("m{}", i + 1)])).width)
            .collect();
        assert_eq!(
            rows[2..5].iter().map(|r| r.width).collect::<Vec<_>>(),
            baseline[1..]
        );
        assert_eq!((rows[6].lane, rows[6].color), (0, up.color));
    }
    #[test]
    fn short_child_right_above_parent_carries_the_joining_up_arrow() {
        let rows = collect(
            &mut Graph::with_lengths(3, 1),
            vec![
                commit("a", &["far"]),
                commit("m0", &["m1"]),
                commit("m1", &["m2"]),
                commit("m2", &["near"]),
                commit("near", &["far"]),
                commit("far", &[]),
            ],
        );
        let up = arrows(&rows, Direction::Up);
        assert_eq!(up.len(), 1);
        let (at, arrow) = up[0];
        let near = &rows[4];
        assert_eq!((at, arrow.join), (4, Some(near.outgoing[0].to)));
        assert!(arrow.lane > near.lane);
        assert_eq!(rows[5].color, arrow.color);
    }
    #[test]
    fn parked_parent_joined_by_short_child_gets_joining_up_arrow() {
        let mut g = Graph::with_lengths(3, 1);
        let rows = collect(
            &mut g,
            vec![
                commit("a", &["far"]),
                commit("m0", &["m1"]),
                commit("m1", &["m2"]),
                commit("m2", &["m3"]),
                commit("near", &["far"]),
                commit("m3", &[]),
                commit("far", &[]),
            ],
        );
        let down = arrows(&rows, Direction::Down);
        assert_eq!(down.len(), 1);
        let parked = down[0].1.color;
        // The ▲ sits on the row above the parent, right of its lanes, and
        // runs into the revived parent's lane at the bottom.
        let up = arrows(&rows, Direction::Up);
        assert_eq!(up.len(), 1);
        let (at, arrow) = up[0];
        assert_eq!((at, arrow.color), (5, parked));
        let above = &rows[5];
        let into = above
            .outgoing
            .iter()
            .find(|e| e.color == parked)
            .unwrap()
            .to;
        assert_eq!(arrow.join, Some(into));
        assert!(arrow.lane >= above.width - 1 && arrow.lane > into);
        let near = &rows[4];
        assert!(
            near.outgoing
                .iter()
                .any(|e| e.from == near.lane && e.color == parked)
        );
        assert!(rows[5].incoming.iter().any(|&(_, c)| c == parked));
        assert_eq!(rows[6].color, parked);
        assert!(g.parked.is_empty());
    }
    #[test]
    fn long_children_share_one_up_stub() {
        let mut g = Graph::with_lengths(3, 1);
        let mut history = vec![commit("c1", &["far"])];
        for i in 0..4 {
            history.push(commit(&format!("m{i}"), &[&format!("m{}", i + 1)]));
        }
        history.push(commit("c2", &["far"]));
        for i in 4..8 {
            history.push(commit(&format!("m{i}"), &[&format!("m{}", i + 1)]));
        }
        history.push(commit("m8", &[]));
        history.push(commit("far", &[]));
        let mut rows = Vec::new();
        let mut most_parked = 0;
        for c in history {
            rows.extend(g.feed(c));
            most_parked = most_parked.max(g.parked.len());
        }
        rows.extend(g.finish());
        assert_eq!(most_parked, 1);
        let down = arrows(&rows, Direction::Down);
        let up = arrows(&rows, Direction::Up);
        assert_eq!(down.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 6]);
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].0, rows.len() - 2);
        assert!(down.iter().all(|(_, a)| a.color == up[0].1.color));
    }
    #[test]
    fn missing_parent_has_only_down_stub() {
        let mut g = Graph::with_lengths(3, 1);
        let rows = collect(
            &mut g,
            vec![
                commit("a", &["ghost"]),
                commit("b", &["c"]),
                commit("c", &[]),
            ],
        );
        assert_eq!(arrows(&rows, Direction::Down).len(), 1);
        assert_eq!(rows[1].arrows[0].direction, Direction::Down);
        assert!(arrows(&rows, Direction::Up).is_empty());
        assert!(g.parked.is_empty());
        assert!(g.finish().is_empty(), "finish drains once");
    }
    #[test]
    fn merge_with_long_second_parent_keeps_first_parent_short() {
        let rows = collect(
            &mut Graph::with_lengths(3, 1),
            vec![
                commit("merge", &["near", "far"]),
                commit("near", &["n1"]),
                commit("n1", &["n2"]),
                commit("n2", &["n3"]),
                commit("n3", &["n4"]),
                commit("n4", &[]),
                commit("far", &[]),
            ],
        );
        let merge = &rows[0];
        let down = arrows(&rows, Direction::Down);
        let up = arrows(&rows, Direction::Up);
        assert_eq!(
            merge.outgoing,
            [
                Edge {
                    from: 0,
                    to: 0,
                    color: merge.color
                },
                Edge {
                    from: 0,
                    to: 1,
                    color: down[0].1.color
                }
            ]
        );
        assert_eq!((down.len(), down[0].0), (1, 1));
        assert_ne!(down[0].1.color, merge.color);
        assert_eq!((up.len(), up[0].0), (1, 5));
        assert_eq!(up[0].1.color, down[0].1.color);
        assert!(rows[2..5].iter().all(|r| r.width == 1));
        assert!(merge.width <= 2);
    }
    #[test]
    fn lookahead_is_independent_of_page_cuts() {
        let history = || {
            let mut h = staggered_cards(5);
            h.insert(3, commit("stray", &["ghost"]));
            h
        };
        let unpaged = collect(&mut Graph::with_lengths(3, 1), history());
        for capacity in [1, 2, 4, 7] {
            let mut g = Graph::with_lengths(3, 1);
            let mut pages: Vec<Vec<Row>> = vec![Vec::new()];
            let add = |pages: &mut Vec<Vec<Row>>, row: Row| {
                if pages.last().unwrap().len() == capacity {
                    pages.push(Vec::new());
                }
                pages.last_mut().unwrap().push(row);
            };
            for c in history() {
                if let Some(row) = g.feed(c) {
                    add(&mut pages, row);
                }
            }
            for row in g.finish() {
                add(&mut pages, row);
            }
            assert!(pages.iter().all(|p| p.len() <= capacity));
            let paged: Vec<_> = pages.iter().flatten().map(shape).collect();
            assert_eq!(
                paged,
                unpaged.iter().map(shape).collect::<Vec<_>>(),
                "capacity {capacity}"
            );
        }
    }
    #[test]
    fn long_stub_arrows_paint_in_lane_color() {
        let rows = collect(
            &mut Graph::with_lengths(3, 1),
            vec![
                commit("m", &["n", "far"]),
                commit("n", &["n1"]),
                commit("n1", &["n2"]),
                commit("n2", &["n3"]),
                commit("n3", &["n4"]),
                commit("n4", &[]),
                commit("far", &[]),
            ],
        );
        let color = COLORS[rows[1].arrows[0].color % COLORS.len()];
        let mut view = HistoryView::new(None);
        view.end = true;
        view.count = rows.len();
        view.pages.push(rows);
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let run = |view: &mut HistoryView| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ui| view.show(ui, rect, true, egui::Id::new("arrows")),
            )
        };
        run(&mut view);
        let out = run(&mut view);
        // Filled triangles: (tip y - base y) says which way each points.
        let triangles: Vec<_> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Path(p) if p.points.len() == 3 && p.fill == color => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(triangles.len(), 2, "one ▼ and one ▲");
        let graph_right = view.drawn_graph_w;
        let mut tips = Vec::new();
        for t in &triangles {
            let base = (t.points[1].y + t.points[2].y) / 2.0;
            tips.push(t.points[0].y - base);
            assert!(
                t.points.iter().all(|p| p.x > 0.0 && p.x < graph_right),
                "{t:?}"
            );
        }
        tips.sort_by(f32::total_cmp);
        assert!(tips[0] < 0.0 && tips[1] > 0.0, "{tips:?}");
        // The ▼ (pointing down) is on the row below the merge, above the ▲.
        let y = |dir: f32| {
            triangles
                .iter()
                .find(|t| (t.points[0].y - t.points[1].y).signum() == dir)
                .unwrap()
                .points[0]
                .y
        };
        assert!(y(1.0) < y(-1.0));
    }
    /// Newest-first topological history: every even card is merged through
    /// the main commit above it, odd cards stay open, and each card forks
    /// from its own distant point on the later main spine.
    fn staggered_cards(n: usize) -> Vec<Commit> {
        let mut history = Vec::new();
        for i in 0..n {
            let next = format!("main/{}", i + 1);
            let card = format!("card/{i}");
            let parents = if i % 2 == 0 {
                vec![next.as_str(), card.as_str()]
            } else {
                vec![next.as_str()]
            };
            history.push(commit(&format!("main/{i}"), &parents));
            let fork = format!("main/{}", n + 5 + i * 5);
            history.push(commit(&card, &[fork.as_str()]));
        }
        for i in n..=6 * n + 10 {
            let parents = if i == 6 * n + 10 {
                Vec::new()
            } else {
                vec![format!("main/{}", i + 1)]
            };
            history.push(commit(
                &format!("main/{i}"),
                &parents.iter().map(String::as_str).collect::<Vec<_>>(),
            ));
        }
        history
    }
    #[test]
    fn staggered_card_branches_have_bounded_visible_width() {
        for n in [5, 20, 50] {
            let history = staggered_cards(n);
            let mut collapsed = Graph::with_lengths(3, 1);
            let mut collapsed_rows = Vec::new();
            for c in &history {
                if let Some(row) = collapsed.feed(commit(
                    &c.hash,
                    &c.parents.iter().map(String::as_str).collect::<Vec<_>>(),
                )) {
                    collapsed_rows.push(row);
                }
            }
            collapsed_rows.extend(collapsed.finish());
            assert_eq!(collapsed_rows.len(), history.len());
            let collapsed_max = collapsed_rows.iter().map(|r| r.width).max().unwrap();
            let mut old = Graph::default();
            let uncollapsed_max = history
                .into_iter()
                .map(|c| old.push(c).width)
                .max()
                .unwrap();
            eprintln!("N={n}: collapsed max width {collapsed_max}, uncollapsed {uncollapsed_max}");
            assert!(
                collapsed_max <= 4,
                "N={n}, collapsed={collapsed_max}, old={uncollapsed_max}"
            );
            assert!(
                uncollapsed_max >= n / 2,
                "N={n}, collapsed={collapsed_max}, old={uncollapsed_max}"
            );
        }
    }
    #[test]
    fn parser_preserves_unicode_and_delimiter_like_subjects() {
        let bytes =
            "abc\0def ghi\0HEAD -> main, tag: v1\0Zoë\01790164800\0Subject | tabs\t and 日本語\0";
        let mut r = std::io::Cursor::new(bytes.as_bytes());
        let c = read_commit(&mut r).unwrap().unwrap();
        assert_eq!(c.parents, ["def", "ghi"]);
        assert_eq!(c.author, "Zoë");
        // Mid-day on 2026-09-23 UTC: the same calendar day from UTC-12 to UTC+11
        // this runs in, so only the time part is zone-dependent.
        assert!(c.date.starts_with("9/23/2026 "), "{}", c.date);
        assert_eq!(c.subject, "Subject | tabs\t and 日本語");
        assert!(read_commit(&mut r).unwrap().is_none());
        assert!(read_commit(&mut std::io::Cursor::new(b"truncated")).is_err());
    }
    pub(super) fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().into()
    }
    #[test]
    fn worker_reads_real_merge_tags_detached_head_and_worktree_without_writes() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        git(dir, &["commit", "--allow-empty", "-m", "Root"]);
        git(dir, &["checkout", "-b", "topic"]);
        git(dir, &["commit", "--allow-empty", "-m", "Topic"]);
        git(dir, &["checkout", "main"]);
        git(dir, &["commit", "--allow-empty", "-m", "Main"]);
        git(dir, &["merge", "--no-ff", "topic", "-m", "Merge"]);
        git(dir, &["tag", "-a", "v1", "-m", "Release"]);
        let work = dir.join("linked");
        git(
            dir,
            &["worktree", "add", "--detach", work.to_str().unwrap()],
        );
        git(&work, &["commit", "--allow-empty", "-m", "Detached"]);
        let before = git(&work, &["status", "--porcelain=v1"]);
        let stream = Stream::start(
            Site::Local(work.clone()),
            scope::Scope::All,
            egui::Context::default(),
        );
        stream.next.send(()).unwrap();
        let page = stream.pages.recv_timeout(BACKGROUND_DEADLINE).unwrap();
        assert!(page.end);
        assert!(page.error.is_none(), "{:?}", page.error);
        assert_eq!(page.rows.len(), 5);
        assert_eq!(page.rows[0].commit.subject, "Detached");
        assert!(page.rows.iter().any(|r| r.commit.refs.contains("tag: v1")));
        assert!(page.rows.iter().any(|r| r.commit.parents.len() == 2));
        assert_eq!(git(&work, &["status", "--porcelain=v1"]), before);
    }
    #[test]
    fn empty_and_non_repository_results_are_distinct() {
        let repo = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let stream = Stream::start(
            Site::Local(repo.path().into()),
            scope::Scope::Current,
            ctx.clone(),
        );
        stream.next.send(()).unwrap();
        assert!(
            stream
                .pages
                .recv_timeout(BACKGROUND_DEADLINE)
                .unwrap()
                .error
                .is_some()
        );
        git(repo.path(), &["init"]);
        let stream = Stream::start(Site::Local(repo.path().into()), scope::Scope::Current, ctx);
        stream.next.send(()).unwrap();
        let page = stream.pages.recv_timeout(BACKGROUND_DEADLINE).unwrap();
        assert!(page.end && page.rows.is_empty() && page.error.is_none());
    }
    #[test]
    fn large_history_paints_only_viewport_rows_and_scrolls_to_old_commits() {
        let mut view = HistoryView::new(None);
        view.end = true;
        let mut graph = Graph::default();
        let start = std::time::Instant::now();
        for i in 0..100_000 {
            if i % BATCH == 0 {
                view.pages.push(Vec::with_capacity(BATCH));
            }
            view.pages
                .last_mut()
                .unwrap()
                .push(graph.push(commit(&i.to_string(), &[&(i + 1).to_string()])));
        }
        view.count = 100_000;
        let graph_time = start.elapsed();
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let start = std::time::Instant::now();
        for frame in 0..12 {
            let events = if frame == 3 {
                vec![
                    egui::Event::PointerMoved(egui::pos2(400.0, 300.0)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        phase: egui::TouchPhase::Move,
                        delta: egui::vec2(0.0, -50_000.0),
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            } else {
                vec![]
            };
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |ui| view.show(ui, rect, true, egui::Id::new("large")),
            );
            assert!(view.drawn.len() < 30, "{:?}", view.drawn);
        }
        assert!(view.drawn.start > 100, "{:?}", view.drawn);
        eprintln!(
            "100k graph {:?}; 12 headless debug frames {:?}; final range {:?}",
            graph_time,
            start.elapsed(),
            view.drawn
        );
    }

    #[test]
    fn rows_follow_theme_font_size() {
        let mut view = HistoryView::new(None);
        view.follow = watch::Follow::off(); // measures the Refresh button
        view.end = true;
        let mut graph = Graph::default();
        view.pages.push(
            (0..BATCH)
                .map(|i| graph.push(commit(&i.to_string(), &[&(i + 1).to_string()])))
                .collect(),
        );
        view.count = BATCH;
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let mut rows_at = |px: f32| {
            crate::terminal::set_font_size(&ctx, px);
            for _ in 0..2 {
                let _ = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(rect),
                        ..Default::default()
                    },
                    |ui| view.show(ui, rect, true, egui::Id::new("zoom")),
                );
            }
            (view.drawn.len(), view.header_button_h)
        };
        let base = rows_at(crate::config::DEFAULT_FONT_SIZE);
        let zoomed = rows_at(crate::config::DEFAULT_FONT_SIZE * 2.0);
        assert_eq!(view.scale, 2.0);
        assert!(
            zoomed.0 * 2 <= base.0 + 2,
            "base {base:?}, zoomed {zoomed:?}"
        );
        assert!(zoomed.1 >= base.1 * 1.9, "base {base:?}, zoomed {zoomed:?}");
    }

    #[test]
    fn demand_batches_keep_graph_continuity_and_stop_when_view_closes() {
        use std::io::Write;
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-b", "main"]);
        let mut import = std::process::Command::new("git")
            .current_dir(repo.path())
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = import.stdin.take().unwrap();
        for i in 0..BATCH + 19 {
            writeln!(input, "commit refs/heads/main\nmark :{}\ncommitter Test <test@example.test> {} +0000\ndata 7\nCommit!\n", i + 1, 1_700_000_000+i).unwrap();
        }
        // The newest commit, on a card that forked from the 11th main
        // commit: its parent sits deep in the second page.
        writeln!(input, "commit refs/heads/card\ncommitter Test <test@example.test> 1800000000 +0000\ndata 5\nCard!\nfrom :11\n").unwrap();
        drop(input);
        assert!(import.wait().unwrap().success());
        let stream = Stream::start(
            Site::Local(repo.path().into()),
            scope::Scope::Local,
            egui::Context::default(),
        );
        stream.next.send(()).unwrap();
        let first = stream.pages.recv_timeout(BACKGROUND_DEADLINE).unwrap();
        assert_eq!(first.rows.len(), BATCH);
        assert!(!first.end);
        assert!(matches!(
            stream.pages.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        stream.next.send(()).unwrap();
        let second = stream.pages.recv_timeout(BACKGROUND_DEADLINE).unwrap();
        assert_eq!(second.rows.len(), 20);
        assert!(second.end);
        assert_eq!(first.rows.last().unwrap().color, second.rows[0].color);
        assert_eq!(
            first.rows.last().unwrap().commit.parents[0],
            second.rows[0].commit.hash
        );
        let card = &first.rows[0];
        assert_eq!(card.commit.subject, "Card!");
        let down = first.rows[1]
            .arrows
            .iter()
            .find(|a| a.direction == Direction::Down)
            .expect("the card fork is long");
        assert!(first.rows[2..].iter().all(|r| r.width == 1));
        let fork = second
            .rows
            .iter()
            .position(|r| r.commit.hash == card.commit.parents[0])
            .expect("the fork is on the second page");
        assert_eq!(second.rows[fork].color, down.color);
        let cancel = stream.cancel.clone();
        drop(stream);
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn scopes_walk_only_their_refs() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        git(dir, &["commit", "--allow-empty", "-m", "Root"]);
        git(dir, &["checkout", "-b", "topic"]);
        git(dir, &["commit", "--allow-empty", "-m", "Topic"]);
        git(dir, &["checkout", "main"]);
        git(dir, &["commit", "--allow-empty", "-m", "Main"]);
        // A foreign namespace and a stash: `--all` walked both.
        let tree = git(dir, &["rev-parse", "HEAD^{tree}"]);
        let private = git(dir, &["commit-tree", &tree, "-m", "Private"]);
        git(dir, &["update-ref", "refs/x/private", &private]);
        std::fs::write(dir.join("wip.txt"), "wip").unwrap();
        git(dir, &["add", "wip.txt"]);
        git(dir, &["stash"]);
        let read = |scope: scope::Scope| {
            let stream = Stream::start(Site::Local(dir.into()), scope, egui::Context::default());
            stream.next.send(()).unwrap();
            let page = stream.pages.recv_timeout(BACKGROUND_DEADLINE).unwrap();
            assert!(page.error.is_none(), "{:?}", page.error);
            let subjects: Vec<String> =
                page.rows.iter().map(|r| r.commit.subject.clone()).collect();
            (
                subjects,
                page.resolved.expect("first page carries the scope").label,
            )
        };
        assert_eq!(
            read(scope::Scope::Current),
            (
                vec!["Main".to_string(), "Root".to_string()],
                "main".to_string()
            )
        );
        assert_eq!(
            read(scope::Scope::Branch("refs/heads/topic".into())),
            (
                vec!["Topic".to_string(), "Root".to_string()],
                "topic".to_string()
            )
        );
        for scope in [scope::Scope::Local, scope::Scope::All] {
            let (subjects, _) = read(scope.clone());
            assert!(
                subjects.contains(&"Topic".to_string()),
                "{scope:?}: {subjects:?}"
            );
            assert!(
                !subjects.contains(&"Private".to_string()),
                "{scope:?}: {subjects:?}"
            );
            assert!(
                !subjects
                    .iter()
                    .any(|s| s.starts_with("WIP on") || s.starts_with("index on")),
                "{scope:?} walked the stash: {subjects:?}"
            );
        }
    }

    fn frame(
        ctx: &egui::Context,
        view: &mut HistoryView,
        rect: egui::Rect,
        base: egui::Id,
        events: Vec<egui::Event>,
    ) {
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(rect),
                events,
                ..Default::default()
            },
            |ui| view.show(ui, rect, true, base),
        );
    }
    fn click_at(
        ctx: &egui::Context,
        view: &mut HistoryView,
        rect: egui::Rect,
        base: egui::Id,
        pos: egui::Pos2,
    ) {
        frame(ctx, view, rect, base, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let press = egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(ctx, view, rect, base, vec![press]);
        }
    }
    /// Draw frames until `done` holds; workers answer between frames.
    fn settle(
        ctx: &egui::Context,
        view: &mut HistoryView,
        rect: egui::Rect,
        base: egui::Id,
        done: impl Fn(&HistoryView) -> bool,
    ) {
        let start = std::time::Instant::now();
        while !done(view) {
            assert!(start.elapsed() < BACKGROUND_DEADLINE, "view never settled");
            frame(ctx, view, rect, base, vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn moved_refs_offer_a_pill_when_scrolled_and_reread_silently_at_the_top() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        for i in 0..30 {
            git(dir, &["commit", "--allow-empty", "-m", &format!("c{i}")]);
        }
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 300.0));
        let base = egui::Id::new("pill-test");
        let mut view = HistoryView::new(Some(dir.to_path_buf()));
        view.scope = scope::Scope::Local;
        // Loaded, watched, and the first check (the watch arriving) done.
        let ready = |v: &HistoryView| {
            v.end && v.fingerprint.is_some() && v.refs_seen.is_some() && v.check.is_none()
        };
        settle(&ctx, &mut view, rect, base, ready);
        assert_eq!((view.count, view.pill), (30, None));
        let wheel = vec![
            egui::Event::PointerMoved(egui::pos2(200.0, 200.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                phase: egui::TouchPhase::Move,
                delta: egui::vec2(0.0, -200.0),
                modifiers: egui::Modifiers::NONE,
            },
        ];
        frame(&ctx, &mut view, rect, base, wheel);
        settle(&ctx, &mut view, rect, base, |v| v.scroll_y > 0.5);
        // A commit on a card branch the scope walks: one new commit.
        let pick = view.pages[0][5].commit.hash.clone();
        view.details
            .select(Site::Local(dir.to_path_buf()), pick.clone(), ctx.clone());
        git(dir, &["checkout", "-q", "-b", "card/a1"]);
        git(dir, &["commit", "--allow-empty", "-m", "card work"]);
        git(dir, &["checkout", "-q", "main"]);
        settle(&ctx, &mut view, rect, base, |v| v.pill == Some(1));
        assert_eq!(view.count, 30, "nothing re-read behind the human's back");
        let pill = view.pill_btn.expect("pill drawn");
        click_at(&ctx, &mut view, rect, base, pill.center());
        settle(&ctx, &mut view, rect, base, |v| v.end && v.count == 31);
        assert_eq!(view.pill, None);
        assert_eq!(
            view.details.selected(),
            Some(pick.as_str()),
            "the pill keeps the selection"
        );
        // At the top (a restart starts there), a move just re-reads.
        assert!(view.scroll_y <= 0.5);
        settle(&ctx, &mut view, rect, base, ready);
        git(dir, &["commit", "--allow-empty", "-m", "on main"]);
        // The old rows stay up through the re-read: no blank frame.
        let fewest = std::cell::Cell::new(usize::MAX);
        settle(&ctx, &mut view, rect, base, |v| {
            fewest.set(fewest.get().min(v.count));
            v.end && v.count == 32
        });
        assert_eq!(fewest.get(), 31, "the timeline never blanked");
        assert_eq!(view.pill, None);
        // A stash moves no ref Local walks: no pill, no re-read.
        settle(&ctx, &mut view, rect, base, ready);
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["stash"]);
        let until = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < until {
            frame(&ctx, &mut view, rect, base, vec![]);
            std::thread::sleep(Duration::from_millis(10));
        }
        settle(&ctx, &mut view, rect, base, ready);
        assert_eq!((view.count, view.pill), (32, None));
        assert_eq!(pill_text(0), "↻ History changed");
        assert_eq!(pill_text(3), "↻ 3 new commits");
    }

    #[test]
    fn unwatched_history_rechecks_refs_on_refocus_and_offers_refresh() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        git(dir, &["commit", "--allow-empty", "-m", "c0"]);
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 300.0));
        let base = egui::Id::new("unwatched");
        let mut view = HistoryView::new(Some(dir.to_path_buf()));
        // Without a watch (a network share), focus drives the re-checks.
        view.follow = watch::Follow::off();
        let show = |view: &mut HistoryView, active: bool| {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ui| view.show(ui, rect, active, base),
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let deadline = std::time::Instant::now() + BACKGROUND_DEADLINE;
        while !(view.end && view.fingerprint.is_some() && view.check.is_none()) {
            assert!(std::time::Instant::now() < deadline, "never loaded");
            show(&mut view, true);
        }
        assert_eq!(view.count, 1);
        assert_ne!(
            view.refresh_btn,
            egui::Rect::NOTHING,
            "unwatched: Refresh shows"
        );
        git(dir, &["commit", "--allow-empty", "-m", "c1"]);
        // Staying active never re-checks.
        for _ in 0..40 {
            show(&mut view, true);
        }
        assert!(view.check.is_none());
        assert_eq!(view.count, 1);
        // Focus away and back: at the top, the move just re-reads.
        show(&mut view, false);
        show(&mut view, true);
        let deadline = std::time::Instant::now() + BACKGROUND_DEADLINE;
        while !(view.end && view.count == 2) {
            assert!(
                std::time::Instant::now() < deadline,
                "refocus never re-read"
            );
            show(&mut view, true);
        }
    }

    #[test]
    fn scope_dropdown_picks_a_branch_and_keeps_the_selected_commit() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        git(dir, &["commit", "--allow-empty", "-m", "Root"]);
        git(dir, &["checkout", "-b", "topic"]);
        git(dir, &["commit", "--allow-empty", "-m", "Topic"]);
        git(dir, &["checkout", "main"]);
        git(dir, &["commit", "--allow-empty", "-m", "Main"]);
        // More than FILTER_MIN branches, so the filter field shows.
        for i in 0..9 {
            git(dir, &["branch", &format!("card/c{i}")]);
        }
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let base = egui::Id::new("scope-pick");
        let mut view = HistoryView::new(Some(dir.into()));
        settle(&ctx, &mut view, rect, base, |v| v.end);
        assert_eq!(view.label.as_deref(), Some("main"));
        let main = view.pages[0][0].commit.hash.clone();
        view.details
            .select(Site::Local(dir.into()), main.clone(), ctx.clone());

        let btn = view.scope_btn.center();
        click_at(&ctx, &mut view, rect, base, btn);
        settle(&ctx, &mut view, rect, base, |v| {
            v.scope_rows.iter().any(|(n, _)| n == "topic")
        });
        // No upstream is configured, so the Current row is just the branch.
        assert_eq!(view.scope_rows[0].0, "main");
        // Clicking the filter field must not close the popup.
        let filter = view
            .filter_rect
            .expect("more than FILTER_MIN branches show the filter");
        click_at(&ctx, &mut view, rect, base, filter.center());
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(view.popup_open, "the filter click closed the popup");

        let topic = view
            .scope_rows
            .iter()
            .find(|(n, _)| n == "topic")
            .unwrap()
            .1;
        click_at(&ctx, &mut view, rect, base, topic.center());
        assert_eq!(view.scope, scope::Scope::Branch("refs/heads/topic".into()));
        assert_eq!(
            view.details.selected(),
            Some(main.as_str()),
            "details keep the commit"
        );
        settle(&ctx, &mut view, rect, base, |v| v.end);
        let subjects: Vec<&str> = view
            .pages
            .iter()
            .flatten()
            .map(|r| r.commit.subject.as_str())
            .collect();
        assert_eq!(subjects, ["Topic", "Root"]);
        assert_eq!(view.label.as_deref(), Some("topic"));
        assert!(!view.popup_open, "a pick closes the popup");
    }

    #[test]
    fn scope_dropdown_without_a_directory_still_offers_the_scopes() {
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let base = egui::Id::new("scope-none");
        let mut view = HistoryView::new(None);
        frame(&ctx, &mut view, rect, base, vec![]);
        let btn = view.scope_btn.center();
        click_at(&ctx, &mut view, rect, base, btn);
        frame(&ctx, &mut view, rect, base, vec![]);
        let names: Vec<&str> = view.scope_rows.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Current branch", "Local branches", "All"]);
        assert!(
            matches!(view.branches, Some(Err(_))),
            "no Git ran without a directory"
        );
    }

    #[test]
    fn text_column_grows_at_once_and_eases_back() {
        let dt = 1.0 / 60.0;
        assert_eq!(
            ease_lanes(2.0, 0.0, 6.0, dt),
            (6.0, 0.0),
            "growth is instant"
        );
        assert_eq!(ease_lanes(3.0, 0.0, 3.0, dt), (3.0, 0.0), "steady state");
        assert_eq!(
            ease_lanes(4.0, 9.0, 5.0, dt),
            (5.0, 0.0),
            "growth cancels a shrink"
        );
        let (mut lanes, mut rate, mut frames) = (6.0f32, 0.0f32, 0);
        while lanes > 2.0 {
            let (next, r) = ease_lanes(lanes, rate, 2.0, dt);
            assert!(next < lanes && next >= 2.0, "{lanes} -> {next}");
            (lanes, rate, frames) = (next, r, frames + 1);
            assert!(frames <= 10, "shrink took longer than EASE_S");
        }
        // 0.15 s at 60 fps is 9 frames; float rounding may add one.
        assert!((9..=10).contains(&frames), "{frames} frames");
        assert_eq!(rate, 0.0, "a finished shrink forgets its rate");
    }

    #[test]
    fn subjects_start_after_the_widest_graph_on_screen() {
        let mut view = HistoryView::new(None);
        view.end = true;
        let mut g = Graph::default();
        let mut rows = Vec::new();
        // 100 linear rows (1 lane), an octopus opening 6 lanes for ~60 rows,
        // then 200 linear rows again.
        for i in 0..100 {
            let parent = if i < 99 {
                format!("a{}", i + 1)
            } else {
                "m".into()
            };
            rows.push(g.push(commit(&format!("a{i}"), &[&parent])));
        }
        let heads: Vec<String> = (0..6).map(|k| format!("b{k}_0")).collect();
        let heads: Vec<&str> = heads.iter().map(String::as_str).collect();
        rows.push(g.push(commit("m", &heads)));
        for k in 0..6 {
            for j in 0..10 {
                let parent = if j < 9 {
                    format!("b{k}_{}", j + 1)
                } else {
                    "r".into()
                };
                rows.push(g.push(commit(&format!("b{k}_{j}"), &[&parent])));
            }
        }
        rows.push(g.push(commit("r", &["c0"])));
        for i in 0..200 {
            let parent = format!("c{}", i + 1);
            let parents: &[&str] = if i < 199 { &[&parent] } else { &[] };
            rows.push(g.push(commit(&format!("c{i}"), parents)));
        }
        view.count = rows.len();
        view.pages.push(rows);
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let base = egui::Id::new("column");
        let narrow = 2.0 * LANE_W;
        let wheel = |dy: f32| {
            vec![
                egui::Event::PointerMoved(egui::pos2(200.0, 300.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    phase: egui::TouchPhase::Move,
                    delta: egui::vec2(0.0, dy),
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        frame(&ctx, &mut view, rect, base, vec![]);
        assert_eq!(view.drawn_graph_w, narrow, "top of history is one lane");
        // Scroll into the octopus stretch (row 101 onward).
        frame(&ctx, &mut view, rect, base, wheel(-104.0 * ROW_H));
        settle(&ctx, &mut view, rect, base, |v| v.drawn.start >= 100);
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(view.drawn.start < 150, "{:?}", view.drawn);
        assert_eq!(
            view.drawn_graph_w,
            7.0 * LANE_W,
            "six lanes on screen, instantly"
        );
        // Back to the top: the column glides back within the ease.
        frame(&ctx, &mut view, rect, base, wheel(200.0 * ROW_H));
        settle(&ctx, &mut view, rect, base, |v| v.drawn.start == 0);
        // Headless frames advance `stable_dt` by egui's default 1/60 s, so
        // 15 frames (0.25 s) outlast the 0.15 s ease.
        for _ in 0..15 {
            frame(&ctx, &mut view, rect, base, vec![]);
        }
        assert_eq!(view.drawn_graph_w, narrow);
    }

    /// A Remote's dialogue script ([`git::dialogue_script`]) under a local
    /// `sh` standing in for ssh: in `~/<leaf>` with `HOME` at `home`, and a
    /// `git` that logs each command to `log` before running the real one.
    /// `None` when `sh` is not on PATH.
    pub(super) fn dialogue_over_sh(
        home: &std::path::Path,
        leaf: &str,
        log: &std::path::Path,
    ) -> Option<std::process::Command> {
        let fake = "git() { printf '%s\\n' \"$*\" >> \"$GITLOG\"; command git \"$@\"; }\n";
        dialogue_over_sh_with(home, leaf, log, fake)
    }
    /// [`dialogue_over_sh`] with `fake` defining the `git` it runs.
    fn dialogue_over_sh_with(
        home: &std::path::Path,
        leaf: &str,
        log: &std::path::Path,
        fake: &str,
    ) -> Option<std::process::Command> {
        let have_sh = std::process::Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !have_sh {
            eprintln!("skipped: no sh");
            return None;
        }
        let _ = std::fs::remove_file(log);
        let script = git::dialogue_script(&format!("~/{leaf}"));
        let exec = "exec git --no-pager \"$@\" </dev/null; fi";
        assert_eq!(script.matches(exec).count(), 1);
        // A shell function cannot be exec'd: run it, then leave as exec would.
        let script = script.replace(exec, "git --no-pager \"$@\" </dev/null; exit $?; fi");
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", &crate::remote::posix_line(&format!("{fake}{script}"))])
            .env("HOME", home.to_string_lossy().replace('\\', "/"))
            .env("GITLOG", log.to_string_lossy().replace('\\', "/"));
        Some(cmd)
    }

    /// A link for [`read_through`]: a new [`dialogue_over_sh`] process each
    /// time the read opens one.
    type Links = Box<dyn FnMut() -> std::process::Command + Send>;

    /// [`dialogue_over_sh`] as a [`Links`]; `None` without `sh`.
    fn links(home: &std::path::Path, leaf: &str, log: &std::path::Path) -> Option<Links> {
        dialogue_over_sh(home, leaf, log)?;
        let (home, leaf, log) = (home.to_path_buf(), leaf.to_owned(), log.to_path_buf());
        Some(Box::new(move || {
            dialogue_over_sh(&home, &leaf, &log).expect("sh was there")
        }))
    }

    /// A whole History read, every page asked for in turn as scrolling asks:
    /// each row as (hash, lane, width, refs), or the read's error (`moved`
    /// when the refs moved across a released link). `link`: over those
    /// processes as a Remote reads, let go after `idle`; `None`: at `site`.
    /// `between(k)` runs after page `k` before the next is asked for.
    fn read_through(
        link: Option<Links>,
        site: Site,
        scope: scope::Scope,
        idle: Option<Duration>,
        mut between: impl FnMut(usize),
    ) -> Result<Vec<(String, usize, usize, String)>, String> {
        let (next, requests) = mpsc::sync_channel(1);
        let (tx, pages) = mpsc::sync_channel(1);
        let on = place(&site);
        std::thread::spawn(move || {
            let stop = Arc::new(AtomicBool::new(false));
            let mut link = link;
            let mut open = || match &mut link {
                Some(make) => git::Reads::streaming_over(make(), &stop, scope::TIMEOUT),
                None => git::Reads::streaming(&site, &stop, scope::TIMEOUT),
            };
            let ctx = egui::Context::default();
            let result = stream_history(
                &mut open,
                idle,
                scope,
                on.as_deref(),
                &requests,
                &tx,
                &stop,
                &ctx,
            );
            if let Err(error) = result {
                let _ = tx.send(Page::failed(error, true));
            }
        });
        let mut rows = Vec::new();
        for k in 0.. {
            next.send(()).unwrap();
            let page = pages.recv_timeout(BACKGROUND_DEADLINE).unwrap();
            if page.moved {
                return Err("moved".into());
            }
            if let Some(error) = page.error {
                return Err(error);
            }
            rows.extend(
                page.rows
                    .into_iter()
                    .map(|r| (r.commit.hash, r.lane, r.width, r.commit.refs)),
            );
            if page.end {
                break;
            }
            between(k);
        }
        Ok(rows)
    }

    /// `n` commits on main, a card branch forking from the 11th, and a tag.
    fn history(n: usize) -> tempfile::TempDir {
        use std::io::Write;
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        let mut import = std::process::Command::new("git")
            .current_dir(dir)
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = import.stdin.take().unwrap();
        for i in 0..n {
            writeln!(input, "commit refs/heads/main\nmark :{}\ncommitter Test <test@example.test> {} +0000\ndata 7\nCommit!\n", i + 1, 1_700_000_000 + i).unwrap();
        }
        writeln!(input, "commit refs/heads/card/x\ncommitter Test <test@example.test> 1800000000 +0000\ndata 5\nCard!\nfrom :11\n").unwrap();
        drop(input);
        assert!(import.wait().unwrap().success());
        git(dir, &["reset", "-q", "--hard", "main"]);
        git(dir, &["tag", "v1", "main~3"]);
        repo
    }

    /// The commands a [`dialogue_over_sh`] link ran, `--no-pager` dropped.
    fn ran(log: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim_start_matches("--no-pager ").to_owned())
            .collect()
    }

    /// A History refresh on a Remote is one link: the scope's reads, the
    /// fingerprint and the log, later pages included, all go over the one
    /// process, and read exactly what Local reads of the same repository.
    /// So is a ref check. Run for real under a local `sh` standing in for
    /// ssh; skips when there is none.
    #[test]
    fn history_reads_over_one_link_exactly_as_it_reads_locally() {
        // Two pages of it.
        let repo = history(BATCH + 19);
        let dir = repo.path();
        let home = dir.parent().unwrap();
        let leaf = dir.file_name().unwrap().to_string_lossy().into_owned();
        let logs = tempfile::tempdir().unwrap();
        let log = logs.path().join("git.log");
        let local = Site::Local(dir.to_path_buf());
        // Current walks main alone; All takes the card too.
        for (scope, rows) in [
            (scope::Scope::Current, BATCH + 19),
            (scope::Scope::All, BATCH + 20),
        ] {
            let Some(link) = links(home, &leaf, &log) else {
                return;
            };
            let idle = Some(REMOTE_IDLE);
            let there = read_through(Some(link), local.clone(), scope.clone(), idle, |_| {});
            let here = read_through(None, local.clone(), scope.clone(), None, |_| {});
            assert_eq!(there.as_ref().map(Vec::len), Ok(rows), "{scope:?}");
            assert_eq!(there, here, "{scope:?}");
            let ran = ran(&log);
            // Every read of the refresh went over the one process.
            assert_eq!(ran.first().map(String::as_str), Some("rev-parse --git-dir"));
            assert!(ran.last().unwrap().starts_with("log "), "{ran:?}");
            assert_eq!(ran.iter().filter(|c| c.starts_with("log ")).count(), 1);
            assert!(
                ran.iter().any(|c| c.starts_with("for-each-ref ")),
                "{ran:?}"
            );
        }
        // A ref check: the fingerprint, then the count, over one link.
        let Some(link) = dialogue_over_sh(home, &leaf, &log) else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let mut reads = git::Reads::over(link, &stop, scope::TIMEOUT);
        let mut here = git::Reads::new(&local, &stop, scope::TIMEOUT);
        let old = scope::read_fingerprint(&mut here, &scope::Scope::Local).unwrap();
        git(dir, &["commit", "--allow-empty", "-q", "-m", "one more"]);
        let now = scope::read_fingerprint(&mut reads, &scope::Scope::Local).unwrap();
        assert_ne!(now.hash, old.hash);
        let walks = ["HEAD".to_owned(), "--branches".to_owned()];
        assert_eq!(scope::new_commits(&mut reads, &walks, &old.tips), Some(1));
        drop(reads);
        assert_eq!(ran(&log).len(), 3, "{:?}", ran(&log));
        // No repository there: git's own words, not a guess.
        let plain = format!("{leaf}-plain");
        std::fs::create_dir(home.join(&plain)).unwrap();
        let Some(link) = links(home, &plain, &log) else {
            return;
        };
        let error = read_through(
            Some(link),
            on_box("~/app"),
            scope::Scope::Current,
            Some(REMOTE_IDLE),
            |_| {},
        )
        .unwrap_err();
        assert!(
            error.starts_with("On box, in ~/app: ") && error.contains("not a git repository"),
            "{error}"
        );
        let _ = std::fs::remove_dir(home.join(&plain));
    }

    /// A Remote read left waiting lets its link go and keeps its layout: the
    /// next page opens one more link that goes on after the commits read
    /// (`--skip`), and the rows before and after the gap are exactly one
    /// unbroken read's. If the refs moved in the gap, it says so instead of
    /// stitching two histories. Real `sh` for ssh; skips without one.
    #[test]
    fn an_idle_remote_read_lets_its_link_go_and_reads_on_after_it() {
        // Long enough that the first page's lookahead stops short of the end.
        let repo = history(4 * BATCH);
        let dir = repo.path();
        let home = dir.parent().unwrap();
        let leaf = dir.file_name().unwrap().to_string_lossy().into_owned();
        let logs = tempfile::tempdir().unwrap();
        let log = logs.path().join("git.log");
        let local = Site::Local(dir.to_path_buf());
        // Zero: every page after the first lets its link go before the
        // next is asked for. No sleep to be long enough.
        let idle = Some(Duration::ZERO);
        let gap = |_| {};
        for scope in [scope::Scope::Current, scope::Scope::All] {
            let Some(link) = links(home, &leaf, &log) else {
                return;
            };
            let there = read_through(Some(link), local.clone(), scope.clone(), idle, gap);
            let here = read_through(None, local.clone(), scope.clone(), None, |_| {});
            assert_eq!(there, here, "{scope:?}");
            // The log holds the second link's commands: a fingerprint, then
            // the log again past what the first one read.
            let ran = ran(&log);
            assert_eq!(ran.len(), 3, "{ran:?}");
            assert!(ran[0].starts_with("for-each-ref "), "{ran:?}");
            assert!(
                ran[2].starts_with("log ") && ran[2].contains(" --skip="),
                "{ran:?}"
            );
        }
        // Refs move in the gap: read again from the top.
        let Some(link) = links(home, &leaf, &log) else {
            return;
        };
        let moved = read_through(Some(link), local, scope::Scope::Current, idle, |_| {
            git(dir, &["commit", "--allow-empty", "-q", "-m", "in the gap"]);
        });
        assert_eq!(moved, Err("moved".into()));
    }

    fn on_box(dir: &str) -> Site {
        Site::Remote {
            remote: "box".into(),
            dir: dir.into(),
        }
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

    /// A pick from the Site menu is a pin: the Site moves at once, focus no
    /// longer moves it, and every pick is saved, a second one included.
    #[test]
    fn a_picked_site_is_shown_and_pinned() {
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let home = PathBuf::from(r"H:\src\app");
        let local = Site::Local(home.clone());
        let mut view = HistoryView::new(Some(home));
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
    /// the old timeline at once; the same Site again changes nothing; a pin
    /// holds the Site and is saved; an idle agent asks only for its Remote.
    #[test]
    fn history_follows_an_unpinned_site_and_a_pin_holds_it() {
        let home = PathBuf::from(r"H:\src\app");
        let local = Site::Local(home.clone());
        let mut view = HistoryView::new(Some(home.clone()));
        assert_eq!((view.site(), view.pinned()), (Some(&local), false));
        let (next, _requests) = mpsc::sync_channel(1);
        let (_pages_tx, pages) = mpsc::sync_channel(1);
        let read = Arc::new(AtomicBool::new(false));
        view.stream = Some(Stream {
            next,
            pages,
            cancel: read.clone(),
        });
        let mut graph = Graph::default();
        view.pages.push(vec![graph.push(commit("a", &[]))]);
        view.count = 1;
        view.scope = scope::Scope::All;
        view.label = Some("All".into());
        // The same Site: the read runs on.
        view.follow(local.clone());
        assert!(!read.load(Ordering::Relaxed) && view.stream.is_some());
        view.follow(on_box("~/app"));
        assert!(read.load(Ordering::Relaxed), "the read was cancelled");
        assert_eq!(view.site(), Some(&on_box("~/app")));
        assert!(view.stream.is_none() && view.pages.is_empty() && view.count == 0);
        assert_eq!(view.label, None, "the Local label is not shown there");
        assert_eq!(view.scope, scope::Scope::All, "the scope carries over");
        // Another directory on the same Remote is another Site.
        view.follow(on_box("~/other"));
        assert_eq!(view.site(), Some(&on_box("~/other")));
        // Pinned: focus moves nothing, and the manager is told to save.
        view.pin();
        assert!(matches!(view.acts.as_slice(), [HistoryAct::PinToggled]));
        view.follow(local.clone());
        assert_eq!(view.site(), Some(&on_box("~/other")));
        view.acts.clear();
        view.unpin();
        assert!(matches!(view.acts.as_slice(), [HistoryAct::PinToggled]));
        view.follow(local.clone());
        assert_eq!(view.site(), Some(&local));
        // A pin on a Remote that is gone stays there.
        let gone = Site::Remote {
            remote: "gone".into(),
            dir: "~/app".into(),
        };
        view.restore_pin(Some(gone.clone()));
        assert_eq!((view.site(), view.pinned()), (Some(&gone), true));
        // An idle agent asks only the Remote it ran on.
        view.restore_pin(Some(on_box("~/app")));
        view.remote_settled("winbox");
        assert!(!view.due);
        view.remote_settled("BOX");
        assert!(view.due);
    }

    /// On a Remote: one read per trigger (a Site change, becoming active,
    /// an agent there going idle, Retry), nothing per frame; a failure
    /// stands alone with Retry; a Windows Remote reads as a Posix one; a
    /// Remote with no directory starts nothing. Under test the seam refuses
    /// the network,
    /// so every read there fails as an unreachable Remote would.
    #[test]
    fn a_remote_history_reads_only_on_its_triggers_and_shows_failures_alone() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        git(dir, &["commit", "--allow-empty", "-m", "c0"]);
        git(dir, &["commit", "--allow-empty", "-m", "c1"]);
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 300.0));
        let base = egui::Id::new("remote-history");
        let mut view = HistoryView::new(Some(dir.to_path_buf()));
        view.follow = watch::Follow::off();
        let show = |view: &mut HistoryView, active: bool| {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ui| view.show(ui, rect, active, base),
            );
        };
        let settle = |view: &mut HistoryView| {
            let deadline = std::time::Instant::now() + BACKGROUND_DEADLINE;
            while !(view.end && view.check.is_none()) {
                assert!(std::time::Instant::now() < deadline, "never settled");
                show(view, true);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        show(&mut view, true);
        settle(&mut view);
        assert_eq!((view.count, view.error.as_deref()), (2, None));
        view.follow(on_box("~/app"));
        show(&mut view, true);
        settle(&mut view);
        assert!(!view.reading);
        assert_eq!(view.error.as_deref(), Some(crate::remote_probe::UNDER_TEST));
        assert_eq!(view.count, 0, "no Local rows under the Remote's error");
        assert_ne!(
            view.refresh_btn,
            egui::Rect::NOTHING,
            "the strip has Refresh"
        );
        // Frames start nothing.
        let reads = view.generation;
        for _ in 0..5 {
            show(&mut view, true);
        }
        assert_eq!(view.generation, reads);
        // Becoming active again reads.
        show(&mut view, false);
        show(&mut view, true);
        assert_eq!(view.generation, reads + 1, "refocus reads the Remote");
        settle(&mut view);
        // Another Remote's agent going idle reads nothing; this one's does.
        view.remote_settled("winbox");
        show(&mut view, true);
        assert_eq!(view.generation, reads + 1);
        view.remote_settled("BOX");
        show(&mut view, true);
        assert_eq!(view.generation, reads + 2, "an idle agent there reads it");
        settle(&mut view);
        // A Windows Remote reads as any Remote does.
        let reads = view.generation;
        view.follow(Site::Remote {
            remote: "winbox".into(),
            dir: r"C:\app".into(),
        });
        show(&mut view, true);
        settle(&mut view);
        assert!(!view.stuck);
        assert_eq!(view.generation, reads + 1, "a Windows Remote is read");
        assert_eq!(view.error.as_deref(), Some(crate::remote_probe::UNDER_TEST));
        // A Remote Session with no directory to name.
        view.follow(on_box(""));
        show(&mut view, true);
        assert!(view.stream.is_none() && view.stuck);
        assert!(
            view.error
                .as_deref()
                .is_some_and(|e| e.starts_with("No directory on box")),
            "{:?}",
            view.error
        );
        // A read in flight on a Remote keeps Refresh a button: the read
        // may hang on a live link, and Refresh is the way out.
        view.follow(on_box("~/app"));
        let (next, _requests) = mpsc::sync_channel(1);
        let (_pages_tx, pages) = mpsc::sync_channel(1);
        view.stream = Some(Stream {
            next,
            pages,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        view.reading = true;
        show(&mut view, true);
        assert_ne!(
            view.refresh_btn,
            egui::Rect::NOTHING,
            "Refresh, not a spinner"
        );
        // Back to Local reads its timeline again.
        view.follow(Site::Local(dir.to_path_buf()));
        show(&mut view, true);
        settle(&mut view);
        assert_eq!((view.count, view.error.as_deref()), (2, None));
        assert!(!view.stuck);
    }

    /// A stream whose pages and requests the test holds.
    fn fake_stream(view: &mut HistoryView) -> (mpsc::Receiver<()>, mpsc::SyncSender<Page>) {
        let (next, requests) = mpsc::sync_channel(8);
        let (tx, pages) = mpsc::sync_channel(8);
        view.stream = Some(Stream {
            next,
            pages,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        (requests, tx)
    }

    fn page(rows: Vec<Row>, error: Option<&str>) -> Page {
        Page {
            rows,
            end: false,
            error: error.map(str::to_owned),
            resolved: None,
            fingerprint: None,
            moved: false,
        }
    }

    /// Rows a short page cut by a failure leaves are joined so every page
    /// but the last holds `BATCH`, which is how rows are found.
    #[test]
    fn short_pages_join_into_full_ones() {
        let mut view = HistoryView::new(None);
        let mut graph = Graph::default();
        let mut rows = |n: usize| -> Vec<Row> {
            (0..n)
                .map(|i| graph.push(commit(&i.to_string(), &[])))
                .collect()
        };
        view.join(rows(3));
        view.join(rows(BATCH));
        view.join(Vec::new());
        view.join(rows(2));
        let sizes: Vec<usize> = view.pages.iter().map(Vec::len).collect();
        assert_eq!(sizes, [BATCH, 5]);
    }

    /// On a Remote, a page that fails after rows keeps them, the selection
    /// and the details pane; no page is asked for until Retry at the end of
    /// the list, which reads on. Refs that moved across a released link
    /// re-read from the top, keeping the selection.
    #[test]
    fn a_late_remote_failure_keeps_the_rows_and_retry_reads_on() {
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let base = egui::Id::new("late");
        let mut view = HistoryView::new(Some(PathBuf::from(r"H:\src\app")));
        view.follow(on_box("~/app"));
        let (requests, pages) = fake_stream(&mut view);
        let mut graph = Graph::default();
        let mut rows = |from: usize, n: usize| -> Vec<Row> {
            (from..from + n)
                .map(|i| graph.push(commit(&format!("{i:040}"), &[])))
                .collect()
        };
        pages.send(page(rows(0, 5), None)).unwrap();
        frame(&ctx, &mut view, rect, base, vec![]);
        assert_eq!(view.count, 5);
        let picked = view.pages[0][2].commit.hash.clone();
        view.details
            .select(on_box("~/app"), picked.clone(), ctx.clone());
        while requests.try_recv().is_ok() {}
        view.pending = true;
        pages
            .send(page(rows(5, 2), Some("Connection to box closed")))
            .unwrap();
        frame(&ctx, &mut view, rect, base, vec![]);
        assert_eq!(view.count, 7, "the rows stay");
        assert_eq!(view.error.as_deref(), Some("Connection to box closed"));
        assert_eq!(view.details.selected(), Some(picked.as_str()));
        for _ in 0..3 {
            frame(&ctx, &mut view, rect, base, vec![]);
        }
        assert!(
            requests.try_recv().is_err(),
            "nothing asked after a failure"
        );
        // Retry, on the row after the last.
        let retry = egui::pos2(40.0, 45.0 + strip::STRIP_H + ROW_H * 7.0);
        click_at(&ctx, &mut view, rect, base, retry);
        assert_eq!(view.error, None);
        assert!(requests.try_recv().is_ok(), "Retry asks for the next page");
        assert_eq!(view.count, 7);
        // The refs moved meanwhile: from the top, selection kept.
        let generation = view.generation;
        pages
            .send(Page {
                moved: true,
                ..page(Vec::new(), None)
            })
            .unwrap();
        frame(&ctx, &mut view, rect, base, vec![]);
        assert_eq!(view.generation, generation + 1);
        assert_eq!(view.details.selected(), Some(picked.as_str()));
    }

    /// An idle agent's ask that lands while a ref check is in flight is
    /// kept, then runs once.
    #[test]
    fn an_idle_agents_ask_waits_for_a_check_in_flight_and_runs_once() {
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 300.0));
        let base = egui::Id::new("due");
        let mut view = HistoryView::new(Some(PathBuf::from(r"H:\src\app")));
        view.follow(on_box("~/app"));
        // Read, and checking.
        view.end = true;
        view.fingerprint = Some(scope::Fingerprint::default());
        let (answer, result) = mpsc::sync_channel(1);
        view.check = Some(Check {
            cancel: Arc::new(AtomicBool::new(false)),
            result,
        });
        view.was_active = true;
        view.remote_settled("box");
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(view.due, "kept while the check runs");
        answer.send(None).unwrap();
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(!view.due && view.check.is_some(), "then it runs");
        // Under test the seam refuses the network: the check ends quietly.
        let deadline = std::time::Instant::now() + BACKGROUND_DEADLINE;
        while view.check.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the check never ended"
            );
            frame(&ctx, &mut view, rect, base, vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(view.check.is_none(), "once");
    }

    /// The silent re-read at the top does not flash the strip's spinner;
    /// a Refresh shows it.
    #[test]
    fn a_silent_local_reread_shows_no_spinner() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "History Test"]);
        git(dir, &["config", "user.email", "history@example.test"]);
        git(dir, &["commit", "--allow-empty", "-m", "c0"]);
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 300.0));
        let base = egui::Id::new("quiet");
        let mut view = HistoryView::new(Some(dir.to_path_buf()));
        view.follow = watch::Follow::off();
        view.end = true;
        view.fingerprint = Some(scope::Fingerprint::default());
        // A ref check says the refs moved, at the top: a silent re-read.
        let (answer, result) = mpsc::sync_channel(1);
        answer.send(Some(1)).unwrap();
        view.check = Some(Check {
            cancel: Arc::new(AtomicBool::new(false)),
            result,
        });
        frame(&ctx, &mut view, rect, base, vec![]);
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(view.stream.is_some() && !view.reading, "no spinner");
        // Refresh: a spinner until the first page.
        view.restart(&ctx, scope::Scope::Current, false);
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(view.reading, "a spinner");
        settle(&ctx, &mut view, rect, base, |v| v.end);
        assert!(!view.reading);
    }

    /// A link that dies in the middle of a log record says why (ssh's own
    /// text), not that the record was incomplete. Locally the record's own
    /// error comes at once, as it always has.
    #[test]
    fn a_link_dying_mid_record_says_why() {
        let repo = history(20);
        let dir = repo.path();
        let home = dir.parent().unwrap();
        let leaf = dir.file_name().unwrap().to_string_lossy().into_owned();
        let logs = tempfile::tempdir().unwrap();
        let log = logs.path().join("git.log");
        let fake = "git() { case \"$2\" in log) printf 'abc\\000de'; \
                    echo 'Connection to box closed.' >&2; return 255;; \
                    *) command git \"$@\";; esac; }\n";
        for idle in [Some(REMOTE_IDLE), None] {
            if dialogue_over_sh_with(home, &leaf, &log, fake).is_none() {
                return;
            }
            let (home, leaf, log) = (home.to_path_buf(), leaf.clone(), log.clone());
            let link: Links = Box::new(move || {
                dialogue_over_sh_with(&home, &leaf, &log, fake).expect("sh was there")
            });
            let read = read_through(
                Some(link),
                Site::Local(dir.to_path_buf()),
                scope::Scope::Current,
                idle,
                |_| {},
            );
            let want = match idle {
                Some(_) => "Connection to box closed.",
                None => "Git returned an incomplete or oversized history record",
            };
            assert_eq!(read, Err(want.into()), "{idle:?}");
        }
    }

    /// Retry after the worker stopped with rows on screen restarts the
    /// read: there is no worker left to read on.
    #[test]
    fn retry_after_the_worker_stopped_restarts() {
        let ctx = egui::Context::default();
        seed_remotes(&ctx);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let base = egui::Id::new("stopped");
        let mut view = HistoryView::new(Some(PathBuf::from(r"H:\src\app")));
        view.follow(on_box("~/app"));
        let (_requests, pages) = fake_stream(&mut view);
        let mut graph = Graph::default();
        let rows = (0..5)
            .map(|i| graph.push(commit(&format!("{i:040}"), &[])))
            .collect();
        pages.send(page(rows, None)).unwrap();
        frame(&ctx, &mut view, rect, base, vec![]);
        drop(pages);
        frame(&ctx, &mut view, rect, base, vec![]);
        assert!(view.end && view.error.is_some() && view.count == 5);
        let generation = view.generation;
        let retry = egui::pos2(40.0, 45.0 + strip::STRIP_H + ROW_H * 5.0);
        click_at(&ctx, &mut view, rect, base, retry);
        assert!(view.generation > generation, "Retry restarted the read");
    }
}
