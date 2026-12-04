//! Agent dispatch control channel: a named pipe (`\\.\pipe\foreman`) any local
//! process can use to open a terminal inside the running foreman. See
//! docs/epics/agent-dispatch-epic.md.

pub mod tunnel;

/// Pipe name; `GenericNamespaced` maps it to `\\.\pipe\foreman` on Windows.
pub const PIPE: &str = "foreman";

/// This GUI instance's own control pipe name, served alongside [`PIPE`] and
/// injected into every terminal as `FOREMAN_PIPE`. The well-known name is
/// bound by the first-launched instance (`create_sync` fails for later ones);
/// an agent inside a later instance that talked to `PIPE` could reach the
/// installed host and get "unknown cmd" for verbs its own host supports.
/// The instance pipe makes in-foreman clients bind to the host that spawned
/// them, deterministically. Pid + nonce for uniqueness among live instances
/// (same recipe as the title pipe).
pub fn instance_pipe() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("foreman-ctl-{}-{nonce}", std::process::id())
    })
}

/// Which pipe a CLI invocation talks to: the host-injected `FOREMAN_PIPE`
/// inside a foreman terminal, the well-known [`PIPE`] outside one.
fn client_pipe() -> String {
    pipe_for(std::env::var("FOREMAN_PIPE").ok())
}

/// Pure seam for [`client_pipe`]: blank or unset env falls back to [`PIPE`].
fn pipe_for(env: Option<String>) -> String {
    env.filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| PIPE.to_string())
}

/// How long the pipe server waits for the GUI to answer one request. The GUI
/// drain uses the same constant to drop requests the server has given up on.
pub const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Client-side deadline for connecting to a busy pipe. The server handles one
/// connection at a time, so concurrent dispatchers queue on the pipe (the
/// `interprocess` crate waits on `ERROR_PIPE_BUSY` via `WaitNamedPipeW`); the
/// deadline turns "server wedged by a bad client" from an infinite hang into
/// an error the dispatching agent can act on.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How many chat lines a bare `--history` (no count) returns.
pub const DEFAULT_HISTORY: usize = 20;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OpenRequest {
    pub cmd: String, // always "open" in v1
    #[serde(default)]
    pub project: Option<String>, // "p3"; None = focused project
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    pub command: Vec<String>,
    /// `--on NAME`: run on that Remote over SSH. `cwd` is then a directory
    /// on the Remote. Skipped when unset (wire compat v1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, Default)]
pub struct OpenReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>, // "t4" — unique only within its project
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>, // "p1"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Generic line-per-line payload — chat `--history` results and `status`
    /// listings both ride here; `report()` prints it line per line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<String>>,
    /// The posted message's seq — what a later reply cites via `--re`. Set
    /// only on a successful post reply; skipped on the wire when None so v1
    /// replies stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// The id `kanban add` created. Skipped on the wire when None so v1
    /// replies stay byte-identical (same pattern as `seq`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Per-cell attribute grid for `snapshot --attrs`. None (omitted on the
    /// wire) unless `--attrs` was requested, so v1 replies stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cells: Option<Vec<Vec<crate::inspect::CellData>>>,
    /// Cursor position + shape for `snapshot --cursor`. None (omitted on the
    /// wire) unless `--cursor` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<crate::inspect::CursorInfo>,
}

impl OpenReply {
    pub fn err(msg: impl Into<String>) -> Self {
        OpenReply {
            ok: false,
            error: Some(msg.into()),
            ..Default::default()
        }
    }
}

/// Project chat post or history read (spec: agent-group-chat §1). Exactly one
/// of `text` (post) / `history` (read last N) must be set — the client
/// enforces this; the server treats `history` as the discriminator. `from` is
/// the sender's own terminal id from its env: required to post, optional and
/// ignored on history reads (any caller may read). As with `open`, this is a
/// guardrail against confused agents, NOT a security boundary — any local
/// process can speak to the pipe and claim any `from`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ChatRequest {
    pub cmd: String, // always "chat"
    #[serde(default)]
    pub project: Option<String>, // "p1"; None = focused project
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>, // "t2"; posts always carry it
    /// Delivery targets from `--to` flags (mentions spec §1). Inline leading-@
    /// mentions are NOT carried here — they ride in `text` and the server
    /// extracts them. Empty = no explicit targets; skipped on the wire so
    /// untargeted requests stay byte-identical to v1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub history: Option<usize>,
    /// Handshake back-pointer (`--re N`): the seq this post replies to. The
    /// server decides whether it actually closes a handshake (cited post must
    /// be a `Post` whose to-set includes `from`). Skipped when None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub re: Option<u64>,
    /// Bypass Working for urgent steers; omitted on ordinary v1 requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<bool>,
    /// The allowlisted tailnet peer this request arrived from. Never set by a
    /// client: [`dispatch_line`] stamps it from the connection's source
    /// address on the remote listener and clears it on the pipe, so a value
    /// on the wire is always overwritten. `Some` switches the post to the
    /// remote path (sender `peer/pN/tN`, no membership).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

/// List projects and their terminals. `project` is an explicit opt-in filter;
/// `None` means ALL projects — deliberately NOT the caller's
/// FOREMAN_PROJECT_ID or the focused project (status is an overview verb).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StatusRequest {
    pub cmd: String, // always "status"
    #[serde(default)]
    pub project: Option<String>, // "p2"; None = ALL projects (no focused fallback)
    /// `--json`: one [`StatusProjectLine`] / [`StatusTerminalLine`] object per
    /// line instead of text. Skipped when false (wire compat v1).
    #[serde(default, skip_serializing_if = "is_false")]
    pub json: bool,
    /// Leave each Project's `cwd` out: set by the Tunnel listener, whose
    /// caller is on another PC and has no use for a seat-PC path. Never on
    /// the wire, so the pipe cannot set it and its reply is unchanged.
    #[serde(skip)]
    pub no_cwd: bool,
}

/// `status --json` project line. Field names are the contract: add fields,
/// never rename them. Absent `cwd` = the project has no directory.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StatusProjectLine {
    pub project: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub placement: String,
}

/// `agent_state_untrusted`: the pane's Codex shares an app-server daemon with
/// another TUI, so hooks carry one pane's IDs for all of them.
pub const UNTRUSTED_SHARED_DAEMON: &str = "codex_shared_daemon";

/// `status --json` terminal line; it carries its `project` because a `tN` is
/// unique only within one. Absent optional fields mean "not known", never a
/// default: no `agent_state` is not `idle`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StatusTerminalLine {
    pub project: String,
    pub terminal: String,
    pub title: String,
    /// "claude" | "codex" | "grok" when the pane shows an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// "running" | "exited".
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u32>,
    /// A chat-room member.
    pub chat: bool,
    pub placement: String,
    /// Ready: the pane takes input (chat delivery waits for this).
    pub ready: bool,
    /// "working" | "needs_you" | "idle", from the agent's lifecycle hooks;
    /// absent while state is off in Settings or no hook has fired yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state: Option<String>,
    /// Why this pane's hook events cannot be trusted, in which case
    /// `agent_state` is absent: [`UNTRUSTED_SHARED_DAEMON`]. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state_untrusted: Option<String>,
    /// The Remote's name for a Remote Session; absent for a local one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// A Remote Session whose connection is down: `state` reads "exited"
    /// (its ssh did), but the pane is waiting to reconnect, not finished.
    /// Absent when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub disconnected: bool,
    /// A Remote Session holding its chat until its agent has started (a
    /// hook event, or `foreman deliver`). Absent when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub chat_held: bool,
}

/// Close terminal panes in one project. Self-close is resolved CLIENT-side:
/// bare `foreman close` puts the caller's own FOREMAN_TERMINAL_ID into
/// `terminals` (and requires FOREMAN_PROJECT_ID — a tN is only unique within
/// its project), so the server never sees an empty list. Validation is
/// all-or-nothing: any unknown/non-terminal id fails the whole request and
/// nothing closes.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CloseRequest {
    pub cmd: String, // always "close"
    #[serde(default)]
    pub project: Option<String>, // "p1"; None = focused project
    pub terminals: Vec<String>, // "tN" ids; client guarantees non-empty
}

/// Drive raw input into a terminal. `text` is written verbatim (UTF-8);
/// `keys` are named key presses encoded through `inspect::parse_keys` with
/// the session's live `TermMode`. Text first, then keys. `settle_ms` defers
/// the reply until the screen goes quiet for that long (see `wm::PendingSettle`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SendRequest {
    pub cmd: String, // always "send"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_ms: Option<u64>,
}

/// Serde skip predicate for boolean opt-in flags: omit `false` on the wire so a
/// plain snapshot request/reply stays byte-identical to v1.
fn is_false(b: &bool) -> bool {
    !*b
}

/// Open a persistent `Content::Image` window showing a PNG. `path` is always
/// an absolute, canonicalized path — resolved CLIENT-side (see
/// `parse_view_args`) so the GUI (which may have a different cwd) never
/// guesses. The GUI still decodes defensively: a path that goes stale between
/// client-side validation and the GUI opening it lands in the viewer's
/// placeholder state, never a dropped request.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ViewRequest {
    pub cmd: String, // always "view" in v1
    #[serde(default)]
    pub project: Option<String>, // "p3"; None = focused project
    pub path: String,
}

/// Read a terminal's grid as text. Default is the currently displayed viewport;
/// `tail` of Some(N) is the last N buffer lines (scrollback included). `attrs`
/// and `cursor` are opt-ins that attach structured fields to the reply.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SnapshotRequest {
    pub cmd: String, // always "snapshot"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// `--attrs`: include per-cell colors + style flags (`cells`) in the reply.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attrs: bool,
    /// `--cursor`: include cursor position + shape (`cursor`) in the reply.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor: bool,
    /// `--tail N`: last N lines of the buffer (scrollback + live screen), not
    /// the currently displayed viewport. Omitted on the wire when None so v1
    /// requests stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<usize>,
}

/// Bring a Project tab, or one terminal inside it, to the front and give it
/// keyboard focus — what a Sessions-panel click does (`surface_target`).
/// `terminal` None = focus the Project itself. Self-focus is resolved
/// CLIENT-side (bare `foreman focus` fills both from the caller's env), so
/// the server never guesses a target.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FocusRequest {
    pub cmd: String, // always "focus"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>, // "p2"; None = focused project (terminal given)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>, // "t4"; None = the project tab itself
}

/// Reconnect a disconnected Remote Session: what Enter on its disconnect bar
/// does. Local pipe only: a peer may not send it ([`REMOTE_VERBS`]) and the
/// Tunnel has no route that builds it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReconnectRequest {
    pub cmd: String, // always "reconnect"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>, // "p2"; None = focused project
    pub terminal: String, // "t4"
}

/// Deliver the chat a Remote Session is holding now: what the held cue's
/// "deliver now" does. Local pipe only, like [`ReconnectRequest`]: a peer may
/// not send it ([`REMOTE_VERBS`]) and the Tunnel has no route that builds it,
/// so a Remote agent cannot open its own hold.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DeliverRequest {
    pub cmd: String, // always "deliver"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>, // "p2"; None = focused project
    pub terminal: String, // "t4"
}

/// Kanban board verb (spec: kanban-board §wire shape). `action` selects the
/// operation; unused fields are omitted on the wire so a plain `list`
/// request stays minimal and future v1 additions don't affect old callers.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct KanbanRequest {
    pub cmd: String,    // always "kanban"
    pub action: String, // "add" | "list" | "start" | "done" | "block" | "rm" | "cut" | "uncut" | "edit" | "worktrees" | "integrate" | "dispatch"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>, // None = caller's FOREMAN_PROJECT_ID, else focused
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>, // caller's FOREMAN_TERMINAL_ID; required for start
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>, // list filter
    #[serde(default, skip_serializing_if = "is_false")]
    pub json: bool, // list output mode
    /// Version name for `cut`, `uncut`, and `list --shipped` (spec:
    /// kanban-cut §List and wire). Skipped when unset so v1 requests stay
    /// byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `list --all`: include shipped cards (bare `list` is the live board).
    #[serde(default, skip_serializing_if = "is_false")]
    pub all: bool,
    /// `worktrees --stray`: only trees no card owns. Skipped when false so
    /// v1 requests stay byte-identical.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stray: bool,
    /// `integrate --cancel`: withdraw the card's integration request
    /// instead of submitting one. Skipped when false (wire compat v1).
    #[serde(default, skip_serializing_if = "is_false")]
    pub cancel: bool,
    /// `edit --plan NAME` (spec: plan-view): an empty string clears the
    /// card's plan. Skipped when unset so v1 requests stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// `edit --wave N`: the card's position within its plan, lower first.
    /// Skipped when unset (wire compat v1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wave: Option<u32>,
    /// `cut --release`: after stamping, run the release (commit, bump,
    /// push, tag) on a thread; the reply does not wait for it. Skipped when
    /// false (wire compat v1).
    #[serde(default, skip_serializing_if = "is_false")]
    pub release: bool,
    /// `dispatch --agent NAME`: the agent to spawn (one of the board's
    /// `AGENTS`). Skipped when unset (wire compat v1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Per-dispatch CLI model override; absent preserves the CLI default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `dispatch --worktree` / `--no-worktree`; None = the app's worktree
    /// setting, same as the board chip. Skipped when unset (wire compat v1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    /// `dispatch --branch`: branch mode (card/<id> in the project checkout,
    /// no worktree). Skipped when false (wire compat v1).
    #[serde(default, skip_serializing_if = "is_false")]
    pub branch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment: Option<crate::assignments::Command>,
}

/// Parse `foreman open` args: `[--project P] [--title T] [--cwd D] [--on R] -- <command...>`.
/// `default_project` is the dispatcher's own project (from FOREMAN_PROJECT_ID).
pub fn parse_open_args(
    args: &[String],
    default_project: Option<String>,
) -> Result<OpenRequest, String> {
    let mut project = default_project;
    let (mut title, mut cwd, mut on) = (None, None, None);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                let command = args[i + 1..].to_vec();
                if command.is_empty() {
                    return Err("no command after --".into());
                }
                return Ok(OpenRequest {
                    cmd: "open".into(),
                    project,
                    cwd,
                    title,
                    command,
                    on,
                });
            }
            flag @ ("--project" | "--title" | "--cwd" | "--on") => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{flag} needs a value"))?
                    .clone();
                match flag {
                    "--project" => project = Some(v),
                    "--title" => title = Some(v),
                    "--on" => on = Some(v),
                    _ => cwd = Some(v),
                }
                i += 2;
            }
            other => return Err(format!("unknown flag: {other}")),
        }
    }
    Err("missing -- <command...>".into())
}

use interprocess::ConnectWaitMode;
use interprocess::local_socket::{ConnectOptions, GenericNamespaced, ListenerOptions, prelude::*};
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

/// One control request, the channel the GUI thread answers on, and when the
/// server queued it. The GUI must NOT execute requests older than
/// [`REPLY_TIMEOUT`]: the server has already told that client "foreman did not
/// respond", so spawning would open a terminal the dispatcher believes failed —
/// and a retrying dispatcher would then create a duplicate.
pub enum CtrlMsg {
    Open(OpenRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Chat(ChatRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Status(StatusRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Close(CloseRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Send(SendRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Snapshot(SnapshotRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Focus(FocusRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Reconnect(
        ReconnectRequest,
        mpsc::Sender<OpenReply>,
        std::time::Instant,
    ),
    Deliver(DeliverRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    View(ViewRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    Kanban(KanbanRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    /// Settings are App-owned, so `App::service_background` answers this one
    /// before the window manager sees it.
    Peers(PeersRequest, mpsc::Sender<OpenReply>, std::time::Instant),
    /// `remotes` carries nothing past its verb.
    Remotes(mpsc::Sender<OpenReply>, std::time::Instant),
}

/// Create the pipe listener, retrying briefly: after an update-restart the
/// old instance can hold the pipe a beat past its window closing, and two
/// instances launched fast race the well-known name. First success wins;
/// None = this instance did not bind that name. Its own terminals still
/// reach it through [`instance_pipe`] / `FOREMAN_PIPE`.
fn listen_retry(
    name: interprocess::local_socket::Name<'_>,
    attempts: u32,
    delay: std::time::Duration,
) -> Option<interprocess::local_socket::Listener> {
    for i in 0..attempts {
        match ListenerOptions::new().name(name.clone()).create_sync() {
            Ok(l) => return Some(l),
            Err(e) if i + 1 == attempts => {
                eprintln!(
                    "control: well-known pipe unavailable after {attempts} attempts ({e}); in-foreman CLIs still use FOREMAN_PIPE"
                );
            }
            Err(_) => std::thread::sleep(delay),
        }
    }
    None
}

/// Pipe server. Runs on a background thread for the GUI's whole lifetime; the
/// GUI drains `tx`'s receiver each frame. One JSON line in, one JSON line out,
/// per connection.
pub fn serve(pipe: &str, tx: mpsc::Sender<CtrlMsg>, ctx: eframe::egui::Context) {
    let Ok(name) = pipe.to_ns_name::<GenericNamespaced>() else {
        return;
    };
    let Some(listener) = listen_retry(name, 8, std::time::Duration::from_millis(250)) else {
        return;
    };
    // Each connection is handled on its own short-lived thread: read the request,
    // hand it to the GUI, wait for the reply, write it back. A client that
    // connects and stalls — or a slow GUI reply — then blocks only its own thread,
    // never dispatch for everyone else (the flaw the single-threaded loop had).
    // MAX_INFLIGHT bounds concurrent handlers so a flood of stalled clients can't
    // spawn threads without limit; over the cap we reject fast. interprocess' sync
    // stream exposes no clean read timeout, so a wedged handler is reclaimed only
    // when its client goes away — acceptable because the cap bounds the leak.
    const MAX_INFLIGHT: usize = 64;
    let inflight = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        if inflight.load(Ordering::Relaxed) >= MAX_INFLIGHT {
            let mut conn = BufReader::new(conn);
            let mut out = serde_json::to_string(&OpenReply::err("foreman: control server busy"))
                .expect("OpenReply is always serializable");
            out.push('\n');
            let _ = conn.get_mut().write_all(out.as_bytes());
            continue;
        }
        inflight.fetch_add(1, Ordering::Relaxed);
        let tx = tx.clone();
        let ctx = ctx.clone();
        let inflight = inflight.clone();
        std::thread::spawn(move || {
            let mut conn = BufReader::new(conn);
            let mut line = String::new();
            if conn.read_line(&mut line).is_ok() {
                let reply = dispatch_line(&line, Origin::Local, &tx, &ctx);
                let mut out =
                    serde_json::to_string(&reply).expect("OpenReply is always serializable");
                out.push('\n');
                let _ = conn.get_mut().write_all(out.as_bytes());
            }
            inflight.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// Where a request line came from: a local pipe client (same-user trust) or
/// an allowlisted tailnet peer, named by its `Settings::remote_peers` entry.
#[derive(Clone, Copy)]
enum Origin<'a> {
    Local,
    Peer(&'a str),
}

/// The only verbs a peer may send. Everything else on the Control plane
/// spawns, types into, or closes a Session — remote command execution, which
/// the remote listener does not offer.
const REMOTE_VERBS: [&str; 3] = ["chat", "status", "snapshot"];

/// Parse one request line, hand it to the GUI, and wait for its reply. Shared
/// by the pipe and the remote listener; `origin` decides which verbs are
/// allowed and whether a chat request is stamped as a peer's.
fn dispatch_line(
    line: &str,
    origin: Origin<'_>,
    tx: &mpsc::Sender<CtrlMsg>,
    ctx: &eframe::egui::Context,
) -> OpenReply {
    #[derive(serde::Deserialize)]
    struct Verb {
        cmd: String,
    }
    let now = std::time::Instant::now();
    let (rtx, rrx) = mpsc::channel();
    let msg = match serde_json::from_str::<Verb>(line) {
        Err(e) => Err(format!("bad request: {e}")),
        Ok(v) if matches!(origin, Origin::Peer(_)) && !REMOTE_VERBS.contains(&v.cmd.as_str()) => {
            Err(format!(
                "{} is not available to remote peers (only chat, status, snapshot)",
                v.cmd
            ))
        }
        Ok(v) => match v.cmd.as_str() {
            "open" => serde_json::from_str::<OpenRequest>(line)
                .map(|r| CtrlMsg::Open(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "chat" => serde_json::from_str::<ChatRequest>(line)
                .map_err(|e| format!("bad request: {e}"))
                .and_then(|mut r| {
                    stamp_peer(&mut r, origin)?;
                    Ok(CtrlMsg::Chat(r, rtx, now))
                }),
            "status" => serde_json::from_str::<StatusRequest>(line)
                .map(|r| CtrlMsg::Status(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "close" => serde_json::from_str::<CloseRequest>(line)
                .map(|r| CtrlMsg::Close(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "send" => serde_json::from_str::<SendRequest>(line)
                .map(|r| CtrlMsg::Send(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "snapshot" => serde_json::from_str::<SnapshotRequest>(line)
                .map(|mut r| {
                    // The GUI thread builds the reply. Same-user pipe callers
                    // may ask for the whole scrollback; a peer may not.
                    if matches!(origin, Origin::Peer(_)) {
                        let cap = if r.attrs { 200 } else { MAX_REMOTE_TAIL };
                        r.tail = r.tail.map(|n| n.min(cap));
                    }
                    CtrlMsg::Snapshot(r, rtx, now)
                })
                .map_err(|e| format!("bad request: {e}")),
            "focus" => serde_json::from_str::<FocusRequest>(line)
                .map(|r| CtrlMsg::Focus(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "reconnect" => serde_json::from_str::<ReconnectRequest>(line)
                .map(|r| CtrlMsg::Reconnect(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "deliver" => serde_json::from_str::<DeliverRequest>(line)
                .map(|r| CtrlMsg::Deliver(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "view" => serde_json::from_str::<ViewRequest>(line)
                .map(|r| CtrlMsg::View(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "kanban" => serde_json::from_str::<KanbanRequest>(line)
                .map(|r| CtrlMsg::Kanban(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "peers" => serde_json::from_str::<PeersRequest>(line)
                .map(|r| CtrlMsg::Peers(r, rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            "remotes" => serde_json::from_str::<RemotesRequest>(line)
                .map(|_| CtrlMsg::Remotes(rtx, now))
                .map_err(|e| format!("bad request: {e}")),
            other => Err(format!("unknown cmd: {other}")),
        },
    };
    match msg {
        Err(e) => OpenReply::err(e),
        Ok(m) => {
            if tx.send(m).is_err() {
                OpenReply::err("foreman is not accepting requests")
            } else {
                // Wake the (possibly idle) render loop so it drains this
                // message and replies now, not on the idle repaint tick.
                ctx.request_repaint();
                rrx.recv_timeout(REPLY_TIMEOUT)
                    .unwrap_or_else(|_| OpenReply::err("foreman did not respond"))
            }
        }
    }
}

/// Make `req.peer` trustworthy: cleared for pipe clients, set to the
/// authenticated label for a peer (whose post must also name a well-formed
/// sender, since that string is shown to agents as the reply address).
fn stamp_peer(req: &mut ChatRequest, origin: Origin<'_>) -> Result<(), String> {
    let Origin::Peer(label) = origin else {
        req.peer = None;
        return Ok(());
    };
    if req.text.is_some() {
        let from = req
            .from
            .as_deref()
            .ok_or("posting requires a sender (use --host from inside a foreman terminal)")?;
        if !valid_remote_from(from) {
            return Err(format!("bad remote sender: {from} (expected pN/tN)"));
        }
    }
    if req.re.is_some() {
        return Err("--re does not work across PCs".into());
    }
    req.peer = Some(label.to_string());
    Ok(())
}

/// `pN/tN` only. A bare `tN` (a desktop-level Session, no Project) is refused:
/// the receiver could not form the `--host H --project P --to T` reply.
fn valid_remote_from(s: &str) -> bool {
    let id = |s: &str, prefix: char| {
        s.strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()))
    };
    s.split_once('/')
        .is_some_and(|(p, t)| id(p, 'p') && id(t, 't'))
}

/// TCP port of the remote listener. A constant, not a setting: both PCs must
/// agree on it and nothing else on a tailnet address competes for it.
pub const REMOTE_PORT: u16 = 47626;

/// Request-line cap for peers. The pipe trusts its same-user clients with an
/// unbounded `read_line`; a network client gets a bound.
const MAX_REMOTE_LINE: u64 = 64 * 1024;

/// Read/write deadline on a peer connection, so a stalled peer costs one
/// handler thread for seconds, not forever.
const REMOTE_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Client-side wait for a peer's reply; must outlast the peer's own
/// [`REPLY_TIMEOUT`] so its "foreman did not respond" arrives as a reply.
const REMOTE_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

const MAX_REMOTE_INFLIGHT: usize = 16;

/// Most buffer lines a peer's `snapshot --tail` returns (200 with `--attrs`).
const MAX_REMOTE_TAIL: usize = 2000;

/// How often the remote listener re-reads its setting and the tailnet address.
const REMOTE_RECHECK: std::time::Duration = std::time::Duration::from_secs(3);

/// Tailscale hands out addresses from the CGNAT block 100.64.0.0/10.
pub fn is_tailnet(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && o[1] & 0xC0 == 64
}

/// This PC's Tailscale IPv4 address, or None when Tailscale is down. Asks the
/// OS which source address it would use to reach Tailscale's resolver — a UDP
/// `connect` only consults the routing table and sends nothing.
pub fn tailscale_ip() -> Option<std::net::Ipv4Addr> {
    use std::net::{IpAddr, Ipv4Addr, UdpSocket};
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(100, 100, 100, 100), 53)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if is_tailnet(ip) => Some(ip),
        _ => None,
    }
}

/// The `remote_peers` entry that `addr` matches: an entry is an IP literal or
/// a name that resolves to it. The entry doubles as the peer's label in chat,
/// so the name an agent sees is one `--host` can dial back.
fn peer_label(
    addr: std::net::IpAddr,
    peers: &[String],
    resolve: impl Fn(&str) -> Vec<std::net::IpAddr>,
) -> Option<String> {
    peers
        .iter()
        .find(|p| match p.parse::<std::net::IpAddr>() {
            Ok(ip) => ip == addr,
            Err(_) => resolve(p).contains(&addr),
        })
        .cloned()
}

fn resolve_host(name: &str) -> Vec<std::net::IpAddr> {
    use std::net::ToSocketAddrs;
    (name, 0)
        .to_socket_addrs()
        .map(|addrs| addrs.map(|a| a.ip()).collect())
        .unwrap_or_default()
}

/// Remote listener: chat, status and snapshot for allowlisted tailnet peers.
/// Runs for the GUI's lifetime but only holds a socket while
/// `Settings::remote_listen` is on AND Tailscale is up — it binds the tailnet
/// address alone, never a LAN or wildcard address, and drops the socket when
/// either stops being true.
pub fn serve_remote(tx: mpsc::Sender<CtrlMsg>, ctx: eframe::egui::Context) {
    let inflight = Arc::new(AtomicUsize::new(0));
    loop {
        std::thread::sleep(REMOTE_RECHECK);
        if !crate::config::live(&ctx).remote_listen {
            continue;
        }
        let Some(ip) = tailscale_ip() else { continue };
        let Ok(listener) = std::net::TcpListener::bind((ip, REMOTE_PORT)) else {
            continue;
        };
        if listener.set_nonblocking(true).is_err() {
            continue;
        }
        let mut checked = std::time::Instant::now();
        loop {
            // First in the loop, so no path below (a flood over the cap
            // included) can keep the socket open after the setting goes off.
            if checked.elapsed() >= REMOTE_RECHECK {
                checked = std::time::Instant::now();
                if !crate::config::live(&ctx).remote_listen || tailscale_ip() != Some(ip) {
                    break;
                }
            }
            match listener.accept() {
                Ok((conn, addr)) => {
                    if inflight.load(Ordering::Relaxed) >= MAX_REMOTE_INFLIGHT {
                        // Over the cap: no thread, no reply, and no hot loop.
                        drop(conn);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                    inflight.fetch_add(1, Ordering::Relaxed);
                    let (tx, ctx, inflight) = (tx.clone(), ctx.clone(), inflight.clone());
                    std::thread::spawn(move || {
                        let peers = crate::config::live(&ctx).remote_peers.clone();
                        handle_remote_conn(conn, addr.ip(), &peers, &tx, &ctx);
                        inflight.fetch_sub(1, Ordering::Relaxed);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                Err(_) => break,
            }
        }
    }
}

/// Read from `conn` until `stop` says the buffer is complete, the peer hangs
/// up, or `deadline` passes. The deadline covers the whole exchange: a socket
/// read timeout alone restarts on every byte, so a peer dripping one byte at
/// a time would hold its handler thread indefinitely.
fn read_until(
    conn: &std::net::TcpStream,
    deadline: std::time::Instant,
    mut stop: impl FnMut(&[u8]) -> bool,
) -> Vec<u8> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !stop(&buf) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || conn.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match (&*conn).read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    buf
}

/// `foreman peers [add|rm <peer>]`: read or edit this PC's `remote_peers`
/// allowlist on the running instance. A hand edit of `settings.json` cannot
/// do this while foreman runs — settings load once and the next save
/// overwrites the file. Local pipe only; never in [`REMOTE_VERBS`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PeersRequest {
    pub cmd: String, // always "peers"
    /// "add" | "rm"; None lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

/// Parse `foreman peers`, `foreman peers add <peer>`, `foreman peers rm <peer>`.
pub fn parse_peers_args(args: &[String]) -> Result<PeersRequest, String> {
    let (action, peer) = match args {
        [] => (None, None),
        [a, p] if a == "add" || a == "rm" => (Some(a.clone()), Some(p.clone())),
        _ => return Err("usage: foreman peers [add <peer> | rm <peer>]".into()),
    };
    Ok(PeersRequest {
        cmd: "peers".into(),
        action,
        peer,
    })
}

/// `foreman remotes`: list the Remotes `open --on` can name. Local pipe
/// only; never in [`REMOTE_VERBS`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RemotesRequest {
    pub cmd: String, // always "remotes"
}

/// One line per Remote: name and target, or a hint when there are none.
pub fn remotes_lines(remotes: &[crate::remote::Remote]) -> Vec<String> {
    if remotes.is_empty() {
        return vec!["no remotes (add them under remotes in settings.json)".into()];
    }
    remotes
        .iter()
        .map(|r| format!("{}  {}", r.name, r.target))
        .collect()
}

/// Apply a [`PeersRequest`] to the settings. `Ok(true)` = changed, so the
/// caller saves. Adding a peer also turns `remote_listen` on: an allowlist
/// entry with the listener off does nothing, and the reply says which it is.
pub fn apply_peers(s: &mut crate::config::Settings, req: &PeersRequest) -> Result<bool, String> {
    let Some(action) = req.action.as_deref() else {
        return Ok(false);
    };
    let peer = req.peer.as_deref().unwrap_or_default().trim();
    if !crate::config::valid_peer(peer) {
        return Err(format!(
            "bad peer: {peer:?} (a Tailscale name or 100.x address: letters, digits, '.', '-')"
        ));
    }
    let listed = s.remote_peers.iter().any(|p| p == peer);
    match action {
        "add" if listed && s.remote_listen => Ok(false),
        "add" => {
            if !listed {
                if s.remote_peers.len() >= crate::config::MAX_PEERS {
                    return Err(format!("already {} peers", crate::config::MAX_PEERS));
                }
                s.remote_peers.push(peer.to_string());
            }
            s.remote_listen = true;
            Ok(true)
        }
        "rm" if listed => {
            s.remote_peers.retain(|p| p != peer);
            Ok(true)
        }
        "rm" => Err(format!("{peer} is not a peer")),
        other => Err(format!("unknown peers action: {other}")),
    }
}

/// The `foreman peers` reply: this PC's address (what the OTHER PC adds),
/// whether it is listening, and who it accepts.
pub fn peers_lines(s: &crate::config::Settings, ip: Option<std::net::Ipv4Addr>) -> Vec<String> {
    let me = match (ip, s.remote_listen) {
        (None, _) => "this pc: Tailscale is down (no tailnet address)".to_string(),
        (Some(ip), true) => format!("this pc: {ip} port {REMOTE_PORT}, listening"),
        (Some(ip), false) => format!("this pc: {ip} port {REMOTE_PORT}, NOT listening"),
    };
    let peers = if s.remote_peers.is_empty() {
        "accepts: nobody".to_string()
    } else {
        format!("accepts: {}", s.remote_peers.join(", "))
    };
    vec![me, peers]
}

/// One peer connection: allowlist check first, then one capped,
/// deadline-bounded request line through [`dispatch_line`].
fn handle_remote_conn(
    conn: std::net::TcpStream,
    addr: std::net::IpAddr,
    peers: &[String],
    tx: &mpsc::Sender<CtrlMsg>,
    ctx: &eframe::egui::Context,
) {
    let deadline = std::time::Instant::now() + REMOTE_IO_TIMEOUT;
    // An accepted socket inherits the listener's non-blocking mode on Windows.
    if conn.set_nonblocking(false).is_err()
        || conn.set_write_timeout(Some(REMOTE_IO_TIMEOUT)).is_err()
    {
        return;
    }
    let reply = match peer_label(addr, peers, resolve_host) {
        None => OpenReply::err(format!(
            "foreman: {addr} is not in this PC's remote_peers setting"
        )),
        Some(label) => {
            let buf = read_until(&conn, deadline, |b| {
                b.contains(&b'\n') || b.len() as u64 >= MAX_REMOTE_LINE
            });
            let line = buf
                .iter()
                .position(|&b| b == b'\n')
                .filter(|&end| end as u64 <= MAX_REMOTE_LINE)
                .and_then(|end| std::str::from_utf8(&buf[..end]).ok());
            match line {
                Some(line) => dispatch_line(line, Origin::Peer(&label), tx, ctx),
                None if buf.is_empty() => return,
                None => OpenReply::err("bad request: no complete line within 64 KiB and 5s"),
            }
        }
    };
    let mut out = serde_json::to_string(&reply).expect("OpenReply is always serializable");
    out.push('\n');
    let _ = (&conn).write_all(out.as_bytes());
    // Closing with request bytes still unread (refused peer, oversized line)
    // resets the connection on Windows and the client loses the reply it was
    // just sent. Send FIN, then swallow a bounded remainder until it hangs up.
    let _ = conn.shutdown(std::net::Shutdown::Write);
    let linger = std::time::Instant::now() + std::time::Duration::from_secs(1);
    read_until(&conn, linger, |b| b.len() >= 1 << 20);
}

/// Client side of [`serve_remote`]: one request to the foreman on `host`.
pub fn request_remote(
    host: &str,
    port: u16,
    req: &impl serde::Serialize,
) -> std::io::Result<OpenReply> {
    use std::net::ToSocketAddrs;
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "host did not resolve");
    for addr in (host, port).to_socket_addrs()? {
        let conn = match std::net::TcpStream::connect_timeout(&addr, REMOTE_IO_TIMEOUT) {
            Ok(c) => c,
            Err(e) => {
                last = e;
                continue;
            }
        };
        conn.set_read_timeout(Some(REMOTE_REPLY_TIMEOUT))?;
        conn.set_write_timeout(Some(REMOTE_IO_TIMEOUT))?;
        let mut line = serde_json::to_string(req).map_err(std::io::Error::other)?;
        line.push('\n');
        (&conn).write_all(line.as_bytes())?;
        // From here the request is on the wire. A failure is no longer "could
        // not reach": the peer may have acted, and a blind retry would
        // duplicate a post.
        let mut reply = String::new();
        let read = BufReader::new(&conn).read_line(&mut reply);
        return Ok(match (read, serde_json::from_str(&reply)) {
            (Ok(_), Ok(reply)) => reply,
            _ => OpenReply::err(format!(
                "sent to {host}, but no usable reply came back - it may have been delivered; check there (chat --history / status) before retrying"
            )),
        });
    }
    Err(last)
}

/// Split a leading `--host <peer>` off a verb's arguments. It must come
/// first: `chat` treats everything after its first positional word as the
/// message, so a `--host` found anywhere else could be message text.
fn take_host(args: &[String]) -> Result<(Option<&str>, &[String]), String> {
    if args.first().map(String::as_str) != Some("--host") {
        return Ok((None, args));
    }
    let host = args
        .get(1)
        .filter(|h| !h.is_empty() && !h.starts_with('-'))
        .ok_or("--host needs a peer name or address")?;
    Ok((Some(host), &args[2..]))
}

/// Send to this instance's pipe, or to the foreman on `host`. An unreachable
/// peer becomes an error reply so it reads as a peer problem, not as "is
/// foreman running?".
fn send_to(host: Option<&str>, req: &impl serde::Serialize) -> std::io::Result<OpenReply> {
    let Some(host) = host else {
        return request(&client_pipe(), req);
    };
    Ok(request_remote(host, REMOTE_PORT, req).unwrap_or_else(|e| {
        OpenReply::err(format!(
            "cannot reach foreman on {host}:{REMOTE_PORT} ({e}) - is Tailscale up, remote_listen on there, and this PC in its remote_peers?"
        ))
    }))
}

/// `foreman chat --host H ...`: nothing defaults from this PC's env — a local
/// `pN` means a different Project over there — and the sender becomes
/// `pN/tN` so the receiver can address a reply.
fn parse_remote_chat_args(
    args: &[String],
    local_project: Option<String>,
    self_terminal: Option<String>,
) -> Result<ChatRequest, String> {
    let mut req = parse_chat_args(args, None, self_terminal)?;
    if req.project.is_none() {
        return Err(
            "--host needs --project, the other PC's project id (list them: foreman status --host H)"
                .into(),
        );
    }
    if req.re.is_some() {
        return Err("--re does not work across PCs".into());
    }
    req.from = match (req.text.is_some(), local_project, req.from.take()) {
        (false, _, _) => None,
        (true, Some(p), Some(t)) => Some(format!("{p}/{t}")),
        (true, _, _) => {
            return Err(
                "posting to another PC needs FOREMAN_PROJECT_ID (run it from a terminal inside a project, so the other side can reply)"
                    .into(),
            );
        }
    };
    Ok(req)
}

/// Client side: send one request, wait for the one-line reply.
///
/// Connecting waits (deadline-bounded) while the serial server is busy with
/// another client; a pipe that doesn't exist at all still fails immediately.
pub fn request(pipe: &str, req: &impl serde::Serialize) -> std::io::Result<OpenReply> {
    let name = pipe.to_ns_name::<GenericNamespaced>()?;
    let conn = ConnectOptions::new()
        .name(name)
        .wait_mode(ConnectWaitMode::Timeout(CONNECT_TIMEOUT))
        .connect_sync()?;
    let mut conn = BufReader::new(conn);
    let mut line = serde_json::to_string(req).map_err(std::io::Error::other)?;
    line.push('\n');
    conn.get_mut().write_all(line.as_bytes())?;
    let mut reply = String::new();
    conn.read_line(&mut reply)?;
    serde_json::from_str(&reply).map_err(std::io::Error::other)
}

/// Parse `foreman chat` args: `[--project P] [--history [N]] [--] <message...>`.
/// Flags come first; the first positional word (or an explicit `--`) ends flag
/// parsing and the remainder is the message verbatim — so flag-like text inside
/// the message body is never reinterpreted. A message post and `--history`
/// (default [`DEFAULT_HISTORY`]) are mutually exclusive. `default_project` /
/// `self_terminal` come from the caller's FOREMAN_* env; a caller outside a
/// foreman terminal cannot use chat.
pub fn parse_chat_args(
    args: &[String],
    default_project: Option<String>,
    self_terminal: Option<String>,
) -> Result<ChatRequest, String> {
    let mut project = default_project;
    let mut history: Option<usize> = None;
    let mut to: Vec<String> = Vec::new();
    let mut re: Option<u64> = None;
    let mut now = None;
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--history" => {
                // optional count: `--history 5` or bare `--history`
                match args.get(i + 1).and_then(|v| v.parse::<usize>().ok()) {
                    Some(n) => {
                        history = Some(n);
                        i += 2;
                    }
                    None => {
                        history = Some(DEFAULT_HISTORY);
                        i += 1;
                    }
                }
            }
            "--to" => {
                let v = args.get(i + 1).ok_or("--to needs a value (tN or you)")?;
                let id = v.strip_prefix('@').unwrap_or(v);
                if !crate::chat::valid_chat_target(id) {
                    return Err(format!("bad --to target: {v} (expected tN or you)"));
                }
                to.push(id.to_string());
                i += 2;
            }
            "--now" => {
                now = Some(true);
                i += 1;
            }
            "--re" => {
                let v = args.get(i + 1).ok_or("--re needs a seq number")?;
                re = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("--re needs a seq number, got: {v}"))?,
                );
                i += 2;
            }
            "--" => {
                // explicit end of flags: everything after is the message verbatim
                words.extend_from_slice(&args[i + 1..]);
                break;
            }
            other if other.starts_with("--") => {
                return Err(format!(
                    "unknown flag: {other} (use -- to post a message starting with --)"
                ));
            }
            _ => {
                // first positional ends flag parsing: the rest is the message verbatim
                words.extend_from_slice(&args[i..]);
                break;
            }
        }
    }
    match (words.is_empty(), history) {
        (false, None) => {
            // posting needs a sender identity; reading history does not
            let from = Some(
                self_terminal.ok_or("not inside a foreman terminal (FOREMAN_TERMINAL_ID unset)")?,
            );
            let text = words.join(" ");
            Ok(ChatRequest {
                cmd: "chat".into(),
                project,
                from,
                to,
                text: Some(text),
                history: None,
                re,
                now,
                peer: None,
            })
        }
        (true, Some(n)) => {
            if !to.is_empty() {
                return Err("--to and --history are mutually exclusive".into());
            }
            if now.is_some() {
                return Err("--now is post-only, not valid with --history".into());
            }
            if re.is_some() {
                return Err("--re is post-only, not valid with --history".into());
            }
            Ok(ChatRequest {
                cmd: "chat".into(),
                project,
                // include the sender when available, omit otherwise — history
                // works for any caller (FOREMAN_TERMINAL_ID not required)
                from: self_terminal,
                to: Vec::new(),
                text: None,
                history: Some(n),
                re: None,
                now: None,
                peer: None,
            })
        }
        (true, None) => Err("nothing to do: give a message or --history".into()),
        (false, Some(_)) => Err("--history and a message are mutually exclusive".into()),
    }
}

/// Parse `foreman status` args: `[--project P] [--json]`. No env default —
/// bare `status` deliberately lists ALL projects (see [`StatusRequest`]).
pub fn parse_status_args(args: &[String]) -> Result<StatusRequest, String> {
    let mut project = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    Ok(StatusRequest {
        cmd: "status".into(),
        project,
        json,
        no_cwd: false,
    })
}

/// Parse `foreman close` args: `[tN ...] [--project P]`. No ids = self-close
/// (see [`CloseRequest`]): requires BOTH env vars and refuses an explicit
/// `--project` (a bare close must mean "my own pane", never a guess into
/// another project).
pub fn parse_close_args(
    args: &[String],
    default_project: Option<String>,
    self_terminal: Option<String>,
) -> Result<CloseRequest, String> {
    let mut project = None;
    let mut explicit_project = false;
    let mut terminals: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                explicit_project = true;
                i += 2;
            }
            t if t
                .strip_prefix('t')
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())) =>
            {
                terminals.push(t.to_string());
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => return Err(format!("bad terminal id: {other} (expected tN)")),
        }
    }
    if terminals.is_empty() {
        // self-close: the caller's own identity, never a cross-project guess
        if explicit_project {
            return Err(
                "--project needs explicit terminal ids; bare close closes your own terminal".into(),
            );
        }
        let me =
            self_terminal.ok_or("not inside a foreman terminal (FOREMAN_TERMINAL_ID unset)")?;
        let proj = default_project.ok_or(
            "cannot resolve your own pane without FOREMAN_PROJECT_ID (terminal ids are only unique within a project)",
        )?;
        return Ok(CloseRequest {
            cmd: "close".into(),
            project: Some(proj),
            terminals: vec![me],
        });
    }
    Ok(CloseRequest {
        cmd: "close".into(),
        project: if explicit_project {
            project
        } else {
            default_project
        },
        terminals,
    })
}

/// Parse `foreman send` args: `[--project P] [--terminal T] [--text TXT]
/// [--keys "K K …"]... [--settle-ms N]`. `--keys` splits its value on
/// whitespace; repeatable `--keys` appends. When `--terminal` is absent,
/// fills from `self_terminal` (FOREMAN_TERMINAL_ID) and requires
/// `self_project` (FOREMAN_PROJECT_ID) — same self-target rule as `close`;
/// an explicit `--project` then errors (terminal ids are only unique within
/// a project, so it would be a cross-project guess).
/// Requires at least one of `--text` or `--keys`.
/// `settle_ms` defers the reply until the screen quiets; see `wm::advance_settles`.
pub fn parse_send_args(
    args: &[String],
    default_project: Option<String>,
    self_terminal: Option<String>,
    self_project: Option<String>,
) -> Result<SendRequest, String> {
    let mut project = default_project;
    let mut explicit_project = false;
    let mut terminal: Option<String> = None;
    let mut text: Option<String> = None;
    let mut keys: Vec<String> = Vec::new();
    let mut settle_ms: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                explicit_project = true;
                i += 2;
            }
            "--terminal" => {
                terminal = Some(args.get(i + 1).ok_or("--terminal needs a value")?.clone());
                i += 2;
            }
            "--text" => {
                text = Some(args.get(i + 1).ok_or("--text needs a value")?.clone());
                i += 2;
            }
            "--keys" => {
                let v = args.get(i + 1).ok_or("--keys needs a value")?;
                keys.extend(v.split_whitespace().map(str::to_string));
                i += 2;
            }
            "--settle-ms" => {
                let v = args.get(i + 1).ok_or("--settle-ms needs a value")?;
                settle_ms = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("--settle-ms needs a number, got: {v}"))?,
                );
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    if terminal.is_none() {
        // self-target: the caller's own identity, never a cross-project guess
        if explicit_project {
            return Err(
                "--project needs an explicit --terminal; bare send targets your own pane".into(),
            );
        }
        let me =
            self_terminal.ok_or("not inside a foreman terminal (FOREMAN_TERMINAL_ID unset)")?;
        let proj = self_project.ok_or(
            "cannot resolve your own pane without FOREMAN_PROJECT_ID (terminal ids are only unique within a project)",
        )?;
        terminal = Some(me);
        project = Some(proj);
    }
    if text.is_none() && keys.is_empty() {
        return Err("nothing to send: give --text and/or --keys".into());
    }
    Ok(SendRequest {
        cmd: "send".into(),
        project,
        terminal,
        text,
        keys,
        settle_ms,
    })
}

/// Parse `foreman snapshot` args: `[--project P] [--terminal T] [--attrs]
/// [--cursor] [--tail N]`. When `--terminal` is absent, fills from `self_terminal`
/// (FOREMAN_TERMINAL_ID) and requires FOREMAN_PROJECT_ID (`default_project`);
/// an explicit `--project` then errors (terminal ids are only unique within
/// a project, so it would be a cross-project guess).
/// `--attrs`/`--cursor` are valueless boolean opt-ins. `--tail N` is the last
/// N lines of the buffer (scrollback included), not the displayed viewport.
pub fn parse_snapshot_args(
    args: &[String],
    default_project: Option<String>,
    self_terminal: Option<String>,
) -> Result<SnapshotRequest, String> {
    let mut project = default_project;
    let mut explicit_project = false;
    let mut terminal: Option<String> = None;
    let mut attrs = false;
    let mut cursor = false;
    let mut tail: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                explicit_project = true;
                i += 2;
            }
            "--terminal" => {
                terminal = Some(args.get(i + 1).ok_or("--terminal needs a value")?.clone());
                i += 2;
            }
            "--attrs" => {
                attrs = true;
                i += 1;
            }
            "--cursor" => {
                cursor = true;
                i += 1;
            }
            "--tail" => {
                let raw = args.get(i + 1).ok_or("--tail needs a positive integer")?;
                let n: usize = raw
                    .parse()
                    .map_err(|_| "--tail needs a positive integer".to_string())?;
                if n == 0 {
                    return Err("--tail needs a positive integer".into());
                }
                tail = Some(n);
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    // An explicit --project with no --terminal is never a self-target: terminal
    // ids are only unique within a project, so filling the terminal from the
    // caller's env would silently cross into another project's pane.
    if terminal.is_none() && explicit_project {
        return Err(
            "--project needs an explicit --terminal; bare snapshot reads your own pane".into(),
        );
    }
    // Self-target only when we actually have a FOREMAN_TERMINAL_ID; otherwise fall
    // through to the clear "--terminal is required" error.
    if terminal.is_none() && self_terminal.is_some() {
        let proj = project.ok_or(
            "cannot resolve your own pane without FOREMAN_PROJECT_ID (terminal ids are only unique within a project)",
        )?;
        terminal = self_terminal;
        project = Some(proj);
    }
    let terminal = terminal.ok_or(
        "--terminal is required (or run inside a foreman terminal to target your own pane)",
    )?;
    Ok(SnapshotRequest {
        cmd: "snapshot".into(),
        project,
        terminal: Some(terminal),
        attrs,
        cursor,
        tail,
    })
}

/// Parse `foreman focus` args: `[--project P] [--terminal T]`. `--terminal`
/// focuses that terminal in P (default: FOREMAN_PROJECT_ID, else the server's
/// focused project). `--project` alone focuses the Project tab itself. With
/// neither, focus the caller's own pane: requires BOTH env vars, same
/// self-target rule as `send` (a tN is only unique within its project).
pub fn parse_focus_args(
    args: &[String],
    default_project: Option<String>,
    self_terminal: Option<String>,
) -> Result<FocusRequest, String> {
    let mut project = None;
    let mut terminal = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--terminal" => {
                terminal = Some(args.get(i + 1).ok_or("--terminal needs a value")?.clone());
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    if terminal.is_none() && project.is_none() {
        // self-focus: the caller's own identity, never a cross-project guess
        let me = self_terminal.ok_or(
            "nothing to focus: pass --terminal T and/or --project P (or run inside a foreman terminal to focus your own pane)",
        )?;
        let proj = default_project.ok_or(
            "cannot resolve your own pane without FOREMAN_PROJECT_ID (terminal ids are only unique within a project)",
        )?;
        return Ok(FocusRequest {
            cmd: "focus".into(),
            project: Some(proj),
            terminal: Some(me),
        });
    }
    if terminal.is_some() && project.is_none() {
        project = default_project;
    }
    Ok(FocusRequest {
        cmd: "focus".into(),
        project,
        terminal,
    })
}

/// The `<terminal> [--project P]` arguments `reconnect` and `deliver` share:
/// `(project, terminal)`. `verb` names the command in its own errors.
fn parse_terminal_target(
    verb: &str,
    args: &[String],
    default_project: Option<String>,
) -> Result<(Option<String>, String), String> {
    let mut project = None;
    let mut terminal = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            other if other.starts_with('-') => return Err(format!("unknown flag: {other}")),
            other if terminal.is_none() => {
                terminal = Some(other.to_string());
                i += 1;
            }
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    let terminal = terminal.ok_or_else(|| format!("{verb} needs a terminal: foreman {verb} tN"))?;
    Ok((project.or(default_project), terminal))
}

/// Parse `foreman reconnect` args: `<terminal> [--project P]`. The project
/// defaults to FOREMAN_PROJECT_ID, else the server's focused project. There
/// is no self-target: a disconnected pane runs nothing that could ask.
pub fn parse_reconnect_args(
    args: &[String],
    default_project: Option<String>,
) -> Result<ReconnectRequest, String> {
    let (project, terminal) = parse_terminal_target("reconnect", args, default_project)?;
    Ok(ReconnectRequest {
        cmd: "reconnect".into(),
        project,
        terminal,
    })
}

/// Parse `foreman deliver` args: `<terminal> [--project P]`, as
/// [`parse_reconnect_args`].
pub fn parse_deliver_args(
    args: &[String],
    default_project: Option<String>,
) -> Result<DeliverRequest, String> {
    let (project, terminal) = parse_terminal_target("deliver", args, default_project)?;
    Ok(DeliverRequest {
        cmd: "deliver".into(),
        project,
        terminal,
    })
}

/// Parse `foreman view` args: `[--project P] <path.png>`. Resolves the path to
/// an absolute, canonicalized form CLIENT-side (the GUI may run with a
/// different cwd) and strips Windows' `\\?\` verbatim prefix so the stored/
/// displayed path stays a normal one. Cheap validation happens here too — a
/// nonexistent file or non-`.png` extension exits 2 before touching the pipe;
/// the GUI still degrades gracefully on any later decode failure regardless.
pub fn parse_view_args(
    args: &[String],
    default_project: Option<String>,
) -> Result<ViewRequest, String> {
    let mut project = default_project;
    let mut path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                if path.is_some() {
                    return Err(format!("unexpected argument: {other}"));
                }
                path = Some(other.to_string());
                i += 1;
            }
        }
    }
    let raw = path.ok_or("missing <path.png>")?;
    let is_png = std::path::Path::new(&raw)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !is_png {
        return Err(format!("not a .png file: {raw}"));
    }
    let abs = std::fs::canonicalize(&raw).map_err(|e| format!("cannot find {raw}: {e}"))?;
    let display = abs.display().to_string();
    let display = display
        .strip_prefix(r"\\?\")
        .map(str::to_string)
        .unwrap_or(display);
    Ok(ViewRequest {
        cmd: "view".into(),
        project,
        path: display,
    })
}

/// Result of parsing `foreman kanban <action> ...`. `wait` never becomes a
/// wire request — it drives a client-side poll loop (see `kanban_wait`)
/// against repeated `list` requests, so the server never blocks a connection
/// open (the pipe server is serial; a held connection would wedge dispatch
/// for every other agent).
#[derive(Debug)]
pub enum KanbanAction {
    Request(KanbanRequest),
    AssignmentWait {
        request: KanbanRequest,
        timeout: u64,
    },
    Wait {
        project: Option<String>,
        target: crate::kanban::WaitTarget,
        timeout: Option<u64>,
    },
}

/// Parse `foreman kanban <action> ...` per the spec's closed verb table.
/// Every action accepts `--project P`, overriding `default_project`
/// (FOREMAN_PROJECT_ID).
pub fn parse_kanban_args(
    args: &[String],
    default_project: Option<String>,
    self_terminal: Option<String>,
) -> Result<KanbanAction, String> {
    let action = args.first().ok_or("missing kanban action")?.clone();
    let rest = &args[1..];
    match action.as_str() {
        "assignment" => parse_assignment(rest, default_project, self_terminal),
        "add" => parse_kanban_add(rest, default_project),
        "list" => parse_kanban_list(rest, default_project),
        "start" => parse_kanban_start(rest, default_project, self_terminal),
        "done" => parse_kanban_simple(rest, default_project, "done"),
        "rm" => parse_kanban_simple(rest, default_project, "rm"),
        "edit" => parse_kanban_edit(rest, default_project),
        "block" => parse_kanban_block(rest, default_project),
        "wait" => parse_kanban_wait(rest, default_project),
        "cut" => parse_kanban_named(rest, default_project, "cut"),
        "uncut" => parse_kanban_named(rest, default_project, "uncut"),
        "worktrees" => parse_kanban_worktrees(rest, default_project),
        "integrate" => parse_kanban_integrate(rest, default_project),
        "dispatch" => parse_kanban_dispatch(rest, default_project),
        other => Err(format!("unknown kanban action: {other}")),
    }
}

fn parse_assignment(
    args: &[String],
    project: Option<String>,
    from: Option<String>,
) -> Result<KanbanAction, String> {
    let operation = args
        .first()
        .ok_or("assignment requires begin, continue, resume, checkpoint, pause, or release")?
        .clone();
    if !matches!(
        operation.as_str(),
        "begin" | "continue" | "resume" | "checkpoint" | "pause" | "release" | "status" | "wait"
    ) {
        return Err("unknown assignment operation".into());
    }
    let waiting = operation == "wait";
    let mut command = crate::assignments::Command {
        operation,
        caller_pid: std::process::id(),
        ..Default::default()
    };
    if waiting {
        command.operation = "status".into();
    }
    let mut timeout = 30u64;
    let mut project = project;
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag == "--submit" {
            command.submit = true;
            i += 1;
            continue;
        }
        if flag == "--recover" {
            command.recover = true;
            i += 1;
            continue;
        }
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("{flag} needs a value"))?;
        match flag {
            "--id" => command.id = value.clone(),
            "--request-id" => command.request_id = value.clone(),
            "--provider" => command.provider = value.clone(),
            "--session" => command.session = value.clone(),
            "--generation" => {
                command.generation = Some(value.parse().map_err(|_| "invalid generation")?)
            }
            "--revision" => command.revision = Some(value.parse().map_err(|_| "invalid revision")?),
            "--cards" => command.cards = value.split(',').map(str::to_string).collect(),
            "--plan" => command.plan = Some(value.clone()),
            "--target" => command.target = value.clone(),
            "--note" => command.note = value.clone(),
            "--project" => project = Some(value.clone()),
            "--timeout" if waiting => timeout = value.parse().map_err(|_| "invalid timeout")?,
            other => return Err(format!("unknown assignment option: {other}")),
        }
        i += 2;
    }
    if command.session.is_empty() && command.provider == "codex" {
        command.session = std::env::var("CODEX_THREAD_ID").unwrap_or_default();
    }
    if command.session.is_empty() && command.provider == "claude" {
        command.session = std::env::var("CLAUDE_CODE_SESSION_ID").unwrap_or_default();
    }
    command.validate()?;
    if project.is_none() || from.is_none() {
        return Err("assignments require an explicit Foreman project and terminal identity".into());
    }
    if timeout > 1800 {
        return Err("assignment wait timeout must be at most 1800 seconds".into());
    }
    let request = KanbanRequest {
        cmd: "kanban".into(),
        action: "assignment".into(),
        project,
        from,
        assignment: Some(command),
        ..Default::default()
    };
    Ok(if waiting {
        KanbanAction::AssignmentWait { request, timeout }
    } else {
        KanbanAction::Request(request)
    })
}

/// `dispatch <id> --agent NAME [--model ID] [--worktree|--branch|--no-worktree] [--project P]` —
/// the board's "Start with" button over the pipe: claim, optional worktree,
/// spawn with the generated dispatch prompt. The agent is checked against
/// the board's `AGENTS` here (exit 2) and again by the server.
fn parse_kanban_dispatch(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut id: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut model: Option<String> = None;
    let mut worktree: Option<bool> = None;
    let mut branch = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--agent" => {
                agent = Some(args.get(i + 1).ok_or("--agent needs a value")?.clone());
                i += 2;
            }
            "--model" => {
                model = Some(args.get(i + 1).ok_or("--model needs a value")?.clone());
                i += 2;
            }
            flag @ ("--worktree" | "--no-worktree") => {
                let v = flag == "--worktree";
                if worktree.is_some_and(|w| w != v) {
                    return Err("give --worktree or --no-worktree, not both".into());
                }
                worktree = Some(v);
                i += 1;
            }
            "--branch" => {
                branch = true;
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                if id.is_some() {
                    return Err(format!("unexpected argument: {other}"));
                }
                id = Some(other.to_string());
                i += 1;
            }
        }
    }
    if branch && worktree.is_some() {
        return Err("give one of --worktree, --branch, --no-worktree".into());
    }
    let id = id.ok_or("missing <id>")?;
    let agent = agent.ok_or("dispatch needs --agent NAME")?;
    if !crate::board::AGENTS.contains(&agent.as_str()) {
        return Err(format!(
            "unknown agent: {agent} (expected one of {})",
            crate::board::AGENTS.join(", ")
        ));
    }
    crate::agent_command::card_argv(&agent, "", model.as_deref())?;
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "dispatch".into(),
        project,
        id: Some(id),
        agent: Some(agent),
        model,
        worktree,
        branch,
        ..Default::default()
    }))
}

/// `integrate <id> [--cancel] [--json] [--project P]` — submit the card's
/// committed worktree to the repository's integration queue (spec:
/// worktree-integration-queue), or withdraw it with `--cancel`. The reply
/// carries the request's current state; `wait <id>` follows it.
fn parse_kanban_integrate(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut id: Option<String> = None;
    let mut json = false;
    let mut cancel = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--cancel" => {
                cancel = true;
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                if id.is_some() {
                    return Err(format!("unexpected argument: {other}"));
                }
                id = Some(other.to_string());
                i += 1;
            }
        }
    }
    let id = id.ok_or("missing <id>")?;
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "integrate".into(),
        project,
        id: Some(id),
        json,
        cancel,
        ..Default::default()
    }))
}

/// `worktrees [--stray] [--json] [--project P]` — every foreman worktree
/// of the project (card-owned and stray); `--stray` keeps the cardless ones.
fn parse_kanban_worktrees(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut json = false;
    let mut stray = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--stray" => {
                stray = true;
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "worktrees".into(),
        project,
        json,
        stray,
        ..Default::default()
    }))
}

/// `add <title words...> [--body B] [--project P]` — positional words join
/// (space-separated) into the title.
fn parse_kanban_add(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut body: Option<String> = None;
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--body" => {
                body = Some(args.get(i + 1).ok_or("--body needs a value")?.clone());
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                words.push(other.to_string());
                i += 1;
            }
        }
    }
    let title = words.join(" ");
    if title.trim().is_empty() {
        return Err("title cannot be empty".into());
    }
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "add".into(),
        project,
        title: Some(title),
        body,
        ..Default::default()
    }))
}

/// `edit <id> [--title T] [--body B] [--project P]` — at least one of
/// `--title`/`--body`; a provided title is trimmed and must be non-empty.
/// Body is a full replace, not an append. No claim or state change.
fn parse_kanban_edit(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut body: Option<String> = None;
    let mut plan: Option<String> = None;
    let mut wave: Option<u32> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--title" => {
                title = Some(args.get(i + 1).ok_or("--title needs a value")?.clone());
                i += 2;
            }
            "--body" => {
                body = Some(args.get(i + 1).ok_or("--body needs a value")?.clone());
                i += 2;
            }
            "--plan" => {
                plan = Some(args.get(i + 1).ok_or("--plan needs a value")?.clone());
                i += 2;
            }
            "--wave" => {
                let v = args.get(i + 1).ok_or("--wave needs a value")?;
                wave = Some(
                    v.parse::<u32>()
                        .map_err(|_| format!("--wave needs a whole number, got: {v}"))?,
                );
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                if id.is_some() {
                    return Err(format!("unexpected argument: {other}"));
                }
                id = Some(other.to_string());
                i += 1;
            }
        }
    }
    let id = id.ok_or("missing <id>")?;
    if title.is_none() && body.is_none() && plan.is_none() && wave.is_none() {
        return Err("edit requires --title, --body, --plan and/or --wave".into());
    }
    if title.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return Err("title cannot be empty".into());
    }
    // Refused here as well as in the store so the CLI answers without a
    // round trip; the store still owns the rule for every other caller.
    if plan.as_deref().is_some_and(|p| p.trim().is_empty()) && wave.is_some() {
        return Err("--plan \"\" clears the plan; --wave has nothing to set".into());
    }
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "edit".into(),
        project,
        id: Some(id),
        title,
        body,
        plan,
        wave,
        ..Default::default()
    }))
}

/// `list [<id>] [--state backlog|in_progress|blocked|done] [--shipped NAME] [--all] [--json] [--project P]`.
/// An `<id>` lists that one card, shipped or not.
fn parse_kanban_list(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut id: Option<String> = None;
    let mut state: Option<String> = None;
    let mut json = false;
    let mut shipped: Option<String> = None;
    let mut all = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--state" => {
                let v = args.get(i + 1).ok_or("--state needs a value")?.clone();
                if !matches!(v.as_str(), "backlog" | "in_progress" | "blocked" | "done") {
                    return Err(format!(
                        "bad --state value: {v} (expected backlog|in_progress|blocked|done)"
                    ));
                }
                state = Some(v);
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--shipped" => {
                shipped = Some(args.get(i + 1).ok_or("--shipped needs a value")?.clone());
                i += 2;
            }
            "--all" => {
                all = true;
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other if id.is_none() => {
                id = Some(other.to_string());
                i += 1;
            }
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    if id.is_some() && (all || shipped.is_some() || state.is_some()) {
        return Err(
            "list <id> names one card in any state; it cannot combine with --state, --shipped, or --all"
                .into(),
        );
    }
    if all && (shipped.is_some() || state.is_some()) {
        return Err("--all lists every card; it cannot combine with --shipped or --state".into());
    }
    if shipped.is_some() && state.as_deref().is_some_and(|s| s != "done") {
        return Err("--shipped lists Done cards; --state must be done or omitted".into());
    }
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "list".into(),
        project,
        id,
        state,
        json,
        name: shipped,
        all,
        ..Default::default()
    }))
}

/// One positional `<id>` plus `[--project P]` — shared by `start`, `done`,
/// and `rm`. Any other flag is an error (no other verb-specific flags exist
/// for these three actions).
fn parse_kanban_id_and_project(
    args: &[String],
    default_project: Option<String>,
) -> Result<(String, Option<String>), String> {
    let mut project = default_project;
    let mut id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                if id.is_some() {
                    return Err(format!("unexpected argument: {other}"));
                }
                id = Some(other.to_string());
                i += 1;
            }
        }
    }
    let id = id.ok_or("missing <id>")?;
    Ok((id, project))
}

/// `start <id> [--project P]` — requires `self_terminal` (FOREMAN_TERMINAL_ID).
fn parse_kanban_start(
    args: &[String],
    default_project: Option<String>,
    self_terminal: Option<String>,
) -> Result<KanbanAction, String> {
    let (id, project) = parse_kanban_id_and_project(args, default_project)?;
    let from = self_terminal.ok_or("not inside a foreman terminal (FOREMAN_TERMINAL_ID unset)")?;
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "start".into(),
        project,
        from: Some(from),
        id: Some(id),
        ..Default::default()
    }))
}

/// `done <id> [--project P]` / `rm <id> [--project P]`.
fn parse_kanban_simple(
    args: &[String],
    default_project: Option<String>,
    action: &str,
) -> Result<KanbanAction, String> {
    let (id, project) = parse_kanban_id_and_project(args, default_project)?;
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: action.into(),
        project,
        id: Some(id),
        ..Default::default()
    }))
}

/// `cut <name> [--release] [--project P]` / `uncut <name> [--project P]` —
/// one positional, the Version name. The CLI never defaults it from git
/// (spec: kanban-cut §Decisions); only the board prefills. `--release` is
/// cut-only.
fn parse_kanban_named(
    args: &[String],
    default_project: Option<String>,
    action: &str,
) -> Result<KanbanAction, String> {
    let release = action == "cut" && args.iter().any(|a| a == "--release");
    let rest: Vec<String> = args
        .iter()
        .filter(|a| !(release && *a == "--release"))
        .cloned()
        .collect();
    let (name, project) = parse_kanban_id_and_project(&rest, default_project)
        .map_err(|e| e.replace("<id>", "<name>"))?;
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: action.into(),
        project,
        name: Some(name),
        release,
        ..Default::default()
    }))
}

/// `block <id> --reason R [--project P]` — `--reason` is mandatory and
/// non-empty (a Blocked column without reasons costs the human an
/// investigation per card).
fn parse_kanban_block(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut id: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--reason" => {
                reason = Some(args.get(i + 1).ok_or("--reason needs a value")?.clone());
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                if id.is_some() {
                    return Err(format!("unexpected argument: {other}"));
                }
                id = Some(other.to_string());
                i += 1;
            }
        }
    }
    let id = id.ok_or("missing <id>")?;
    let reason = reason.ok_or("--reason is required")?;
    if reason.trim().is_empty() {
        return Err("--reason cannot be empty".into());
    }
    Ok(KanbanAction::Request(KanbanRequest {
        cmd: "kanban".into(),
        action: "block".into(),
        project,
        id: Some(id),
        reason: Some(reason),
        ..Default::default()
    }))
}

/// `wait <id>`, `wait --any`, or `wait --any <id>...`,
/// `[--timeout SECS] [--project P]`. Ids without `--any` take exactly one.
/// Ids with it wait on exactly those cards.
fn parse_kanban_wait(
    args: &[String],
    default_project: Option<String>,
) -> Result<KanbanAction, String> {
    let mut project = default_project;
    let mut ids: Vec<String> = Vec::new();
    let mut any = false;
    let mut timeout: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(args.get(i + 1).ok_or("--project needs a value")?.clone());
                i += 2;
            }
            "--any" => {
                any = true;
                i += 1;
            }
            "--timeout" => {
                let v = args
                    .get(i + 1)
                    .ok_or("--timeout needs a number of seconds")?;
                timeout = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("--timeout needs a number, got: {v}"))?,
                );
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            other => {
                ids.push(other.to_string());
                i += 1;
            }
        }
    }
    let target = match (ids.len(), any) {
        (0, true) => crate::kanban::WaitTarget::Any,
        (_, true) => crate::kanban::WaitTarget::AnyOf(ids),
        (1, false) => crate::kanban::WaitTarget::Id(ids.remove(0)),
        (0, false) => return Err("wait needs <id> or --any".into()),
        (_, false) => {
            return Err("wait takes one <id>; use --any <id>... to wait on several".into());
        }
    };
    Ok(KanbanAction::Wait {
        project,
        target,
        timeout,
    })
}

const HELP: &str = "\
foreman — a desktop for running fleets of AI-agent terminals

USAGE
  foreman                                   launch the GUI (no arguments)
  foreman open [flags] -- <command...>      spawn a command in a new visible terminal
  foreman chat [flags] [--] <message...>    post to the project chat room
  foreman chat [--project P] --history [N]  read the last N room lines (default 20)
  foreman status [--project P] [--json]     list projects + terminals (state, placement)
  foreman close [tN ...] [--project P]      close terminals (no ids: your own pane)
  foreman send [flags] --text TXT / --keys \"K...\"  drive input into a terminal
  foreman snapshot [--project P] [--terminal T] [--tail N]  read viewport or last N buffer lines
  foreman focus [--project P] [--terminal T]  bring a project or terminal tab to the front
  foreman reconnect <tN> [--project P]      reconnect a disconnected Remote Session
  foreman deliver <tN> [--project P]        deliver the chat a Remote Session holds now
  foreman icat <file.png> [--cols N]        print an image into this pane (kitty graphics)
  foreman view <file.png> [--project P]     open a persistent image-viewer window
  foreman kanban <action> ...                add/list/start/dispatch/edit/done/block/rm/wait a card
  foreman chat|status|snapshot --host H ... the same verb against the foreman on another
                                            PC over Tailscale (see chat --help)
  foreman peers [add|rm <peer>]             list / allow / remove the PCs that may do that
                                            to this one (see peers --help)
  foreman remotes                           list the Remotes open --on can run a Session on
  foreman help | --help | -h                this text (also: open --help, chat --help,
                                            status --help, close --help, send --help,
                                            snapshot --help, focus --help,
                                            reconnect --help, deliver --help,
                                            view --help, kanban --help)

Subcommands talk to the RUNNING foreman instance over its control pipe; they
print a JSON reply on stdout and exit 0 (ok), 1 (foreman refused or is
unreachable), or 2 (bad arguments).

ENVIRONMENT (injected into every foreman-spawned terminal)
  FOREMAN=1            you are inside a foreman terminal
  FOREMAN_EXE          path to this binary — dispatch via & $env:FOREMAN_EXE
  FOREMAN_PROJECT_ID   your project (the default for open/chat)
  FOREMAN_TERMINAL_ID  your terminal id (the chat sender; required to post)
  FOREMAN_PIPE         this instance's control pipe (outside a Session: well-known name)";

const HELP_OPEN: &str = "\
foreman open [--project P] [--title T] [--cwd D] [--on R] -- <command...>

Spawn <command...> in a new visible terminal of project P (default: your
FOREMAN_PROJECT_ID, else the focused project). Everything after -- is passed
per-argument; nothing is shell-interpreted. Reply on stdout:
  {\"ok\":true,\"terminal\":\"tN\",\"project\":\"pN\"}
Ids are assigned by foreman — record \"terminal\", it is how the worker is
addressed in chat. The reply is NOT the command's output or result.
A target that is a .cmd/.bat shim (npm installs) cannot receive newlines
or \" in arguments — foreman refuses such dispatches loudly.
--on R runs <command...> on Remote R (see foreman remotes) over ssh: the
pane is here, the process is there. It starts in the Project's directory
on R: the one set for it in Settings > Remotes, else a folder of the
Project's own name inside R's Projects folder (R's home unless one is
set), made if missing. --cwd D names an existing directory on R instead.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_REMOTES: &str = "foreman remotes

List the Remotes (other PCs reached over ssh) that open --on can name, one
per line: name, then the ssh target. They live under remotes in
settings.json. Not the same as peers (Tailscale, for --host).
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_CHAT: &str = "\
foreman chat [--project P] [--to T]... [--re N] [--now] [--] <message...>
foreman chat [--project P] --history [N]

Post <message...> to project P's chat room (default: FOREMAN_PROJECT_ID), or
read the last N lines (default 20). Flags come first; the first non-flag word
starts the message. Posting requires FOREMAN_TERMINAL_ID (be inside a foreman
terminal); --history works for any caller and never joins the room.
  --to tN|you   deliver-interrupt only those members (repeatable); a leading
                @tN/@you run in the message does the same
  --re N        mark the post as a reply to room seq N
  --now         bypass Working; still wait for Ready and through Needs you
  --            end flag parsing (post a message that starts with -)
Replies: a post prints {\"ok\":true,\"seq\":N}; history prints line per line.

ANOTHER PC (Tailscale)
  foreman chat --host H --project P [--to T]... [--now] [--] <message...>
--host H must be the FIRST flag; H is the other PC's Tailscale name or
address. --project is required and is THAT PC's project id (find ids with
foreman status --host H). You arrive there as H2/pN/tN (H2 = that PC's name
for yours) and join nothing, so nothing is delivered back: a reply is the
other side running the same command toward you. --re is not available.
The other PC must accept this one first: run foreman peers add <this-pc>
there (see peers --help). status and snapshot take --host the same way.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_PEERS: &str = "\
foreman peers
foreman peers add <peer>
foreman peers rm <peer>

The other PCs this foreman accepts chat, status and snapshot from over
Tailscale. <peer> is that PC's Tailscale name or 100.x address.
  (no args)  print this PC's tailnet address, whether it is listening, and
             the accepted peers. The address is what the OTHER PC must add.
  add        accept <peer>, and start listening if it was off. Takes effect
             at once and is saved to settings.json.
  rm         stop accepting <peer>.
Pairing is two-sided: run add on EACH PC, naming the other. Anyone listed can
post into your agents' prompts and read your terminals — add a PC only when
the human asked for it. Do not edit settings.json by hand while foreman runs;
the edit is not read and is overwritten.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_STATUS: &str = "\
foreman status [--project P] [--json]

List every project and its terminals, line per line:
  p1  focused  myrepo  C:\\src\\myrepo
    t3  running  chat  focused  agent · parser
    t5  exited(0)  -  background  cmd
Project fields: id, placement, name, cwd. Terminal fields: id, state
(running | exited(code)), chat membership (chat | -), placement, title. A
Remote Session adds on:R (its Remote) before the title.
Placement is where the tab sits: focused (holds the keyboard — at most one
project and one terminal), front (the tab its window shows), background
(behind another tab in its window), minimized (its window is minimized).
Every placement is reachable by send, snapshot, chat, close and focus: ids
follow the Session, not the tab. Terminal ids are unique only within their
project. A worker that spawned and instantly died shows exited(code) —
status asks the live process, not the pane title. No --project = all
projects; \"no projects\" when there are none. --project pN filters to one
project (unknown pN is an error).
--json prints one JSON object per line instead (nothing when there are no
projects). Project lines: project, name, cwd, placement. Terminal lines:
project, terminal, title, agent (claude|codex|grok), state (running|exited),
exit_code, chat (bool), placement, ready (bool: takes input yet),
agent_state (working|needs_you|idle, from the agent's hooks),
agent_state_untrusted (codex_shared_daemon: this Codex shares a daemon with
another, so its hooks cannot be told apart and agent_state is left out), remote
(the Remote's name, Remote Sessions only), and disconnected (true while a
Remote Session's connection is down and waits for Enter or foreman
reconnect; its state still reads exited), and chat_held (true while a
Remote Session holds its chat until its agent has started; foreman deliver
opens it). A missing field means unknown, not a default: no agent_state is
not idle.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_CLOSE: &str = "\
foreman close [tN ...] [--project P]

Close terminal panes. With ids: close those terminals in project P
(default: your FOREMAN_PROJECT_ID, else the focused project). ANY unknown
or non-terminal id fails the whole request and nothing closes. With no
ids: close YOUR OWN pane (requires FOREMAN_TERMINAL_ID and
FOREMAN_PROJECT_ID; --project is not allowed) — closing kills the pane's
process tree, you included, so post any done-signal FIRST and do not
expect to see the reply. Reply: {\"ok\":true,\"project\":\"pN\"}.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_SEND: &str = "\
foreman send [--project P] [--terminal T] [--text TXT] [--keys \"K K …\"] [--settle-ms N]

Write input to terminal T (default: your own). --text is raw UTF-8 written
verbatim (\\r = Enter). --keys is a space-separated sequence of named key
presses encoded with the session's live TermMode. --text and --keys are
additive: text first, then keys. --settle-ms N waits for the screen to stay
quiet that long before replying. Reply: {\"ok\":true} or {\"ok\":false,\"error\":\"...\"}.
Key names: F1..F12, Up Down Left Right, Home End PageUp PageDown Insert
Delete, Enter Tab Esc Backspace Space, single letters; Ctrl+/Alt+/Shift+
prefixes combinable. Unknown name exits 2.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_SNAPSHOT: &str = "\
foreman snapshot [--project P] [--terminal T] [--attrs] [--cursor] [--tail N]

Read terminal T (default: your own).
Default: the currently displayed viewport as plain text rows in the history
field, one per visible row, trailing spaces trimmed, printed line per line.
--tail N reads the last N lines of the buffer (scrollback + live screen)
instead — viewport-only inspect silently drops long-build output.
N must be a positive integer; larger than the buffer returns the whole buffer.
Opt-in structured fields:
  --attrs   cells: per-cell fg/bg (RGB) + bold/italic/underline/strikethrough/
            inverse/dim/wide flags (same row span as the text).
  --cursor  cursor: {row, col, shape}.
With --attrs or --cursor the whole reply is printed as one JSON line instead.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_FOCUS: &str = "\
foreman focus [--project P] [--terminal T]

Bring a tab to the front and give it the keyboard, the way a Sessions-panel
click does: restore its window if minimized, switch its window to that tab,
drop a zoom that would cover it, and focus it.
  --terminal T   that terminal in project P (default: your
                 FOREMAN_PROJECT_ID, else the focused project)
  --project P    alone: project P's tab itself
  (neither)      your own pane (requires FOREMAN_TERMINAL_ID and
                 FOREMAN_PROJECT_ID)
This takes the keyboard from whatever the human is typing into. Only the
foreman window's contents change; it does not raise foreman over other apps.
Reply: {\"ok\":true,\"project\":\"pN\"}, plus \"terminal\":\"tN\" for a terminal.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_RECONNECT: &str = "\
foreman reconnect <tN> [--project P]

Reconnect Remote Session tN in project P (default: your FOREMAN_PROJECT_ID,
else the focused project), exactly as Enter on its disconnect bar does: a
new ssh connection to the same Remote and directory, a new token, the agent
resumed (claude --continue, codex resume --last) and the reply note typed
for it. Refused for a local Session and for a Remote Session that is still
connected. Only this PC's pipe takes it: a peer (--host) or a Remote agent
cannot reconnect a pane.
Reply: {\"ok\":true,\"project\":\"pN\",\"terminal\":\"tN\"}.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_DELIVER: &str = "\
foreman deliver <tN> [--project P]

Deliver the chat Remote Session tN in project P (default: your
FOREMAN_PROJECT_ID, else the focused project) is holding, now, as
\"deliver now\" on its held cue does. A Remote Claude holds its chat and
reply note until a hook event shows it is past its folder-trust dialog,
since keys typed there answer it. Use this when no event will come (hooks
disabled or unreachable on the Remote, or a first argument that is a
subcommand such as claude agents). Held input goes in order, each once,
before anything newer. status --json shows chat_held while it holds.
Refused for a Session that holds nothing. Only this PC's pipe takes it: a
peer (--host) or a Remote agent cannot open a hold.
Reply: {\"ok\":true,\"project\":\"pN\",\"terminal\":\"tN\"}.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments.";

const HELP_VIEW: &str = "\
foreman view <file.png> [--project P]

Open a persistent Content::Image window in project P (default: your
FOREMAN_PROJECT_ID, else the focused project) showing <file.png>. Unlike
icat (inline, ephemeral, scrolls away with the pane) this is a normal
window: tile/float/tab/close/minimize all work like any other pane, and it
restores across restarts (path only — zoom/pan reset).
PNG only in v1. The path is resolved to an absolute path before the request
is sent — a relative path is relative to THIS process's cwd, not the GUI's.
Reply: {\"ok\":true,\"terminal\":\"tN\",\"project\":\"pN\"}.
Exit codes: 0 ok, 1 refused/unreachable, 2 bad arguments (nonexistent file or
non-.png extension fail here, before touching the pipe).";

const HELP_KANBAN: &str = "\
foreman kanban add <title words...> [--body B] [--project P]
foreman kanban edit <id> [--title T] [--body B] [--plan NAME] [--wave N] [--project P]
foreman kanban list [--state backlog|in_progress|blocked|done] [--shipped NAME] [--all] [--json] [--project P]
foreman kanban list <id> [--json] [--project P]
foreman kanban start <id> [--project P]
foreman kanban dispatch <id> --agent claude|codex|grok [--model ID] [--worktree|--branch|--no-worktree] [--project P]
foreman kanban done <id> [--project P]
foreman kanban block <id> --reason R [--project P]
foreman kanban rm <id> [--project P]
foreman kanban cut <name> [--release] [--project P]
foreman kanban uncut <name> [--project P]
foreman kanban wait <id> [--timeout SECS] [--project P]
foreman kanban wait --any [<id>...] [--timeout SECS] [--project P]
foreman kanban worktrees [--stray] [--json] [--project P]
foreman kanban integrate <id> [--cancel] [--json] [--project P]
foreman kanban assignment begin --id A --request-id R --provider codex|claude --target BRANCH (--cards ID,ID | --plan NAME)
foreman kanban assignment continue|checkpoint|pause|resume --id A --request-id R --provider codex|claude --generation N --revision N [--submit] [--note TEXT] [--recover]
foreman kanban assignment status|wait --id A --provider codex|claude [--timeout SECS]

Assignments also accept --session ID and --project P. Session defaults to the
provider's tool environment. --submit is Continue-only; --recover is Resume-only.
Wait is read-only, defaults to 30 seconds, and is capped at 1800 seconds.
Retry lost mutation replies with the identical request ID and payload.
Commit/integration permission must be established before dependent execution.

Manage cards on project P's board (default: FOREMAN_PROJECT_ID, else the
focused project).
  add     positional words join into the title; --body attaches a longer
          description. Reply: {\"ok\":true,\"id\":\"a3f8k2\"}.
  edit    replace title, body, and/or plan membership; at least one of
          --title/--body/--plan/--wave is required. Title is trimmed and
          must be non-empty. Body is a full replace, not an append.
          --plan NAME tags the card into a plan (names fold case and outer
          whitespace, like Version names) and --wave N orders it within
          that plan, lower first. --plan alone starts at wave 1, --wave
          alone renumbers a card that already has a plan, and --plan \"\"
          clears it. Plans read back through list --json. Allowed in any
          state; does not claim or change state. Reply: {\"ok\":true}.
  list    line per card by default (id, state, title, then a context tail —
          claim/blocked-reason/orphan marker; a card dispatched into a git
          worktree appends [wt card/<id> +ahead -behind dirty|missing]).
          --json emits one JSON card object per line instead, each carrying
          a derived \"orphaned\" flag (true when the card's claim points at
          a Session that is gone) and, for worktree cards, the stored
          \"worktree\" object plus a derived \"worktree_status\" — neither
          derived field is ever stored in the card file itself.
          Bare list is the live board: shipped cards (Cut into a Version)
          are hidden, and a shipped card's line ends [shipped NAME].
          --shipped NAME lists that Version only (case-insensitive; unknown
          name = empty, exit 0). --all includes every shipped card.
          list <id> prints only that card, in any state or Version.
  worktrees
          every worktree foreman made for the project (git's list filtered
          to .foreman/worktrees/, plus any tree a card still points at),
          probed live: one line per tree — <name> <state> <title> [wt ...]
          for a card's tree, <name> no card [wt ...] for a stray (a tree no
          card owns: card removed, file deleted, or not on this branch).
          --stray keeps only strays. --json emits one object per line:
          name, path, branch, base, card {id,state,title} (absent for a
          stray), status {dirty,ahead,behind,missing} (absent when git
          could not probe that tree). Errors outside a git repository.
  start   self-service claim: requires FOREMAN_TERMINAL_ID (be inside a
          foreman terminal). Errors if another live Session already holds
          the card; succeeds and seizes an orphaned claim.
  dispatch
          what the board's \"Start with\" button does: spawn --agent in a new
          terminal with the generated dispatch prompt (workspace section,
          close-out lines, Card: trailer) and claim the card for it. Backlog
          cards only; refused while a live Session holds the card, a
          worktree teardown is running, or the integration queue owns it.
          --model ID selects a model for this Claude/Codex launch only;
          omitted uses the CLI default. Grok rejects --model.
          --worktree / --no-worktree picks a git worktree
          (.foreman/worktrees/<id>, branch card/<id>) or the project
          checkout; --branch puts branch card/<id> in the project checkout
          itself (no worktree; uncommitted changes stay put). None = the
          app's dispatch-worktrees setting (the board chip's default). A
          card that already carries a worktree or a branch resumes in it,
          and a flag naming another mode is refused. Reply, like
          open: {\"ok\":true,\"terminal\":\"tN\",\"project\":\"pN\"}; follow
          the card with wait <id>.
  done    InProgress -> Done. Errors on any other state or a missing card
          (close-out never resurrects a card). A worktree card whose branch
          has commits not yet on its base is refused: submit it with
          integrate instead (done follows confirmed integration). A card
          integrated by hand (branch already on base) is accepted.
  integrate
          submit a worktree card's committed work to the repository's
          integration queue. Foreman takes one turn per repository at a
          time: rebase the worktree onto the card's base, run the project's
          checks (.foreman/integrate.json: {\"check\":[argv...],
          \"timeout_secs\":N}; none configured is recorded as such),
          fast-forward the base, mark the card Done, queue teardown.
          Requires a clean worktree on its branch with no git operation in
          progress; the reply is the request's state (queued #N,
          integrating, needs resolution, integrated). Resubmitting the same
          commit returns the existing request; a conflict or failed check
          hands the request back (needs resolution) with the reason and the
          worktree left as git stopped it — resolve, commit, resubmit (a
          resubmission joins the tail). Stop touching the worktree while
          queued or integrating. --cancel withdraws a queued or handed-back
          request at once, or stops an integrating one at its next
          checkpoint. --json prints the integration object instead.
          list --json shows the same object as \"integration\" on the card.
  block   InProgress -> Blocked; --reason is mandatory and non-empty.
  rm      delete the card's file, from any state.
  cut     stamp every ungrouped Done card as shipped in Version <name>: the
          ship ritual, run after tagging. Refuses a blank, duplicate, or
          \"Current\" name, an empty Done, or a Done with no merged card. A
          Done card whose kept worktree is dirty, is ahead of base, or
          cannot be probed stays in Current and is named in the reply.
          Each shipped card records the commits
          whose \"Card: <id>\" trailer named it. With --release (what the
          board's Cut does) it then releases vX.Y.Z on a background thread:
          checks (release branch, clean tree outside .foreman/tasks, not
          behind origin, tag free, newer version), commit the cards, bump
          Cargo.toml if present, push the branch, tag, push the tag. The
          reply comes at once (\"...; release started\"); progress and the
          outcome show on the board. A failure before any commit returns
          the cards to Current.
  uncut   clear <name> from every card in that Version; they return to
          Current Done. Errors on an unknown name.
  wait    poll (client-side, no pipe verb) until the card (or, with --any,
          any card seen InProgress) reaches Done, Blocked, or orphaned, or
          is removed — or, for wait <id>, until its integration is handed
          back. --any <id>... watches exactly those cards and decides at
          once on one already finished, so a card that finished between two
          waits is not missed (bare --any never sees it). --timeout SECS
          bounds the wait; queued and integrating are
          still pending. On a verdict it prints the deciding card's list
          line (<id>  removed if it vanished); when the integration was
          handed back it adds an integration: {...} JSON line.
Exit codes for add/list/start/dispatch/edit/done/block/rm/cut/uncut/integrate: 0 ok,
1 refused/unreachable, 2 bad arguments.
Exit codes for wait: 0 the watched card finished (Done), 1 it needs a human
(Blocked, orphaned, or removed), 2 timeout or foreman unreachable — a
different unreachable code than the other verbs, since a stuck wait must be
distinguishable from a stuck board — and, for wait <id> only, 3 its
integration needs resolution (resolve in the worktree, then integrate and
wait again).";

/// Subcommand entry point (no GUI). Returns the process exit code.
pub fn client_main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("open") => open_main(&args[1..]),
        Some("chat") => chat_main(&args[1..]),
        Some("status") => status_main(&args[1..]),
        Some("close") => close_main(&args[1..]),
        Some("send") => send_main(&args[1..]),
        Some("snapshot") => snapshot_main(&args[1..]),
        Some("focus") => focus_main(&args[1..]),
        Some("reconnect") => reconnect_main(&args[1..]),
        Some("deliver") => deliver_main(&args[1..]),
        Some("icat") => crate::icat::icat_main(&args[1..]),
        Some("view") => view_main(&args[1..]),
        Some("kanban") => kanban_main(&args[1..]),
        Some("peers") => peers_main(&args[1..]),
        Some("remotes") => remotes_main(&args[1..]),
        Some("help" | "--help" | "-h") => {
            println!("{HELP}");
            0
        }
        _ => {
            eprintln!(
                "usage: foreman open [--project P] [--title T] [--cwd D] [--on R] -- <command...>"
            );
            eprintln!(
                "       foreman chat [--project P] [--to T]... [--re N] [--now] [--] <message...>"
            );
            eprintln!("       foreman chat [--project P] --history [N]");
            eprintln!("       foreman status [--project P] [--json]");
            eprintln!("       foreman close [tN ...] [--project P]");
            eprintln!(
                "       foreman send [--project P] [--terminal T] --text TXT [--keys \"K\"] [--settle-ms N]"
            );
            eprintln!("       foreman snapshot [--project P] [--terminal T]");
            eprintln!("       foreman focus [--project P] [--terminal T]");
            eprintln!("       foreman reconnect <tN> [--project P]");
            eprintln!("       foreman deliver <tN> [--project P]");
            eprintln!("       foreman icat <file.png> [--cols N]");
            eprintln!("       foreman view <file.png> [--project P]");
            eprintln!("       foreman kanban <action> ...");
            eprintln!("       foreman help");
            2
        }
    }
}

fn open_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_OPEN}");
        return 0;
    }
    let req = match parse_open_args(args, std::env::var("FOREMAN_PROJECT_ID").ok()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman open: {e}");
            return 2;
        }
    };
    report("foreman open", request(&client_pipe(), &req))
}

fn chat_main(args: &[String]) -> i32 {
    // before env/parsing: help must work outside a foreman terminal
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_CHAT}");
        return 0;
    }
    let project = std::env::var("FOREMAN_PROJECT_ID").ok();
    let me = std::env::var("FOREMAN_TERMINAL_ID").ok();
    let parsed = take_host(args).and_then(|(host, args)| {
        let req = match host {
            None => parse_chat_args(args, project, me),
            Some(_) => parse_remote_chat_args(args, project, me),
        }?;
        Ok((host, req))
    });
    let (host, req) = match parsed {
        Ok(v) => v,
        Err(e) => {
            eprintln!("foreman chat: {e}");
            return 2;
        }
    };
    report("foreman chat", send_to(host, &req))
}

fn status_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_STATUS}");
        return 0;
    }
    let parsed = take_host(args).and_then(|(host, args)| Ok((host, parse_status_args(args)?)));
    let (host, req) = match parsed {
        Ok(v) => v,
        Err(e) => {
            eprintln!("foreman status: {e}");
            return 2;
        }
    };
    report("foreman status", send_to(host, &req))
}

fn peers_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_PEERS}");
        return 0;
    }
    let req = match parse_peers_args(args) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman peers: {e}");
            return 2;
        }
    };
    report("foreman peers", request(&client_pipe(), &req))
}

fn remotes_main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => {
            println!("{HELP_REMOTES}");
            return 0;
        }
        Some(other) => {
            eprintln!("foreman remotes: unexpected argument: {other}");
            return 2;
        }
        None => {}
    }
    let req = RemotesRequest {
        cmd: "remotes".into(),
    };
    report("foreman remotes", request(&client_pipe(), &req))
}

fn close_main(args: &[String]) -> i32 {
    // before env/parsing: help must work outside a foreman terminal
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_CLOSE}");
        return 0;
    }
    let req = match parse_close_args(
        args,
        std::env::var("FOREMAN_PROJECT_ID").ok(),
        std::env::var("FOREMAN_TERMINAL_ID").ok(),
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman close: {e}");
            return 2;
        }
    };
    report("foreman close", request(&client_pipe(), &req))
}

fn send_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_SEND}");
        return 0;
    }
    let req = match parse_send_args(
        args,
        std::env::var("FOREMAN_PROJECT_ID").ok(),
        std::env::var("FOREMAN_TERMINAL_ID").ok(),
        std::env::var("FOREMAN_PROJECT_ID").ok(),
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman send: {e}");
            return 2;
        }
    };
    report("foreman send", request(&client_pipe(), &req))
}

fn snapshot_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_SNAPSHOT}");
        return 0;
    }
    let parsed = take_host(args).and_then(|(host, args)| {
        let req = match host {
            None => parse_snapshot_args(
                args,
                std::env::var("FOREMAN_PROJECT_ID").ok(),
                std::env::var("FOREMAN_TERMINAL_ID").ok(),
            ),
            // No env defaults: this PC's pN/tN name different things over there.
            Some(_) => parse_snapshot_args(args, None, None).and_then(|r| match r.project {
                Some(_) => Ok(r),
                None => Err(
                    "--host needs --project and --terminal (list them: foreman status --host H)"
                        .to_string(),
                ),
            }),
        }?;
        Ok((host, req))
    });
    let (host, req) = match parsed {
        Ok(v) => v,
        Err(e) => {
            eprintln!("foreman snapshot: {e}");
            return 2;
        }
    };
    report("foreman snapshot", send_to(host, &req))
}

fn focus_main(args: &[String]) -> i32 {
    // before env/parsing: help must work outside a foreman terminal
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_FOCUS}");
        return 0;
    }
    let req = match parse_focus_args(
        args,
        std::env::var("FOREMAN_PROJECT_ID").ok(),
        std::env::var("FOREMAN_TERMINAL_ID").ok(),
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman focus: {e}");
            return 2;
        }
    };
    report("foreman focus", request(&client_pipe(), &req))
}

fn reconnect_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_RECONNECT}");
        return 0;
    }
    let req = match parse_reconnect_args(args, std::env::var("FOREMAN_PROJECT_ID").ok()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman reconnect: {e}");
            return 2;
        }
    };
    report("foreman reconnect", request(&client_pipe(), &req))
}

fn deliver_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_DELIVER}");
        return 0;
    }
    let req = match parse_deliver_args(args, std::env::var("FOREMAN_PROJECT_ID").ok()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman deliver: {e}");
            return 2;
        }
    };
    report("foreman deliver", request(&client_pipe(), &req))
}

fn view_main(args: &[String]) -> i32 {
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_VIEW}");
        return 0;
    }
    let req = match parse_view_args(args, std::env::var("FOREMAN_PROJECT_ID").ok()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("foreman view: {e}");
            return 2;
        }
    };
    report("foreman view", request(&client_pipe(), &req))
}

fn kanban_main(args: &[String]) -> i32 {
    // before env/parsing: help must work outside a foreman terminal
    if let Some("--help" | "-h") = args.first().map(String::as_str) {
        println!("{HELP_KANBAN}");
        return 0;
    }
    let action = match parse_kanban_args(
        args,
        std::env::var("FOREMAN_PROJECT_ID").ok(),
        std::env::var("FOREMAN_TERMINAL_ID").ok(),
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("foreman kanban: {e}");
            return 2;
        }
    };
    match action {
        // `id` rides the JSON ok-reply that `report` already prints; `list`
        // output rides `history` and prints line-per-line.
        KanbanAction::Request(req) => {
            let res = request(&client_pipe(), &req).map(|mut r| {
                if let Some(e) = r.error.take() {
                    r.error = Some(kanban_stale_host_hint(e));
                }
                r
            });
            report("foreman kanban", res)
        }
        KanbanAction::AssignmentWait {
            request: req,
            timeout,
        } => {
            let response = assignment_wait_with(
                &req,
                timeout,
                |req| request(&client_pipe(), req),
                std::thread::sleep,
            );
            report("foreman kanban assignment wait", response)
        }
        KanbanAction::Wait {
            project,
            target,
            timeout,
        } => kanban_wait(project, target, timeout),
    }
}

/// An out-of-date foreman host answers the kanban verb with its generic
/// unknown-cmd parse error. The newer client knows what that actually means —
/// the host process predates the verb (e.g. a dev fleet whose GUI was launched
/// before a rebuild) — so it says that instead of letting the operator chase a
/// phantom CLI bug. Client-side only: old hosts cannot be taught new errors.
fn kanban_stale_host_hint(err: String) -> String {
    if err.starts_with("unknown cmd") {
        format!(
            "{err} — the running foreman predates the kanban verb; restart it on the current build"
        )
    } else {
        err
    }
}

/// Client-side poll loop for `foreman kanban wait`: repeated `list --json`
/// requests, verdict decided by the pure [`crate::kanban::wait_verdict`].
/// Never a held pipe connection: polling releases the server's bounded
/// connection slots between replies.
fn kanban_wait(
    project: Option<String>,
    target: crate::kanban::WaitTarget,
    timeout: Option<u64>,
) -> i32 {
    kanban_wait_with(
        project,
        target,
        timeout,
        |req| request(&client_pipe(), req),
        std::thread::sleep,
    )
}

/// Host replies that mean "ask again", never a verdict on the assignment.
fn assignment_reply_is_transient(error: &str) -> bool {
    matches!(
        error,
        "foreman did not respond" | "foreman: control server busy"
    ) || error.starts_with("assignment service busy")
        || error.starts_with(crate::assignments::BUSY)
}

/// Poll read-only assignment status while its integration is in flight or
/// the host is momentarily busy, returning the last response once neither
/// holds, or at the deadline. Each poll validates the caller's process tree,
/// so the interval backs off from half a second to five.
fn assignment_wait_with(
    req: &KanbanRequest,
    timeout: u64,
    mut poll: impl FnMut(&KanbanRequest) -> std::io::Result<OpenReply>,
    mut sleep: impl FnMut(std::time::Duration),
) -> std::io::Result<OpenReply> {
    const FIRST: std::time::Duration = std::time::Duration::from_millis(500);
    const LONGEST: std::time::Duration = std::time::Duration::from_secs(5);
    let started = std::time::Instant::now();
    let deadline = std::time::Duration::from_secs(timeout);
    let (mut delay, mut slept) = (FIRST, std::time::Duration::ZERO);
    loop {
        let response = poll(req);
        let pending = match &response {
            Ok(r) if !r.ok => assignment_reply_is_transient(r.error.as_deref().unwrap_or("")),
            Ok(r) => r
                .history
                .as_ref()
                .and_then(|h| h.first())
                .and_then(|s| serde_json::from_str::<crate::assignments::Snapshot>(s).ok())
                .is_some_and(|s| {
                    s.outcome != crate::assignments::Outcome::RecoveryRequired
                        && matches!(s.integration.as_deref(), Some("queued" | "integrating"))
                }),
            Err(_) => false,
        };
        // Sleeps count even when time is simulated; real polls only add to it.
        if !pending || started.elapsed().max(slept) >= deadline {
            return response;
        }
        sleep(delay);
        slept += delay;
        delay = (delay * 2).min(LONGEST);
    }
}

fn kanban_wait_with(
    project: Option<String>,
    target: crate::kanban::WaitTarget,
    timeout: Option<u64>,
    mut poll: impl FnMut(&KanbanRequest) -> std::io::Result<OpenReply>,
    mut sleep: impl FnMut(std::time::Duration),
) -> i32 {
    let deadline = timeout.map(|s| std::time::Instant::now() + std::time::Duration::from_secs(s));
    let mut watched = std::collections::HashSet::new();
    loop {
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "list".into(),
            project: project.clone(),
            json: true,
            // `all` because a bare `list` hides shipped cards: a watched card
            // Cut into a Version between two polls would vanish from the
            // reply, and `wait_verdict` reads an absent id as "removed under
            // the waiter" (exit 1) rather than Done (exit 0). The waiter
            // filters by state itself, so the extra cards cost nothing.
            all: true,
            ..Default::default()
        };
        match poll(&req) {
            // Spec exit-code contract: 2 = timeout or foreman unreachable
            // (deliberately different from other verbs' unreachable=1).
            Err(e) => {
                eprintln!("foreman kanban wait: cannot reach foreman ({e})");
                return 2;
            }
            Ok(r) if !r.ok => {
                let error = r.error.unwrap_or_default();
                let retryable = matches!(
                    error.as_str(),
                    "foreman did not respond" | "foreman: control server busy"
                );
                eprintln!("foreman kanban wait: {}", kanban_stale_host_hint(error));
                if !retryable {
                    return 2;
                }
            }
            Ok(r) => {
                let cards: Vec<crate::kanban::CardLine> = r
                    .history
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect();
                if let Some(v) = crate::kanban::wait_verdict(&target, &mut watched, &cards) {
                    for line in crate::kanban::wait_report(&v, &cards) {
                        println!("{line}");
                    }
                    return v.code;
                }
            }
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            eprintln!("foreman kanban wait: timeout");
            return 2;
        }
        let interval = std::time::Duration::from_secs(2);
        sleep(deadline.map_or(interval, |d| {
            interval.min(d.saturating_duration_since(std::time::Instant::now()))
        }));
    }
}

/// Print the pipe reply (or the connection failure) the way all subcommands do.
/// History replies print line-per-line for agent readability; other ok replies
/// print as JSON (the open reply carries terminal/project ids the caller needs).
fn report(label: &str, res: std::io::Result<OpenReply>) -> i32 {
    match res {
        Ok(r) if r.ok => {
            if r.cells.is_some() || r.cursor.is_some() {
                // Structured snapshot (--attrs/--cursor): emit the whole reply as
                // JSON so the caller gets the cells/cursor payload, not just text.
                println!("{}", serde_json::to_string(&r).unwrap_or_default());
            } else if let Some(lines) = &r.history {
                for l in lines {
                    println!("{l}");
                }
            } else {
                println!("{}", serde_json::to_string(&r).unwrap_or_default());
            }
            0
        }
        Ok(r) => {
            eprintln!("{label}: {}", r.error.unwrap_or_default());
            1
        }
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            eprintln!(
                "{label}: foreman is running but its control pipe stayed busy for {}s — retry, or check for a wedged dispatch",
                CONNECT_TIMEOUT.as_secs()
            );
            1
        }
        Err(e) => {
            eprintln!("{label}: cannot reach foreman ({e}) — is it running?");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_now_is_post_only_and_v1_wire_compatible() {
        let v1 = r#"{"cmd":"chat","project":"p1","from":"t2","text":"hello","history":null}"#;
        let req: ChatRequest = serde_json::from_str(v1).unwrap();
        assert_eq!(req.now, None);
        assert_eq!(serde_json::to_string(&req).unwrap(), v1);
        let args = vec![
            "--now".into(),
            "--to".into(),
            "t3".into(),
            "--re".into(),
            "7".into(),
            "steer".into(),
        ];
        let req = parse_chat_args(&args, Some("p1".into()), Some("t2".into())).unwrap();
        assert_eq!(req.now, Some(true));
        assert_eq!(req.to, ["t3"]);
        assert_eq!(req.re, Some(7));
        let encoded = serde_json::to_string(&req).unwrap();
        assert!(encoded.contains(r#""now":true"#));
        assert_eq!(serde_json::from_str::<ChatRequest>(&encoded).unwrap(), req);
        let args = vec!["--now".into(), "--history".into()];
        assert!(
            parse_chat_args(&args, None, None)
                .unwrap_err()
                .contains("post-only")
        );
        let args = vec!["--".into(), "--now".into()];
        let req = parse_chat_args(&args, None, Some("t2".into())).unwrap();
        assert_eq!(req.now, None);
        assert_eq!(req.text.as_deref(), Some("--now"));
    }

    #[test]
    fn request_parses_with_optional_fields_missing() {
        let req: OpenRequest =
            serde_json::from_str(r#"{"cmd":"open","command":["claude","-p","fix tests"]}"#)
                .unwrap();
        assert_eq!(req.cmd, "open");
        assert_eq!(req.project, None);
        assert_eq!(req.command, vec!["claude", "-p", "fix tests"]);
        assert_eq!(req.on, None);
    }

    #[test]
    fn open_request_on_is_wire_compatible_with_v1() {
        // Without --on the request is byte-identical to v1…
        let req = parse_open_args(&s(&["--cwd", "C:\\x", "--", "claude"]), None).unwrap();
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"open","project":null,"cwd":"C:\\x","title":null,"command":["claude"]}"#
        );
        // …and with it the key rides along and round-trips.
        let req = parse_open_args(&s(&["--on", "desk", "--", "codex"]), None).unwrap();
        assert_eq!(req.on.as_deref(), Some("desk"));
        let json = serde_json::to_string(&req).unwrap();
        assert!(
            json.ends_with(r#""command":["codex"],"on":"desk"}"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<OpenRequest>(&json).unwrap(), req);
        assert!(parse_open_args(&s(&["--on"]), None).is_err());
    }

    #[test]
    fn remotes_lines_list_name_and_target() {
        use crate::remote::{Remote, RemoteShell};
        let r = |name: &str, target: &str| Remote {
            name: name.into(),
            target: target.into(),
            shell: RemoteShell::Posix,
            base: String::new(),
            dirs: Default::default(),
        };
        assert_eq!(
            remotes_lines(&[r("desk", "andy@desk"), r("box", "box-alias")]),
            vec!["desk  andy@desk", "box  box-alias"]
        );
        assert!(remotes_lines(&[])[0].starts_with("no remotes"));
        assert_eq!(client_main(&s(&["remotes", "--help"])), 0);
        assert_eq!(client_main(&s(&["remotes", "extra"])), 2);
    }

    #[test]
    fn reply_roundtrips_and_omits_none_fields() {
        let ok = OpenReply {
            ok: true,
            terminal: Some("t4".into()),
            project: Some("p1".into()),
            ..Default::default()
        };
        let s = serde_json::to_string(&ok).unwrap();
        assert!(!s.contains("error"));
        assert!(!s.contains("seq"));
        assert!(!s.contains("cells"));
        assert!(!s.contains("cursor"));
        assert_eq!(serde_json::from_str::<OpenReply>(&s).unwrap(), ok);
        assert_eq!(OpenReply::err("boom").error.as_deref(), Some("boom"));
    }

    #[test]
    fn open_reply_id_is_wire_compatible_with_v1() {
        // unset id serializes away (byte-identical to v1)…
        let ok = OpenReply {
            ok: true,
            ..Default::default()
        };
        assert!(!serde_json::to_string(&ok).unwrap().contains("\"id\""));
        // …and a v1 reply without the key still parses.
        let r: OpenReply = serde_json::from_str(r#"{"ok":true}"#).unwrap();
        assert_eq!(r.id, None);
    }

    #[test]
    fn kanban_wait_host_errors_never_mean_a_card_needs_a_human() {
        for error in [
            "foreman did not respond",
            "foreman: control server busy",
            "project has no working directory",
        ] {
            let code = kanban_wait_with(
                None,
                crate::kanban::WaitTarget::Any,
                Some(0),
                |_| Ok(OpenReply::err(error)),
                |_| panic!("deadline already elapsed"),
            );
            assert_eq!(code, 2, "{error}");
        }
    }

    fn assignment_reply(integration: Option<&str>) -> OpenReply {
        let snapshot = crate::assignments::Snapshot {
            id: "run".into(),
            generation: 1,
            revision: 3,
            note: String::new(),
            outcome: crate::assignments::Outcome::Waiting,
            current: Some("a1".into()),
            branch: Some("card/a1".into()),
            brief: None,
            scope: Vec::new(),
            next: String::new(),
            integration: integration.map(str::to_string),
            recovery: None,
        };
        OpenReply {
            ok: true,
            history: Some(vec![serde_json::to_string(&snapshot).unwrap()]),
            ..Default::default()
        }
    }

    #[test]
    fn assignment_wait_retries_busy_replies_until_integration_settles() {
        let replies = [
            OpenReply::err("assignment service busy; retry the same request id"),
            OpenReply::err("foreman: control server busy"),
            OpenReply::err("foreman did not respond"),
            assignment_reply(Some("queued")),
            assignment_reply(None),
        ];
        let mut polls = 0;
        let last = assignment_wait_with(
            &KanbanRequest::default(),
            1800,
            |_| {
                polls += 1;
                Ok(replies[polls - 1].clone())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(polls, replies.len());
        assert_eq!(last, replies[4]);
        // A real refusal still ends the wait at once.
        let refused = assignment_wait_with(
            &KanbanRequest::default(),
            1800,
            |_| {
                Ok(OpenReply::err(
                    "assignment belongs to another project board",
                ))
            },
            |_| panic!("a refusal is final"),
        )
        .unwrap();
        assert!(!refused.ok);
    }

    #[test]
    fn assignment_wait_backs_off_and_honors_its_deadline() {
        let mut polls = 0;
        let mut sleeps = Vec::new();
        let last = assignment_wait_with(
            &KanbanRequest::default(),
            60,
            |_| {
                polls += 1;
                assert!(polls < 200, "the wait must not spin");
                Ok(assignment_reply(Some("integrating")))
            },
            |delay| sleeps.push(delay),
        )
        .unwrap();
        assert_eq!(last, assignment_reply(Some("integrating")));
        let ms = |d: &std::time::Duration| d.as_millis();
        assert_eq!(ms(&sleeps[0]), 500);
        assert!(ms(&sleeps[3]) > ms(&sleeps[0]), "{sleeps:?}");
        assert!(sleeps.iter().all(|d| ms(d) <= 5000), "{sleeps:?}");
        let waited: u128 = sleeps.iter().map(ms).sum();
        assert!((60_000..65_000).contains(&waited), "{waited}");
    }

    #[test]
    fn kanban_wait_retries_transient_host_replies() {
        for error in ["foreman did not respond", "foreman: control server busy"] {
            let mut polls = 0;
            let code = kanban_wait_with(
                None,
                crate::kanban::WaitTarget::Any,
                None,
                |_| {
                    polls += 1;
                    Ok(OpenReply::err(if polls == 1 {
                        error
                    } else {
                        "project has no working directory"
                    }))
                },
                |_| {},
            );
            assert_eq!(polls, 2, "{error}");
            assert_eq!(code, 2);
        }
    }

    #[test]
    fn kanban_wait_asks_for_shipped_cards_so_a_cut_between_polls_still_reads_done() {
        // Regression: a bare `list` hides shipped cards, so a card Cut while
        // a waiter watched it disappeared from the reply and `wait_verdict`
        // called it removed (exit 1) instead of Done (exit 0).
        let mut card = crate::kanban::Card::new(
            "abc123".into(),
            "shipped between polls".into(),
            None,
            "2026-09-16T00:00:00Z".into(),
        );
        card.state = crate::kanban::CardState::Done;
        card.shipped = Some(crate::kanban::Shipped {
            name: "v1".into(),
            at: "2026-09-16T01:00:00Z".into(),
            commits: Vec::new(),
        });
        let line = crate::kanban::CardLine {
            card,
            orphaned: false,
            worktree_status: None,
            integration: None,
        };
        let mut polls = 0;
        let code = kanban_wait_with(
            None,
            crate::kanban::WaitTarget::Id("abc123".into()),
            None,
            |req| {
                polls += 1;
                assert!(req.all, "the wait poll must include shipped cards");
                assert!(req.json);
                Ok(OpenReply {
                    ok: true,
                    history: Some(vec![line.json_line()]),
                    ..Default::default()
                })
            },
            |_| panic!("the first poll already decides"),
        );
        assert_eq!(polls, 1);
        assert_eq!(code, 0);
    }

    #[test]
    fn kanban_request_wire_roundtrips_and_omits_unset_fields() {
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "list".into(),
            ..Default::default()
        };
        let j = serde_json::to_string(&req).unwrap();
        assert!(
            !j.contains("\"id\"")
                && !j.contains("\"title\"")
                && !j.contains("\"json\"")
                && !j.contains("\"name\"")
                && !j.contains("\"all\"")
        );
        let back: KanbanRequest = serde_json::from_str(&j).unwrap();
        assert_eq!(back, req);
        // A v1 request (no `name`, no `all`) still parses.
        let v1: KanbanRequest =
            serde_json::from_str(r#"{"cmd":"kanban","action":"list"}"#).unwrap();
        assert_eq!(v1, req);
    }

    #[test]
    fn assignment_cli_release_requires_the_owner_generation_and_revision() {
        let parse = |extra: &[&str]| {
            let args: Vec<String> = [
                "assignment",
                "release",
                "--id",
                "run-1",
                "--request-id",
                "release-1",
                "--provider",
                "claude",
                "--session",
                "session-1",
            ]
            .iter()
            .chain(extra)
            .map(|s| s.to_string())
            .collect();
            parse_kanban_args(&args, Some("p1".into()), Some("t1".into()))
        };
        assert!(parse(&[]).is_err());
        let Ok(KanbanAction::Request(request)) = parse(&["--generation", "2", "--revision", "7"])
        else {
            panic!("expected request")
        };
        let release = request.assignment.unwrap();
        assert_eq!(release.operation, "release");
        assert_eq!((release.generation, release.revision), (Some(2), Some(7)));
    }

    #[test]
    fn assignment_cli_requires_retry_identity_and_preserves_legacy_wire() {
        let args: Vec<String> = [
            "assignment",
            "begin",
            "--id",
            "run-1",
            "--request-id",
            "begin-1",
            "--provider",
            "codex",
            "--session",
            "session-1",
            "--cards",
            "a,b",
            "--target",
            "main",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let KanbanAction::Request(request) =
            parse_kanban_args(&args, Some("p1".into()), Some("t1".into())).unwrap()
        else {
            panic!("expected request")
        };
        let assignment = request.assignment.as_ref().unwrap();
        assert_eq!(assignment.operation, "begin");
        assert_eq!(assignment.cards, vec!["a", "b"]);
        assert_eq!(assignment.request_id, "begin-1");
        let wire = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<KanbanRequest>(&wire).unwrap(),
            request
        );
        let legacy: KanbanRequest =
            serde_json::from_str(r#"{"cmd":"kanban","action":"list"}"#).unwrap();
        assert!(legacy.assignment.is_none());
        assert_eq!(
            serde_json::to_string(&legacy).unwrap(),
            r#"{"cmd":"kanban","action":"list"}"#
        );
        assert!(
            parse_kanban_args(
                &["assignment".into(), "continue".into()],
                Some("p1".into()),
                Some("t1".into())
            )
            .is_err()
        );
    }

    #[test]
    fn assignment_wait_is_bounded_and_does_not_require_mutation_identity() {
        let args = s(&[
            "assignment",
            "wait",
            "--id",
            "run-1",
            "--provider",
            "codex",
            "--session",
            "session",
            "--timeout",
            "30",
        ]);
        assert!(parse_kanban_args(&args, Some("p1".into()), Some("t1".into())).is_ok());
    }

    #[test]
    fn client_pipe_prefers_injected_name_and_falls_back_when_blank_or_unset() {
        assert_eq!(
            pipe_for(Some("foreman-ctl-7-42".into())),
            "foreman-ctl-7-42"
        );
        assert_eq!(pipe_for(None), PIPE);
        assert_eq!(pipe_for(Some("  ".into())), PIPE);
    }

    #[test]
    fn instance_pipe_is_stable_within_the_process_and_never_the_shared_name() {
        assert!(instance_pipe().starts_with("foreman-ctl-"));
        assert_eq!(instance_pipe(), instance_pipe());
        assert_ne!(instance_pipe(), PIPE);
    }

    #[test]
    fn stale_host_unknown_cmd_error_gains_a_restart_hint_others_pass_through() {
        let hinted = kanban_stale_host_hint("unknown cmd: kanban".into());
        assert!(hinted.starts_with("unknown cmd: kanban"));
        assert!(hinted.contains("restart it on the current build"));
        // Any other server error is real and not ours to editorialize.
        assert_eq!(
            kanban_stale_host_hint("no such card: x".into()),
            "no such card: x"
        );
    }

    #[test]
    fn parse_kanban_args_add_joins_title_words_and_takes_body() {
        let req = match parse_kanban_args(
            &s(&["add", "fix", "resize", "flicker", "--body", "detail"]),
            Some("p1".into()),
            None,
        )
        .unwrap()
        {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.action, "add");
        assert_eq!(req.title.as_deref(), Some("fix resize flicker"));
        assert_eq!(req.body.as_deref(), Some("detail"));
        assert_eq!(req.project.as_deref(), Some("p1"));
    }

    #[test]
    fn parse_kanban_args_add_rejects_empty_title() {
        assert!(parse_kanban_args(&s(&["add"]), None, None).is_err());
        assert!(parse_kanban_args(&s(&["add", "--body", "x"]), None, None).is_err());
    }

    #[test]
    fn parse_kanban_args_edit_takes_title_and_or_body() {
        let req = match parse_kanban_args(
            &s(&["edit", "a1", "--title", "new title", "--body", "new body"]),
            Some("p1".into()),
            None,
        )
        .unwrap()
        {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.action, "edit");
        assert_eq!(req.id.as_deref(), Some("a1"));
        assert_eq!(req.title.as_deref(), Some("new title"));
        assert_eq!(req.body.as_deref(), Some("new body"));
        assert_eq!(req.project.as_deref(), Some("p1"));

        let req =
            match parse_kanban_args(&s(&["edit", "a1", "--title", "only"]), None, None).unwrap() {
                KanbanAction::Request(r) => r,
                _ => panic!("expected a request"),
            };
        assert_eq!(req.title.as_deref(), Some("only"));
        assert!(req.body.is_none());

        let e = parse_kanban_args(&s(&["edit", "a1"]), None, None).unwrap_err();
        assert!(e.contains("--title") && e.contains("--body"), "{e}");
        let e = parse_kanban_args(&s(&["edit", "a1", "--title", "  "]), None, None).unwrap_err();
        assert!(e.contains("title"), "{e}");
        assert!(parse_kanban_args(&s(&["edit", "--title", "x"]), None, None).is_err());
    }

    #[test]
    fn parse_kanban_args_list_one_card_by_id() {
        let req = match parse_kanban_args(&s(&["list", "a3f8k2", "--json"]), None, None).unwrap() {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.id.as_deref(), Some("a3f8k2"));
        assert!(req.json);
        // An id names one card in any state or Version; the board filters
        // would silently contradict it.
        for extra in [&["--state", "done"][..], &["--shipped", "v1"], &["--all"]] {
            let mut args = vec!["list", "a3f8k2"];
            args.extend_from_slice(extra);
            assert!(
                parse_kanban_args(&s(&args), None, None).is_err(),
                "{extra:?}"
            );
        }
        assert!(parse_kanban_args(&s(&["list", "a1", "b2"]), None, None).is_err());
        // The id rides the existing optional field: v1 list stays minimal.
        let j = serde_json::to_string(&req).unwrap();
        assert_eq!(
            j,
            r#"{"cmd":"kanban","action":"list","id":"a3f8k2","json":true}"#
        );
    }

    #[test]
    fn parse_kanban_args_list_happy_path_and_bad_state() {
        let req = match parse_kanban_args(&s(&["list", "--state", "blocked", "--json"]), None, None)
            .unwrap()
        {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.action, "list");
        assert_eq!(req.state.as_deref(), Some("blocked"));
        assert!(req.json);
        let e = parse_kanban_args(&s(&["list", "--state", "bogus"]), None, None).unwrap_err();
        assert!(e.contains("bogus"), "{e}");
    }

    #[test]
    fn parse_kanban_args_cut_and_uncut_take_one_name() {
        for verb in ["cut", "uncut"] {
            let req =
                match parse_kanban_args(&s(&[verb, "v0.5.0"]), Some("p1".into()), None).unwrap() {
                    KanbanAction::Request(r) => r,
                    _ => panic!("expected a request"),
                };
            assert_eq!(req.action, verb);
            assert_eq!(req.name.as_deref(), Some("v0.5.0"));
            assert_eq!(req.project.as_deref(), Some("p1"));
            let e = parse_kanban_args(&s(&[verb]), None, None).unwrap_err();
            assert!(e.contains("<name>"), "{e}");
            let e = parse_kanban_args(&s(&[verb, "a", "b"]), None, None).unwrap_err();
            assert!(e.contains("unexpected"), "{e}");
        }
    }

    #[test]
    fn parse_kanban_args_list_shipped_and_all_rules() {
        let req = match parse_kanban_args(&s(&["list", "--shipped", "v1", "--json"]), None, None)
            .unwrap()
        {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.name.as_deref(), Some("v1"));
        assert!(req.json && !req.all);
        // --state done with --shipped is redundant but legal
        assert!(
            parse_kanban_args(
                &s(&["list", "--shipped", "v1", "--state", "done"]),
                None,
                None
            )
            .is_ok()
        );
        let e = parse_kanban_args(
            &s(&["list", "--shipped", "v1", "--state", "backlog"]),
            None,
            None,
        )
        .unwrap_err();
        assert!(e.contains("--shipped"), "{e}");
        let req = match parse_kanban_args(&s(&["list", "--all"]), None, None).unwrap() {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert!(req.all && req.name.is_none());
        let e =
            parse_kanban_args(&s(&["list", "--all", "--shipped", "v1"]), None, None).unwrap_err();
        assert!(e.contains("--all"), "{e}");
        let e =
            parse_kanban_args(&s(&["list", "--all", "--state", "done"]), None, None).unwrap_err();
        assert!(e.contains("--all"), "{e}");
        let e = parse_kanban_args(&s(&["list", "--shipped"]), None, None).unwrap_err();
        assert!(e.contains("needs a value"), "{e}");
    }

    #[test]
    fn parse_kanban_args_start_requires_self_terminal() {
        let req =
            match parse_kanban_args(&s(&["start", "a1"]), Some("p1".into()), Some("t4".into()))
                .unwrap()
            {
                KanbanAction::Request(r) => r,
                _ => panic!("expected a request"),
            };
        assert_eq!(req.action, "start");
        assert_eq!(req.id.as_deref(), Some("a1"));
        assert_eq!(req.from.as_deref(), Some("t4"));
        let e = parse_kanban_args(&s(&["start", "a1"]), None, None).unwrap_err();
        assert!(e.contains("FOREMAN_TERMINAL_ID"), "{e}");
    }

    #[test]
    fn parse_kanban_args_done_and_rm_take_one_id() {
        let req = match parse_kanban_args(&s(&["done", "a1"]), None, None).unwrap() {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.action, "done");
        assert_eq!(req.id.as_deref(), Some("a1"));

        let req = match parse_kanban_args(&s(&["rm", "a1"]), None, None).unwrap() {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.action, "rm");
        assert_eq!(req.id.as_deref(), Some("a1"));

        assert!(parse_kanban_args(&s(&["done"]), None, None).is_err());
    }

    #[test]
    fn parse_kanban_args_block_demands_a_reason() {
        let req = match parse_kanban_args(&s(&["block", "a1", "--reason", "waiting"]), None, None)
            .unwrap()
        {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert_eq!(req.action, "block");
        assert_eq!(req.reason.as_deref(), Some("waiting"));
        let e = parse_kanban_args(&s(&["block", "a1"]), None, None).unwrap_err();
        assert!(e.contains("--reason"), "{e}");
        let e = parse_kanban_args(&s(&["block", "a1", "--reason", ""]), None, None).unwrap_err();
        assert!(e.contains("--reason"), "{e}");
    }

    #[test]
    fn parse_kanban_args_wait_needs_exactly_one_of_id_or_any() {
        let target =
            match parse_kanban_args(&s(&["wait", "a1", "--timeout", "30"]), None, None).unwrap() {
                KanbanAction::Wait {
                    target, timeout, ..
                } => {
                    assert_eq!(timeout, Some(30));
                    target
                }
                _ => panic!("expected a wait"),
            };
        assert_eq!(target, crate::kanban::WaitTarget::Id("a1".into()));

        let target = match parse_kanban_args(&s(&["wait", "--any"]), None, None).unwrap() {
            KanbanAction::Wait { target, .. } => target,
            _ => panic!("expected a wait"),
        };
        assert_eq!(target, crate::kanban::WaitTarget::Any);

        assert!(parse_kanban_args(&s(&["wait", "a1", "a2"]), None, None).is_err());
        assert!(parse_kanban_args(&s(&["wait"]), None, None).is_err());
    }

    #[test]
    fn parse_kanban_args_wait_any_with_ids_waits_on_exactly_those_cards() {
        let target =
            match parse_kanban_args(&s(&["wait", "--any", "a1", "b2"]), None, None).unwrap() {
                KanbanAction::Wait { target, .. } => target,
                _ => panic!("expected a wait"),
            };
        assert_eq!(
            target,
            crate::kanban::WaitTarget::AnyOf(vec!["a1".into(), "b2".into()])
        );
        // ids may come before --any too
        let target = match parse_kanban_args(&s(&["wait", "a1", "--any"]), None, None).unwrap() {
            KanbanAction::Wait { target, .. } => target,
            _ => panic!("expected a wait"),
        };
        assert_eq!(target, crate::kanban::WaitTarget::AnyOf(vec!["a1".into()]));
    }

    #[test]
    fn parse_kanban_args_rejects_unknown_action_and_flags() {
        let e = parse_kanban_args(&s(&["bogus"]), None, None).unwrap_err();
        assert!(e.contains("bogus"), "{e}");
        let e = parse_kanban_args(&s(&["list", "--nope"]), None, None).unwrap_err();
        assert!(e.contains("--nope"), "{e}");
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn help_prints_and_exits_zero_everywhere() {
        // top level: --help / -h / help
        assert_eq!(client_main(&s(&["--help"])), 0);
        assert_eq!(client_main(&s(&["-h"])), 0);
        assert_eq!(client_main(&s(&["help"])), 0);
        // per verb, first argument — must work OUTSIDE a foreman terminal
        // (no FOREMAN_* env), so the check precedes env reads and parsing
        assert_eq!(client_main(&s(&["open", "--help"])), 0);
        assert_eq!(client_main(&s(&["open", "-h"])), 0);
        assert_eq!(client_main(&s(&["chat", "--help"])), 0);
        assert_eq!(client_main(&s(&["chat", "-h"])), 0);
        assert_eq!(client_main(&s(&["status", "--help"])), 0);
        assert_eq!(client_main(&s(&["status", "-h"])), 0);
        assert_eq!(client_main(&s(&["close", "--help"])), 0);
        assert_eq!(client_main(&s(&["close", "-h"])), 0);
        assert_eq!(client_main(&s(&["send", "--help"])), 0);
        assert_eq!(client_main(&s(&["send", "-h"])), 0);
        assert_eq!(client_main(&s(&["snapshot", "--help"])), 0);
        assert_eq!(client_main(&s(&["snapshot", "-h"])), 0);
        assert_eq!(client_main(&s(&["kanban", "--help"])), 0);
        assert_eq!(client_main(&s(&["kanban", "-h"])), 0);
        assert_eq!(client_main(&s(&["reconnect", "--help"])), 0);
        assert_eq!(client_main(&s(&["reconnect", "-h"])), 0);
        assert_eq!(
            client_main(&s(&["reconnect"])),
            2,
            "no terminal: bad arguments"
        );
        assert_eq!(client_main(&s(&["deliver", "--help"])), 0);
        assert_eq!(client_main(&s(&["deliver", "-h"])), 0);
        assert_eq!(
            client_main(&s(&["deliver"])),
            2,
            "no terminal: bad arguments"
        );
    }

    #[test]
    fn parse_close_args_resolves_self_from_env() {
        // bare close = self-close: both env vars required
        let req = parse_close_args(&s(&[]), Some("p1".into()), Some("t4".into())).unwrap();
        assert_eq!(req.terminals, vec!["t4"]);
        assert_eq!(req.project.as_deref(), Some("p1"));
        // missing project env: refuse (tN is only unique within its project)
        let e = parse_close_args(&s(&[]), None, Some("t4".into())).unwrap_err();
        assert!(e.contains("FOREMAN_PROJECT_ID"), "{e}");
        // missing terminal env: refuse
        let e = parse_close_args(&s(&[]), Some("p1".into()), None).unwrap_err();
        assert!(e.contains("FOREMAN_TERMINAL_ID"), "{e}");
        // bare close with an explicit --project is a client error
        assert!(
            parse_close_args(
                &s(&["--project", "p2"]),
                Some("p1".into()),
                Some("t4".into())
            )
            .is_err()
        );
    }

    #[test]
    fn parse_close_args_collects_ids_and_project() {
        let req =
            parse_close_args(&s(&["t3", "t5"]), Some("p1".into()), Some("t4".into())).unwrap();
        assert_eq!(req.terminals, vec!["t3", "t5"]);
        assert_eq!(req.project.as_deref(), Some("p1"));
        // explicit --project beats the env default
        let req = parse_close_args(
            &s(&["--project", "p2", "t3"]),
            Some("p1".into()),
            Some("t4".into()),
        )
        .unwrap();
        assert_eq!(req.project.as_deref(), Some("p2"));
        // ids with no env at all: ok, server resolves the focused project
        let req = parse_close_args(&s(&["t3"]), None, None).unwrap();
        assert_eq!(req.project, None);
        assert_eq!(req.terminals, vec!["t3"]);
    }

    #[test]
    fn parse_close_args_rejects_bad_input() {
        let e = parse_close_args(&s(&["bogus"]), None, None).unwrap_err();
        assert!(e.contains("bogus"), "{e}");
        let e = parse_close_args(&s(&["t"]), None, None).unwrap_err();
        assert!(e.contains("bad terminal id: t "), "{e}");
        assert!(parse_close_args(&s(&["--project"]), None, None).is_err());
        let e = parse_close_args(&s(&["--nope", "t3"]), None, None).unwrap_err();
        assert!(e.contains("--nope"), "{e}");
    }

    #[test]
    fn close_request_wire_roundtrips() {
        let req = CloseRequest {
            cmd: "close".into(),
            project: Some("p1".into()),
            terminals: vec!["t3".into()],
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""terminals":["t3"]"#), "{json}");
        let back: CloseRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn close_pipe_roundtrip() {
        let pipe = format!("foreman-test-close-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Close(req, reply, _) => {
                    assert_eq!(req.terminals, vec!["t3"]);
                    let _ = reply.send(OpenReply {
                        ok: true,
                        project: Some("p1".into()),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Close"),
            }
        });
        let req = CloseRequest {
            cmd: "close".into(),
            project: None,
            terminals: vec!["t3".into()],
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let reply = reply.expect("no reply");
        assert!(reply.ok);
        assert_eq!(reply.project.as_deref(), Some("p1"));
    }

    #[test]
    fn kanban_pipe_roundtrip() {
        let pipe = format!("foreman-test-kanban-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Kanban(req, reply, _) => {
                    assert_eq!(req.action, "add");
                    assert_eq!(req.title.as_deref(), Some("fix resize flicker"));
                    let _ = reply.send(OpenReply {
                        ok: true,
                        id: Some("a3f8k2".into()),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Kanban"),
            }
        });
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "add".into(),
            title: Some("fix resize flicker".into()),
            ..Default::default()
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let reply = reply.expect("no reply");
        assert!(reply.ok);
        assert_eq!(reply.id.as_deref(), Some("a3f8k2"));
    }

    #[test]
    fn assignment_pipe_roundtrip_preserves_retry_and_owner_fields() {
        let pipe = format!("foreman-test-assignment-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let server = pipe.clone();
        std::thread::spawn(move || serve(&server, tx, eframe::egui::Context::default()));
        let command = crate::assignments::Command {
            operation: "continue".into(),
            id: "sequence".into(),
            request_id: "retry-1".into(),
            provider: "codex".into(),
            session: "session".into(),
            caller_pid: std::process::id(),
            generation: Some(2),
            revision: Some(8),
            ..Default::default()
        };
        let expected = command.clone();
        let handler = std::thread::spawn(move || {
            let CtrlMsg::Kanban(req, reply, _) =
                rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap()
            else {
                panic!("assignment request")
            };
            assert_eq!(req.assignment, Some(expected));
            reply
                .send(OpenReply {
                    ok: true,
                    history: Some(vec!["{\"outcome\":\"waiting\"}".into()]),
                    ..Default::default()
                })
                .unwrap();
        });
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "assignment".into(),
            assignment: Some(command),
            project: Some("p1".into()),
            from: Some("t1".into()),
            ..Default::default()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let reply = loop {
            match request(&pipe, &req) {
                Ok(reply) => break reply,
                Err(error) => {
                    assert!(std::time::Instant::now() < deadline, "{error}");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        };
        assert!(reply.ok);
        assert_eq!(reply.history.unwrap(), vec!["{\"outcome\":\"waiting\"}"]);
        handler.join().unwrap();
    }

    #[test]
    fn listen_retry_wins_the_pipe_after_the_holder_exits() {
        let pipe = format!("foreman-test-retry-{}", std::process::id());
        let name = pipe.clone().to_ns_name::<GenericNamespaced>().unwrap();
        let holder = ListenerOptions::new().name(name).create_sync().unwrap();
        let p2 = pipe.clone();
        let t = std::thread::spawn(move || {
            let name = p2.to_ns_name::<GenericNamespaced>().unwrap();
            listen_retry(name, 20, std::time::Duration::from_millis(50)).is_some()
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(holder);
        assert!(
            t.join().unwrap(),
            "retry must acquire the pipe once the holder is gone"
        );
    }

    #[test]
    fn listen_retry_gives_up_when_the_pipe_stays_held() {
        let pipe = format!("foreman-test-retry-held-{}", std::process::id());
        let name = pipe.clone().to_ns_name::<GenericNamespaced>().unwrap();
        let _holder = ListenerOptions::new().name(name).create_sync().unwrap();
        let name2 = pipe.to_ns_name::<GenericNamespaced>().unwrap();
        assert!(listen_retry(name2, 3, std::time::Duration::from_millis(20)).is_none());
    }

    #[test]
    fn parse_status_args_accepts_optional_project() {
        // bare status = ALL projects, no env/focused fallback
        let req = parse_status_args(&s(&[])).unwrap();
        assert_eq!(req.project, None);
        let req = parse_status_args(&s(&["--project", "p2"])).unwrap();
        assert_eq!(req.project.as_deref(), Some("p2"));
        // flag without value
        assert!(parse_status_args(&s(&["--project"])).is_err());
        // stray positional names the token
        let e = parse_status_args(&s(&["p1"])).unwrap_err();
        assert!(e.contains("p1"), "{e}");
        // unknown flag
        assert!(parse_status_args(&s(&["--nope"])).is_err());
    }

    #[test]
    fn status_request_wire_roundtrips() {
        let req: StatusRequest = serde_json::from_str(r#"{"cmd":"status"}"#).unwrap();
        assert_eq!(req.cmd, "status");
        assert_eq!(req.project, None);
        let req = StatusRequest {
            cmd: "status".into(),
            project: Some("p2".into()),
            json: false,
            no_cwd: false,
        };
        let back: StatusRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn status_request_json_is_wire_compatible_with_v1() {
        let plain = StatusRequest {
            cmd: "status".into(),
            project: None,
            json: false,
            no_cwd: false,
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"cmd":"status","project":null}"#,
            "an unset --json must stay off the wire"
        );
        let v1: StatusRequest = serde_json::from_str(r#"{"cmd":"status","project":null}"#).unwrap();
        assert!(!v1.json);
        let req = parse_status_args(&s(&["--json", "--project", "p2"])).unwrap();
        assert!(req.json);
        assert_eq!(req.project.as_deref(), Some("p2"));
    }

    #[test]
    fn status_terminal_line_omits_unknown_fields() {
        let line = StatusTerminalLine {
            project: "p1".into(),
            terminal: "t3".into(),
            title: "cmd".into(),
            agent: None,
            state: "running".into(),
            exit_code: None,
            chat: false,
            placement: "front".into(),
            ready: true,
            agent_state: None,
            agent_state_untrusted: None,
            remote: None,
            disconnected: false,
            chat_held: false,
        };
        let json = serde_json::to_string(&line).unwrap();
        for absent in [
            "agent",
            "exit_code",
            "agent_state",
            "agent_state_untrusted",
            "remote",
            "disconnected",
            "chat_held",
        ] {
            assert!(!json.contains(&format!("\"{absent}\"")), "{json}");
        }
        // The untrusted reason is its own field: `agent_state` keeps its
        // three values for readers that predate it.
        let untrusted = StatusTerminalLine {
            agent_state_untrusted: Some(UNTRUSTED_SHARED_DAEMON.into()),
            ..line.clone()
        };
        let json_untrusted = serde_json::to_string(&untrusted).unwrap();
        assert!(
            json_untrusted.contains(r#""agent_state_untrusted":"codex_shared_daemon""#)
                && !json_untrusted.contains(r#""agent_state":"#),
            "{json_untrusted}"
        );
        assert_eq!(
            serde_json::from_str::<StatusTerminalLine>(&json).unwrap(),
            line
        );
    }

    #[test]
    fn status_terminal_line_disconnected_is_wire_compatible() {
        // A line from a build before the field parses, as connected.
        let old = r#"{"project":"p1","terminal":"t3","title":"w","state":"exited","exit_code":255,"chat":true,"placement":"front","ready":true,"remote":"desk"}"#;
        let line: StatusTerminalLine = serde_json::from_str(old).unwrap();
        assert!(!line.disconnected);
        // A disconnected Session keeps every existing field as it was and
        // only adds the flag.
        let down = StatusTerminalLine {
            disconnected: true,
            ..line.clone()
        };
        let json = serde_json::to_string(&down).unwrap();
        assert_eq!(
            json,
            old.trim_end_matches('}').to_string() + r#","disconnected":true}"#
        );
        assert_eq!(serde_json::to_string(&line).unwrap(), old);
    }

    #[test]
    fn status_terminal_line_chat_held_is_wire_compatible() {
        // A line from a build before the field parses as not held, and a
        // Session that holds nothing serializes byte for byte as before.
        let old = r#"{"project":"p1","terminal":"t3","title":"w","agent":"claude","state":"running","chat":true,"placement":"front","ready":true,"remote":"desk"}"#;
        let line: StatusTerminalLine = serde_json::from_str(old).unwrap();
        assert!(!line.chat_held);
        assert_eq!(serde_json::to_string(&line).unwrap(), old);
        let held = StatusTerminalLine {
            chat_held: true,
            ..line
        };
        assert_eq!(
            serde_json::to_string(&held).unwrap(),
            old.trim_end_matches('}').to_string() + r#","chat_held":true}"#
        );
    }

    #[test]
    fn status_pipe_roundtrip() {
        let pipe = format!("foreman-test-status-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Status(req, reply, _) => {
                    assert_eq!(req.project, None);
                    let _ = reply.send(OpenReply {
                        ok: true,
                        history: Some(vec!["p1  proj  -".into()]),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Status"),
            }
        });
        let req = StatusRequest {
            cmd: "status".into(),
            project: None,
            json: false,
            no_cwd: false,
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let reply = reply.expect("no reply");
        assert!(reply.ok);
        assert_eq!(
            reply.history.as_deref(),
            Some(&["p1  proj  -".to_string()][..])
        );
    }

    #[test]
    fn help_is_not_swallowed_as_message_text() {
        // a message that IS "--help" still posts via the -- escape
        let req = parse_chat_args(&s(&["--", "--help"]), None, Some("t2".into())).unwrap();
        assert_eq!(req.text.as_deref(), Some("--help"));
    }

    #[test]
    fn parse_full_flags() {
        let req = parse_open_args(
            &s(&[
                "--project",
                "p2",
                "--title",
                "agent · t",
                "--cwd",
                "H:\\x",
                "--",
                "claude",
                "-p",
                "task",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(req.project.as_deref(), Some("p2"));
        assert_eq!(req.title.as_deref(), Some("agent · t"));
        assert_eq!(req.cwd.as_deref(), Some("H:\\x"));
        assert_eq!(req.command, vec!["claude", "-p", "task"]);
    }

    #[test]
    fn parse_defaults_project_from_env_value() {
        let req = parse_open_args(&s(&["--", "cmd.exe"]), Some("p7".into())).unwrap();
        assert_eq!(req.project.as_deref(), Some("p7"));
        // explicit flag beats the default
        let req =
            parse_open_args(&s(&["--project", "p1", "--", "cmd.exe"]), Some("p7".into())).unwrap();
        assert_eq!(req.project.as_deref(), Some("p1"));
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(parse_open_args(&s(&["--title"]), None).is_err()); // flag without value
        assert!(parse_open_args(&s(&["--", ""]), None).is_ok()); // empty word is server's problem
        assert!(parse_open_args(&s(&["--"]), None).is_err()); // no command
        assert!(parse_open_args(&s(&["claude"]), None).is_err()); // missing --
        assert!(parse_open_args(&s(&["--nope", "--", "x"]), None).is_err());
    }

    #[test]
    fn request_to_missing_pipe_fails_fast() {
        // No pipe with this name exists: the client must error immediately
        // (ERROR_FILE_NOT_FOUND), not sit out the busy-pipe connect deadline.
        let req = OpenRequest {
            cmd: "open".into(),
            project: None,
            cwd: None,
            title: None,
            command: vec!["x".into()],
            on: None,
        };
        let t0 = std::time::Instant::now();
        let r = request(
            &format!("foreman-test-missing-{}", std::process::id()),
            &req,
        );
        assert!(r.is_err());
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "missing pipe must fail fast, not wait CONNECT_TIMEOUT"
        );
    }

    #[test]
    fn unknown_verb_is_rejected() {
        let pipe = format!("foreman-test-verb-{}", std::process::id());
        let (tx, _rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        let req = OpenRequest {
            cmd: "frobnicate".into(),
            project: None,
            cwd: None,
            title: None,
            command: vec!["x".into()],
            on: None,
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let reply = reply.expect("no reply");
        assert!(!reply.ok);
        assert!(reply.error.unwrap().contains("unknown cmd: frobnicate"));
    }

    #[test]
    fn pipe_roundtrip() {
        // Unique name so parallel test runs / a live foreman don't collide.
        let pipe = format!("foreman-test-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        // Fake GUI thread: answer the first request.
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Open(req, reply, sent) => {
                    assert_eq!(req.command, vec!["cmd.exe", "/c", "echo hi"]);
                    assert!(
                        sent.elapsed() < REPLY_TIMEOUT,
                        "server stamps requests when queued"
                    );
                    let _ = reply.send(OpenReply {
                        ok: true,
                        terminal: Some("t9".into()),
                        project: Some("p1".into()),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Open"),
            }
        });
        let req = OpenRequest {
            cmd: "open".into(),
            project: None,
            cwd: None,
            title: None,
            command: vec!["cmd.exe".into(), "/c".into(), "echo hi".into()],
            on: None,
        };
        // Retry while the listener binds (no sleep-and-hope).
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let reply = reply.expect("no reply from pipe server");
        assert!(reply.ok);
        assert_eq!(reply.terminal.as_deref(), Some("t9"));
    }

    #[test]
    fn chat_request_roundtrips_and_reply_omits_empty_history() {
        let req: ChatRequest = serde_json::from_str(
            r#"{"cmd":"chat","project":"p1","from":"t2","text":"taking the parser"}"#,
        )
        .unwrap();
        assert_eq!(req.from.as_deref(), Some("t2"));
        assert_eq!(req.text.as_deref(), Some("taking the parser"));
        assert_eq!(req.history, None);
        let s = serde_json::to_string(&req).unwrap();
        assert_eq!(serde_json::from_str::<ChatRequest>(&s).unwrap(), req);

        // ok-reply without history must not serialize the field
        let ok = OpenReply {
            ok: true,
            ..Default::default()
        };
        assert!(!serde_json::to_string(&ok).unwrap().contains("history"));
        // history reply roundtrips
        let h = OpenReply {
            ok: true,
            history: Some(vec!["#1 t2: hi".into()]),
            ..Default::default()
        };
        let s = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<OpenReply>(&s).unwrap(), h);
    }

    #[test]
    fn parse_chat_args_builds_post_and_history() {
        // post: trailing words join into one message
        let req = parse_chat_args(
            &s(&["taking", "the", "parser"]),
            Some("p1".into()),
            Some("t2".into()),
        )
        .unwrap();
        assert_eq!(req.project.as_deref(), Some("p1"));
        assert_eq!(req.from.as_deref(), Some("t2"));
        assert_eq!(req.text.as_deref(), Some("taking the parser"));
        assert_eq!(req.history, None);
        // history with explicit N
        let req = parse_chat_args(&s(&["--history", "5"]), None, Some("t2".into())).unwrap();
        assert_eq!(req.history, Some(5));
        assert_eq!(req.text, None);
        // history default N
        let req = parse_chat_args(&s(&["--history"]), None, Some("t2".into())).unwrap();
        assert_eq!(req.history, Some(20));
        // explicit --project beats env default
        let req = parse_chat_args(
            &s(&["--project", "p2", "hi"]),
            Some("p1".into()),
            Some("t2".into()),
        )
        .unwrap();
        assert_eq!(req.project.as_deref(), Some("p2"));
    }

    #[test]
    fn parse_chat_args_treats_message_body_verbatim() {
        // flags inside the message body are message text, not flags
        let req = parse_chat_args(
            &s(&["use", "--project", "p2", "for", "that"]),
            Some("p1".into()),
            Some("t1".into()),
        )
        .unwrap();
        assert_eq!(
            req.project.as_deref(),
            Some("p1"),
            "message content must not reroute the post"
        );
        assert_eq!(req.text.as_deref(), Some("use --project p2 for that"));
        // -- escape hatch for leading-dash messages
        let req = parse_chat_args(
            &s(&["--", "--project", "p2"]),
            Some("p1".into()),
            Some("t1".into()),
        )
        .unwrap();
        assert_eq!(req.text.as_deref(), Some("--project p2"));
        assert_eq!(req.project.as_deref(), Some("p1"));
        // typo'd leading flag errors instead of posting garbage
        assert!(parse_chat_args(&s(&["--histroy", "5"]), None, Some("t1".into())).is_err());
    }

    #[test]
    fn parse_chat_args_rejects_bad_input() {
        // not inside a foreman terminal
        assert!(parse_chat_args(&s(&["hi"]), None, None).is_err());
        // nothing to do
        assert!(parse_chat_args(&s(&[]), None, Some("t2".into())).is_err());
        // both post and history
        assert!(parse_chat_args(&s(&["--history", "5", "hi"]), None, Some("t2".into())).is_err());
        // flag without value
        assert!(parse_chat_args(&s(&["--project"]), None, Some("t2".into())).is_err());
    }

    #[test]
    fn parse_chat_args_history_allows_missing_terminal_id() {
        // HELP_CHAT promises "--history works for any caller" — no terminal id needed
        let req = parse_chat_args(&s(&["--history"]), None, None).unwrap();
        assert_eq!(req.history, Some(20));
        assert_eq!(req.from, None);
        // inside a terminal, history still carries the sender
        let req = parse_chat_args(&s(&["--history"]), None, Some("t2".into())).unwrap();
        assert_eq!(req.from.as_deref(), Some("t2"));
        // posting still requires the terminal id
        assert!(parse_chat_args(&s(&["hi"]), None, None).is_err());
    }

    #[test]
    fn chat_history_request_is_wire_compatible_without_from() {
        // a from-less history request serializes with no "from" key at all
        let req = parse_chat_args(&s(&["--history"]), None, None).unwrap();
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"from\""), "{json}");
        // a v1 post (from always present) still parses with from set
        let v1 = r#"{"cmd":"chat","project":"p1","from":"t2","text":"hi"}"#;
        let req: ChatRequest = serde_json::from_str(v1).unwrap();
        assert_eq!(req.from.as_deref(), Some("t2"));
        // a from-less history request parses with from == None
        let req: ChatRequest = serde_json::from_str(r#"{"cmd":"chat","history":5}"#).unwrap();
        assert_eq!(req.from, None);
        assert_eq!(req.history, Some(5));
    }

    #[test]
    fn chat_pipe_roundtrip() {
        let pipe = format!("foreman-test-chat-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Chat(req, reply, _) => {
                    assert_eq!(req.from.as_deref(), Some("t2"));
                    assert_eq!(req.text.as_deref(), Some("hello"));
                    let _ = reply.send(OpenReply {
                        ok: true,
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Chat"),
            }
        });
        let req = ChatRequest {
            cmd: "chat".into(),
            project: Some("p1".into()),
            from: Some("t2".into()),
            to: Vec::new(),
            text: Some("hello".into()),
            history: None,
            re: None,
            now: None,
            peer: None,
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        assert!(reply.expect("no reply").ok);
    }

    #[test]
    fn parse_chat_args_collects_to_targets() {
        // repeatable, leading @ stripped, you allowed
        let req = parse_chat_args(
            &s(&["--to", "t3", "--to", "@you", "go"]),
            Some("p1".into()),
            Some("t2".into()),
        )
        .unwrap();
        assert_eq!(req.to, vec!["t3", "you"]);
        assert_eq!(req.text.as_deref(), Some("go"));
        // bad format is a client-side error naming the value
        let e = parse_chat_args(&s(&["--to", "bogus", "hi"]), None, Some("t2".into())).unwrap_err();
        assert!(e.contains("bogus"), "{e}");
        let e = parse_chat_args(&s(&["--to", "t", "hi"]), None, Some("t2".into())).unwrap_err();
        assert!(e.contains("bad --to target: t ("), "{e}");
        // --to needs a value
        assert!(parse_chat_args(&s(&["--to"]), None, Some("t2".into())).is_err());
        // mutually exclusive with --history
        let e =
            parse_chat_args(&s(&["--to", "t3", "--history"]), None, Some("t2".into())).unwrap_err();
        assert!(e.contains("mutually exclusive"), "{e}");
        // a plain post carries no targets
        let req = parse_chat_args(&s(&["hi"]), None, Some("t2".into())).unwrap();
        assert!(req.to.is_empty());
    }

    #[test]
    fn chat_request_peer_is_wire_compatible_with_v1() {
        let req = parse_chat_args(&s(&["hi"]), Some("p1".into()), Some("t2".into())).unwrap();
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"peer\""), "{json}");
        let v1 = r#"{"cmd":"chat","project":"p1","from":"t2","text":"hi"}"#;
        let req: ChatRequest = serde_json::from_str(v1).unwrap();
        assert_eq!(req.peer, None);
    }

    #[test]
    fn peer_stamp_is_set_only_by_the_listener_never_by_the_client() {
        let mut req = parse_chat_args(&s(&["hi"]), Some("p1".into()), Some("t2".into())).unwrap();
        // a pipe client that claims to be a peer is not one
        req.peer = Some("desk".into());
        stamp_peer(&mut req, Origin::Local).unwrap();
        assert_eq!(req.peer, None);
        // a peer cannot pick its own label
        req.peer = Some("somebody-else".into());
        req.from = Some("p2/t3".into());
        stamp_peer(&mut req, Origin::Peer("desk")).unwrap();
        assert_eq!(req.peer.as_deref(), Some("desk"));
        // the sender string is shown to agents as a reply address: shape-checked
        // (a bare tN has no project, so no reply could be addressed to it)
        for bad in ["you", "t3", "p2/t3/x", "p2/", "t3 rm -rf", "desk/p2/t3"] {
            req.from = Some(bad.into());
            assert!(stamp_peer(&mut req, Origin::Peer("desk")).is_err(), "{bad}");
        }
        req.from = Some("p2/t3".into());
        req.re = Some(4);
        assert!(stamp_peer(&mut req, Origin::Peer("desk")).is_err());
    }

    #[test]
    fn peers_add_lists_and_starts_listening_rm_removes() {
        let mut st = crate::config::Settings::default();
        let req = |a: &[&str]| parse_peers_args(&s(a)).unwrap();
        // bare = list, changes nothing
        assert_eq!(apply_peers(&mut st, &req(&[])), Ok(false));
        assert_eq!(apply_peers(&mut st, &req(&["add", "desk"])), Ok(true));
        assert!(st.remote_listen, "adding a peer turns the listener on");
        assert_eq!(st.remote_peers, vec!["desk"]);
        // idempotent, so a retry does not rewrite settings.json
        assert_eq!(apply_peers(&mut st, &req(&["add", "desk"])), Ok(false));
        // a listed peer with the listener switched off: add turns it back on
        st.remote_listen = false;
        assert_eq!(apply_peers(&mut st, &req(&["add", "desk"])), Ok(true));
        assert_eq!(st.remote_peers, vec!["desk"]);
        // the entry becomes a chat label and a --host argument: shape-checked
        for bad in ["a/b", "two words", "", "x;rm"] {
            assert!(apply_peers(&mut st, &req(&["add", bad])).is_err(), "{bad}");
        }
        assert!(apply_peers(&mut st, &req(&["rm", "laptop"])).is_err());
        assert_eq!(apply_peers(&mut st, &req(&["rm", "desk"])), Ok(true));
        assert!(st.remote_peers.is_empty());
        assert!(parse_peers_args(&s(&["add"])).is_err());
        assert!(parse_peers_args(&s(&["nuke", "desk"])).is_err());
    }

    #[test]
    fn peers_lines_say_what_the_other_pc_must_add() {
        let mut st = crate::config::Settings::default();
        let ip = Some(std::net::Ipv4Addr::new(100, 64, 0, 7));
        assert_eq!(
            peers_lines(&st, ip),
            vec![
                format!("this pc: 100.64.0.7 port {REMOTE_PORT}, NOT listening"),
                "accepts: nobody".to_string()
            ]
        );
        st.remote_listen = true;
        st.remote_peers = s(&["desk", "100.64.0.9"]);
        let lines = peers_lines(&st, ip);
        assert!(lines[0].ends_with(", listening"), "{lines:?}");
        assert_eq!(lines[1], "accepts: desk, 100.64.0.9");
        assert!(peers_lines(&st, None)[0].contains("Tailscale is down"));
    }

    #[test]
    fn peers_is_local_only() {
        let (reply, msg) = remote_roundtrip(&["127.0.0.1"], "{\"cmd\":\"peers\"}\n");
        assert!(
            reply
                .error
                .unwrap()
                .contains("not available to remote peers")
        );
        assert!(msg.is_none());
    }

    #[test]
    fn reconnect_is_local_only() {
        let (reply, msg) = remote_roundtrip(
            &["127.0.0.1"],
            "{\"cmd\":\"reconnect\",\"project\":\"p1\",\"terminal\":\"t2\"}\n",
        );
        assert!(
            reply
                .error
                .unwrap()
                .contains("not available to remote peers")
        );
        assert!(msg.is_none(), "nothing reached the GUI channel");
    }

    #[test]
    fn deliver_is_local_only() {
        // A peer's line is refused before the GUI channel; no socket needed.
        let (tx, rx) = mpsc::channel();
        let reply = dispatch_line(
            r#"{"cmd":"deliver","project":"p1","terminal":"t2"}"#,
            Origin::Peer("100.64.0.2"),
            &tx,
            &eframe::egui::Context::default(),
        );
        assert!(
            reply
                .error
                .unwrap()
                .contains("not available to remote peers")
        );
        assert!(rx.try_recv().is_err(), "nothing reached the GUI channel");
    }

    /// The new verb's wire shape and arguments; no existing request gained
    /// a field (`reconnect_request_wire_shape` pins theirs).
    #[test]
    fn deliver_request_wire_shape() {
        let req = parse_deliver_args(&s(&["t4"]), Some("p2".into())).unwrap();
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"deliver","project":"p2","terminal":"t4"}"#
        );
        let req = parse_deliver_args(&s(&["t4"]), None).unwrap();
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"deliver","terminal":"t4"}"#
        );
        let req = parse_deliver_args(&s(&["--project", "p3", "t4"]), Some("p2".into())).unwrap();
        assert_eq!(req.project.as_deref(), Some("p3"), "--project wins");
        for bad in [&[][..], &["t4", "t5"], &["--now", "t4"], &["--project"]] {
            let e = parse_deliver_args(&s(bad), None).unwrap_err();
            assert!(!e.contains("reconnect"), "{bad:?}: {e}");
        }
        // An echoed argument comes back as typed, whatever it says.
        assert_eq!(
            parse_deliver_args(&s(&["t4", "reconnect-t5"]), None).unwrap_err(),
            "unexpected argument: reconnect-t5"
        );
        assert_eq!(
            parse_deliver_args(&s(&["--reconnect"]), None).unwrap_err(),
            "unknown flag: --reconnect"
        );
        assert_eq!(
            parse_deliver_args(&s(&[]), None).unwrap_err(),
            "deliver needs a terminal: foreman deliver tN"
        );
        // The line the local pipe reads becomes the GUI message.
        let (tx, rx) = mpsc::channel();
        let gui = std::thread::spawn(move || match rx.recv().unwrap() {
            CtrlMsg::Deliver(r, reply, _) => {
                let _ = reply.send(OpenReply {
                    ok: true,
                    ..Default::default()
                });
                r.terminal
            }
            _ => String::new(),
        });
        let reply = dispatch_line(
            r#"{"cmd":"deliver","project":"p2","terminal":"t4"}"#,
            Origin::Local,
            &tx,
            &eframe::egui::Context::default(),
        );
        assert!(reply.ok, "{reply:?}");
        assert_eq!(gui.join().unwrap(), "t4");
    }

    /// The new verb's wire shape; no existing request gained a field.
    #[test]
    fn reconnect_request_wire_shape() {
        let req = parse_reconnect_args(&s(&["t4"]), Some("p2".into())).unwrap();
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"reconnect","project":"p2","terminal":"t4"}"#
        );
        let req = parse_reconnect_args(&s(&["t4"]), None).unwrap();
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"reconnect","terminal":"t4"}"#
        );
        let req = parse_reconnect_args(&s(&["--project", "p3", "t4"]), Some("p2".into())).unwrap();
        assert_eq!(req.project.as_deref(), Some("p3"), "--project wins");
        for bad in [&[][..], &["t4", "t5"], &["--now", "t4"], &["--project"]] {
            assert!(parse_reconnect_args(&s(bad), None).is_err(), "{bad:?}");
        }
        // Existing verbs serialize exactly as before.
        let focus = FocusRequest {
            cmd: "focus".into(),
            project: Some("p2".into()),
            terminal: Some("t4".into()),
        };
        assert_eq!(
            serde_json::to_string(&focus).unwrap(),
            r#"{"cmd":"focus","project":"p2","terminal":"t4"}"#
        );
        let send = SendRequest {
            cmd: "send".into(),
            project: Some("p2".into()),
            terminal: Some("t4".into()),
            text: Some("hi".into()),
            keys: vec![],
            settle_ms: None,
        };
        assert_eq!(
            serde_json::to_string(&send).unwrap(),
            r#"{"cmd":"send","project":"p2","terminal":"t4","text":"hi"}"#
        );
    }

    #[test]
    fn tailnet_range_is_exactly_the_cgnat_block() {
        let ip = |a, b| std::net::Ipv4Addr::new(a, b, 0, 1);
        assert!(is_tailnet(ip(100, 64)));
        assert!(is_tailnet(ip(100, 127)));
        assert!(!is_tailnet(ip(100, 63)));
        assert!(!is_tailnet(ip(100, 128)));
        assert!(!is_tailnet(ip(192, 168)));
    }

    #[test]
    fn peer_label_matches_ip_literals_and_resolved_names() {
        let peers = s(&["100.64.0.9", "desk"]);
        let resolve = |name: &str| match name {
            "desk" => vec!["100.64.0.7".parse().unwrap()],
            _ => Vec::new(),
        };
        let label = |ip: &str| peer_label(ip.parse().unwrap(), &peers, resolve);
        assert_eq!(label("100.64.0.9").as_deref(), Some("100.64.0.9"));
        assert_eq!(label("100.64.0.7").as_deref(), Some("desk"));
        assert_eq!(label("100.64.0.8"), None);
        assert_eq!(
            peer_label("100.64.0.7".parse().unwrap(), &[], resolve),
            None
        );
    }

    #[test]
    fn take_host_only_reads_a_leading_flag() {
        let args = s(&["--host", "desk", "--project", "p2", "hi"]);
        let (host, rest) = take_host(&args).unwrap();
        assert_eq!(host, Some("desk"));
        assert_eq!(rest, &args[2..]);
        // later in the line it is somebody's message text, not ours to eat
        let args = s(&["say", "--host", "desk"]);
        assert_eq!(take_host(&args).unwrap(), (None, &args[..]));
        assert!(take_host(&s(&["--host"])).is_err());
        assert!(take_host(&s(&["--host", "--project"])).is_err());
    }

    #[test]
    fn remote_chat_args_drop_local_defaults_and_qualify_the_sender() {
        let local = || (Some("p1".to_string()), Some("t2".to_string()));
        let (p, t) = local();
        let req =
            parse_remote_chat_args(&s(&["--project", "p7", "--to", "t3", "go"]), p, t).unwrap();
        assert_eq!(req.project.as_deref(), Some("p7"));
        assert_eq!(req.from.as_deref(), Some("p1/t2"));
        assert!(valid_remote_from(req.from.as_deref().unwrap()));
        // this PC's project id means nothing over there
        let (p, t) = local();
        let e = parse_remote_chat_args(&s(&["go"]), p, t).unwrap_err();
        assert!(e.contains("--project"), "{e}");
        let (p, t) = local();
        assert!(parse_remote_chat_args(&s(&["--project", "p7", "--re", "4", "go"]), p, t).is_err());
        // a desktop-level terminal has no project to be replied at
        let e = parse_remote_chat_args(&s(&["--project", "p7", "go"]), None, Some("t2".into()))
            .unwrap_err();
        assert!(e.contains("FOREMAN_PROJECT_ID"), "{e}");
        // history is anonymous
        let (p, t) = local();
        let req = parse_remote_chat_args(&s(&["--project", "p7", "--history"]), p, t).unwrap();
        assert_eq!(req.from, None);
    }

    /// One loopback connection through the real handler; returns the reply and
    /// whatever reached the GUI channel.
    fn remote_roundtrip(peers: &[&str], line: &str) -> (OpenReply, Option<CtrlMsg>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let peers = s(peers);
        let server = std::thread::spawn(move || {
            let (conn, addr) = listener.accept().unwrap();
            handle_remote_conn(
                conn,
                addr.ip(),
                &peers,
                &tx,
                &eframe::egui::Context::default(),
            );
        });
        let gui = std::thread::spawn(move || {
            let msg = rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?;
            if let CtrlMsg::Chat(_, reply, _)
            | CtrlMsg::Status(_, reply, _)
            | CtrlMsg::Snapshot(_, reply, _) = &msg
            {
                let _ = reply.send(OpenReply {
                    ok: true,
                    ..Default::default()
                });
            }
            Some(msg)
        });
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        conn.write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        conn.read_to_string(&mut reply).unwrap();
        drop(conn); // hang up, or the server's closing drain waits out its deadline
        server.join().unwrap();
        (serde_json::from_str(&reply).unwrap(), gui.join().unwrap())
    }

    #[test]
    fn remote_listener_refuses_unlisted_peers_and_non_remote_verbs() {
        let chat = "{\"cmd\":\"chat\",\"project\":\"p1\",\"from\":\"p2/t3\",\"text\":\"hi\"}\n";
        // not on the allowlist: nothing reaches the GUI
        let (reply, msg) = remote_roundtrip(&["100.64.0.7"], chat);
        assert!(!reply.ok);
        assert!(reply.error.unwrap().contains("remote_peers"));
        assert!(msg.is_none());
        // allowlisted, but open/send/close are local-only
        let open = "{\"cmd\":\"open\",\"command\":[\"cmd\"]}\n";
        let (reply, msg) = remote_roundtrip(&["127.0.0.1"], open);
        assert!(
            reply
                .error
                .unwrap()
                .contains("not available to remote peers")
        );
        assert!(msg.is_none());
        // allowlisted chat arrives stamped with the allowlist label
        let (reply, msg) = remote_roundtrip(&["127.0.0.1"], chat);
        assert!(reply.ok);
        match msg {
            Some(CtrlMsg::Chat(req, _, _)) => assert_eq!(req.peer.as_deref(), Some("127.0.0.1")),
            _ => panic!("expected CtrlMsg::Chat"),
        }
    }

    #[test]
    fn a_dripping_peer_cannot_outlive_the_connection_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // one byte every 50ms, never a newline: each byte restarts a plain
        // socket read timeout, so only an overall deadline ends this
        std::thread::spawn(move || {
            let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            while conn.write_all(b"x").is_ok() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        let (conn, _) = listener.accept().unwrap();
        let start = std::time::Instant::now();
        let deadline = start + std::time::Duration::from_millis(400);
        let buf = read_until(&conn, deadline, |b| b.contains(&b'\n'));
        assert!(!buf.is_empty());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "held for {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_peer_snapshot_cannot_ask_for_the_whole_scrollback() {
        let line =
            "{\"cmd\":\"snapshot\",\"project\":\"p1\",\"terminal\":\"t1\",\"tail\":1000000}\n";
        let (_, msg) = remote_roundtrip(&["127.0.0.1"], line);
        match msg {
            Some(CtrlMsg::Snapshot(req, _, _)) => assert_eq!(req.tail, Some(MAX_REMOTE_TAIL)),
            _ => panic!("expected CtrlMsg::Snapshot"),
        }
    }

    #[test]
    fn remote_listener_caps_the_request_line() {
        let huge = format!(
            "{{\"cmd\":\"status\",\"pad\":\"{}\"}}\n",
            "x".repeat(70_000)
        );
        let (reply, msg) = remote_roundtrip(&["127.0.0.1"], &huge);
        assert!(reply.error.unwrap().contains("64 KiB"));
        assert!(msg.is_none());
    }

    #[test]
    fn request_remote_reaches_a_listening_peer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (conn, addr) = listener.accept().unwrap();
            let peers = vec!["127.0.0.1".to_string()];
            handle_remote_conn(
                conn,
                addr.ip(),
                &peers,
                &tx,
                &eframe::egui::Context::default(),
            );
        });
        std::thread::spawn(move || {
            if let Ok(CtrlMsg::Status(_, reply, _)) = rx.recv() {
                let _ = reply.send(OpenReply {
                    ok: true,
                    history: Some(vec!["p1  focused  repo".into()]),
                    ..Default::default()
                });
            }
        });
        let req = parse_status_args(&[]).unwrap();
        let reply = request_remote("127.0.0.1", port, &req).unwrap();
        assert_eq!(reply.history.unwrap(), vec!["p1  focused  repo"]);
    }

    #[test]
    fn chat_request_to_is_wire_compatible_with_v1() {
        // empty to serializes away — untargeted requests are byte-identical to v1
        let req = parse_chat_args(&s(&["hi"]), Some("p1".into()), Some("t2".into())).unwrap();
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"to\""), "{json}");
        // a v1 request (no `to` key) still parses
        let v1 = r#"{"cmd":"chat","project":"p1","from":"t2","text":"hi"}"#;
        let req: ChatRequest = serde_json::from_str(v1).unwrap();
        assert!(req.to.is_empty());
        // targets roundtrip
        let req = parse_chat_args(&s(&["--to", "t3", "go"]), None, Some("t2".into())).unwrap();
        let back: ChatRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(back.to, vec!["t3"]);
    }

    #[test]
    fn parse_chat_args_handles_re() {
        // --re N rides with a targeted reply
        let req = parse_chat_args(
            &s(&["--re", "19", "--to", "t6", "on", "it"]),
            Some("p1".into()),
            Some("t7".into()),
        )
        .unwrap();
        assert_eq!(req.re, Some(19));
        assert_eq!(req.to, vec!["t6"]);
        assert_eq!(req.text.as_deref(), Some("on it"));
        // works with an inline leading @mention too (no --to flag)
        let req = parse_chat_args(
            &s(&["--re", "19", "@t6", "on", "it"]),
            None,
            Some("t7".into()),
        )
        .unwrap();
        assert_eq!(req.re, Some(19));
        assert_eq!(req.text.as_deref(), Some("@t6 on it"));
    }

    #[test]
    fn parse_chat_args_rejects_bad_re_input() {
        // --re needs a numeric value
        assert!(parse_chat_args(&s(&["--re"]), None, Some("t2".into())).is_err());
        assert!(parse_chat_args(&s(&["--re", "abc", "hi"]), None, Some("t2".into())).is_err());
        // post-only: not with --history
        assert!(parse_chat_args(&s(&["--re", "5", "--history"]), None, Some("t2".into())).is_err());
    }

    #[test]
    fn chat_request_re_is_wire_compatible() {
        // a plain post serializes away `re` (byte-identical to v1)
        let req = parse_chat_args(&s(&["hi"]), Some("p1".into()), Some("t2".into())).unwrap();
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"re\""), "{json}");
        // a v1 request (no `re` key) still parses
        let v1 = r#"{"cmd":"chat","project":"p1","from":"t2","text":"hi"}"#;
        let req: ChatRequest = serde_json::from_str(v1).unwrap();
        assert_eq!(req.re, None);
        // a set `re` roundtrips
        let req = parse_chat_args(
            &s(&["--re", "9", "--to", "t6", "go"]),
            None,
            Some("t7".into()),
        )
        .unwrap();
        let back: ChatRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(back.re, Some(9));
    }

    #[test]
    fn open_reply_seq_omitted_when_none() {
        let r = OpenReply {
            ok: true,
            ..Default::default()
        };
        assert!(!serde_json::to_string(&r).unwrap().contains("seq"));
        let r = OpenReply {
            ok: true,
            seq: Some(42),
            ..Default::default()
        };
        let back: OpenReply = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back.seq, Some(42));
    }

    // ---- send / snapshot structs wire compatibility --------------------------

    #[test]
    fn send_request_omits_none_and_empty_fields() {
        let req = SendRequest {
            cmd: "send".into(),
            project: None,
            terminal: Some("t3".into()),
            text: Some("ls\r".into()),
            keys: vec![],
            settle_ms: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"project\""), "{json}");
        assert!(!json.contains("\"keys\""), "{json}"); // empty vec must vanish
        assert!(!json.contains("\"settle_ms\""), "{json}");
        let back: SendRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn send_request_with_keys_roundtrips() {
        let req = SendRequest {
            cmd: "send".into(),
            project: Some("p1".into()),
            terminal: Some("t3".into()),
            text: None,
            keys: vec!["Ctrl+C".into(), "Enter".into()],
            settle_ms: Some(0),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""keys":["Ctrl+C","Enter"]"#), "{json}");
        assert!(json.contains(r#""settle_ms":0"#), "{json}");
        let back: SendRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn snapshot_request_omits_none_fields() {
        let req = SnapshotRequest {
            cmd: "snapshot".into(),
            project: None,
            terminal: Some("t3".into()),
            attrs: false,
            cursor: false,
            tail: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"project\""), "{json}");
        // false opt-in flags must serialize away (v1 byte-compat)
        assert!(!json.contains("\"attrs\""), "{json}");
        assert!(!json.contains("\"cursor\""), "{json}");
        assert!(!json.contains("\"tail\""), "{json}");
        let back: SnapshotRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }

    // ---- parse_send_args -----------------------------------------------------

    #[test]
    fn parse_send_args_text_only() {
        let req = parse_send_args(
            &s(&["--project", "p1", "--terminal", "t3", "--text", "hello\r"]),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(req.project.as_deref(), Some("p1"));
        assert_eq!(req.terminal.as_deref(), Some("t3"));
        assert_eq!(req.text.as_deref(), Some("hello\r"));
        assert!(req.keys.is_empty());
        assert_eq!(req.settle_ms, None);
    }

    #[test]
    fn parse_send_args_keys_split_on_whitespace() {
        let req = parse_send_args(
            &s(&[
                "--project",
                "p1",
                "--terminal",
                "t3",
                "--keys",
                "Ctrl+C Enter",
            ]),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(req.keys, vec!["Ctrl+C", "Enter"]);
    }

    #[test]
    fn parse_send_args_repeated_keys_appends() {
        let req = parse_send_args(
            &s(&[
                "--project",
                "p1",
                "--terminal",
                "t3",
                "--keys",
                "Ctrl+C",
                "--keys",
                "Enter",
                "--text",
                "hi",
            ]),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(req.keys, vec!["Ctrl+C", "Enter"]);
        assert_eq!(req.text.as_deref(), Some("hi"));
    }

    #[test]
    fn parse_send_args_self_target_from_env() {
        let req = parse_send_args(
            &s(&["--text", "x"]),
            Some("p1".into()),
            Some("t4".into()),
            Some("p1".into()),
        )
        .unwrap();
        assert_eq!(req.terminal.as_deref(), Some("t4"));
        assert_eq!(req.project.as_deref(), Some("p1"));
    }

    #[test]
    fn parse_send_args_rejects_explicit_project_without_terminal() {
        let e = parse_send_args(
            &s(&["--project", "p2", "--text", "x"]),
            Some("p1".into()),
            Some("t4".into()),
            Some("p1".into()),
        )
        .unwrap_err();
        assert!(e.contains("--project needs an explicit --terminal"), "{e}");
    }

    #[test]
    fn parse_send_args_self_target_uses_own_project() {
        // bare self-target resolves from FOREMAN_PROJECT_ID, never a guess
        let req = parse_send_args(
            &s(&["--text", "x"]),
            Some("stale".into()),
            Some("t4".into()),
            Some("p9".into()),
        )
        .unwrap();
        assert_eq!(req.terminal.as_deref(), Some("t4"));
        assert_eq!(req.project.as_deref(), Some("p9"));
    }

    #[test]
    fn parse_send_args_self_target_requires_both_env_vars() {
        // missing self_terminal
        let e = parse_send_args(
            &s(&["--text", "x"]),
            Some("p1".into()),
            None,
            Some("p1".into()),
        )
        .unwrap_err();
        assert!(e.contains("FOREMAN_TERMINAL_ID"), "{e}");
        // missing self_project
        let e = parse_send_args(
            &s(&["--text", "x"]),
            Some("p1".into()),
            Some("t4".into()),
            None,
        )
        .unwrap_err();
        assert!(e.contains("FOREMAN_PROJECT_ID"), "{e}");
    }

    #[test]
    fn parse_send_args_requires_text_or_keys() {
        let e = parse_send_args(
            &s(&["--project", "p1", "--terminal", "t3"]),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(e.contains("nothing to send"), "{e}");
    }

    #[test]
    fn parse_send_args_settle_ms_is_parsed() {
        let req = parse_send_args(
            &s(&[
                "--project",
                "p1",
                "--terminal",
                "t3",
                "--text",
                "x",
                "--settle-ms",
                "500",
            ]),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(req.settle_ms, Some(500));
    }

    #[test]
    fn parse_send_args_rejects_bad_flags() {
        // unknown flag
        let e = parse_send_args(
            &s(&[
                "--project",
                "p1",
                "--terminal",
                "t3",
                "--nope",
                "--text",
                "x",
            ]),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(e.contains("--nope"), "{e}");
        // flag without value
        assert!(parse_send_args(&s(&["--terminal"]), None, None, None).is_err());
        // bad settle-ms
        assert!(
            parse_send_args(
                &s(&[
                    "--project",
                    "p1",
                    "--terminal",
                    "t3",
                    "--text",
                    "x",
                    "--settle-ms",
                    "abc"
                ]),
                None,
                None,
                None
            )
            .is_err()
        );
    }

    // ---- parse_snapshot_args -------------------------------------------------

    #[test]
    fn parse_snapshot_args_explicit_terminal() {
        let req =
            parse_snapshot_args(&s(&["--project", "p1", "--terminal", "t3"]), None, None).unwrap();
        assert_eq!(req.project.as_deref(), Some("p1"));
        assert_eq!(req.terminal.as_deref(), Some("t3"));
    }

    #[test]
    fn parse_snapshot_args_self_target() {
        let req = parse_snapshot_args(&s(&[]), Some("p1".into()), Some("t4".into())).unwrap();
        assert_eq!(req.terminal.as_deref(), Some("t4"));
        assert_eq!(req.project.as_deref(), Some("p1"));
    }

    #[test]
    fn parse_snapshot_args_rejects_explicit_project_without_terminal() {
        let e = parse_snapshot_args(
            &s(&["--project", "p2"]),
            Some("p1".into()),
            Some("t4".into()),
        )
        .unwrap_err();
        assert!(e.contains("--project needs an explicit --terminal"), "{e}");
    }

    #[test]
    fn parse_snapshot_args_self_target_requires_project() {
        let e = parse_snapshot_args(&s(&[]), None, Some("t4".into())).unwrap_err();
        assert!(e.contains("FOREMAN_PROJECT_ID"), "{e}");
    }

    #[test]
    fn parse_snapshot_args_requires_terminal() {
        // no flags and no self-target env — pins the fallthrough error, not the
        // explicit-project rejection (that path has its own test above)
        let e = parse_snapshot_args(&s(&[]), None, None).unwrap_err();
        assert!(e.contains("--terminal is required"), "{e}");
    }

    #[test]
    fn parse_snapshot_args_attrs_flag() {
        let req = parse_snapshot_args(
            &s(&["--terminal", "t2", "--attrs"]),
            Some("p1".into()),
            None,
        )
        .unwrap();
        assert!(req.attrs, "expected attrs=true");
        assert!(!req.cursor, "cursor defaults false");
    }

    #[test]
    fn parse_snapshot_args_cursor_flag() {
        let req = parse_snapshot_args(
            &s(&["--terminal", "t2", "--cursor"]),
            Some("p1".into()),
            None,
        )
        .unwrap();
        assert!(req.cursor, "expected cursor=true");
        assert!(!req.attrs, "attrs defaults false");
        assert_eq!(req.tail, None);
    }

    #[test]
    fn parse_snapshot_args_tail_flag() {
        let req = parse_snapshot_args(
            &s(&["--terminal", "t2", "--tail", "80"]),
            Some("p1".into()),
            None,
        )
        .unwrap();
        assert_eq!(req.tail, Some(80));
        assert!(!req.attrs);
        assert!(!req.cursor);
    }

    #[test]
    fn parse_snapshot_args_rejects_tail_zero_and_missing() {
        let e = parse_snapshot_args(
            &s(&["--terminal", "t2", "--tail", "0"]),
            Some("p1".into()),
            None,
        )
        .unwrap_err();
        assert!(e.contains("positive integer"), "{e}");
        let e = parse_snapshot_args(&s(&["--terminal", "t2", "--tail"]), Some("p1".into()), None)
            .unwrap_err();
        assert!(e.contains("positive integer"), "{e}");
        let e = parse_snapshot_args(
            &s(&["--terminal", "t2", "--tail", "nope"]),
            Some("p1".into()),
            None,
        )
        .unwrap_err();
        assert!(e.contains("positive integer"), "{e}");
    }

    #[test]
    fn snapshot_request_without_tail_is_wire_compat_with_v1() {
        // A v1 payload (no tail key) must still parse; a new request with
        // tail=None must omit the key so old GUIs never see it.
        let v1 = r#"{"cmd":"snapshot","terminal":"t3"}"#;
        let req: SnapshotRequest = serde_json::from_str(v1).unwrap();
        assert_eq!(req.tail, None);
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"tail\""), "{json}");
    }

    #[test]
    fn snapshot_reply_without_attrs_cursor_is_wire_compat() {
        // A plain snapshot reply (no --attrs/--cursor) must omit the new keys, so
        // it stays byte-identical to a v1 OpenReply.
        let reply = OpenReply {
            ok: true,
            history: Some(vec!["row0".into()]),
            ..Default::default()
        };
        let json = serde_json::to_string(&reply).unwrap();
        assert!(!json.contains("\"cells\""), "cells must be absent: {json}");
        assert!(
            !json.contains("\"cursor\""),
            "cursor must be absent: {json}"
        );
    }

    // ---- focus ----------------------------------------------------------------

    #[test]
    fn parse_focus_args_terminal_defaults_to_own_project() {
        let req = parse_focus_args(&s(&["--terminal", "t4"]), Some("p1".into()), None).unwrap();
        assert_eq!(req.terminal.as_deref(), Some("t4"));
        assert_eq!(req.project.as_deref(), Some("p1"));
        // outside a foreman terminal: the server's focused project decides
        let req = parse_focus_args(&s(&["--terminal", "t4"]), None, None).unwrap();
        assert_eq!(req.project, None);
        // an explicit --project beats the env default
        let req = parse_focus_args(
            &s(&["--terminal", "t4", "--project", "p2"]),
            Some("p1".into()),
            None,
        )
        .unwrap();
        assert_eq!(req.project.as_deref(), Some("p2"));
    }

    #[test]
    fn parse_focus_args_project_alone_targets_the_project_tab() {
        let req = parse_focus_args(
            &s(&["--project", "p2"]),
            Some("p1".into()),
            Some("t9".into()),
        )
        .unwrap();
        assert_eq!(req.project.as_deref(), Some("p2"));
        assert_eq!(req.terminal, None, "never borrows the caller's own tN");
    }

    #[test]
    fn parse_focus_args_bare_is_self_and_needs_both_env_vars() {
        let req = parse_focus_args(&[], Some("p1".into()), Some("t3".into())).unwrap();
        assert_eq!(req.project.as_deref(), Some("p1"));
        assert_eq!(req.terminal.as_deref(), Some("t3"));
        let e = parse_focus_args(&[], Some("p1".into()), None).unwrap_err();
        assert!(e.contains("nothing to focus"), "{e}");
        let e = parse_focus_args(&[], None, Some("t3".into())).unwrap_err();
        assert!(e.contains("FOREMAN_PROJECT_ID"), "{e}");
    }

    #[test]
    fn parse_focus_args_rejects_bad_flags() {
        for (args, needle) in [
            (vec!["--terminal"], "--terminal needs a value"),
            (vec!["--project"], "--project needs a value"),
            (vec!["--tab", "1"], "unknown flag: --tab"),
            (vec!["t3"], "unexpected argument: t3"),
        ] {
            let e = parse_focus_args(&s(&args), None, None).unwrap_err();
            assert!(e.contains(needle), "{args:?}: {e}");
        }
    }

    #[test]
    fn focus_request_omits_unset_fields_on_the_wire() {
        let req = FocusRequest {
            cmd: "focus".into(),
            project: Some("p2".into()),
            terminal: None,
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"focus","project":"p2"}"#
        );
        let parsed: FocusRequest = serde_json::from_str(r#"{"cmd":"focus"}"#).unwrap();
        assert_eq!(parsed.project, None);
        assert_eq!(parsed.terminal, None);
    }

    // ---- pipe roundtrips -----------------------------------------------------

    #[test]
    fn focus_pipe_roundtrip() {
        let pipe = format!("foreman-test-focus-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Focus(req, reply, _) => {
                    assert_eq!(req.project.as_deref(), Some("p1"));
                    assert_eq!(req.terminal.as_deref(), Some("t3"));
                    let _ = reply.send(OpenReply {
                        ok: true,
                        project: Some("p1".into()),
                        terminal: Some("t3".into()),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Focus"),
            }
        });
        let req = FocusRequest {
            cmd: "focus".into(),
            project: Some("p1".into()),
            terminal: Some("t3".into()),
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let reply = reply.expect("no reply");
        assert!(reply.ok);
        assert_eq!(reply.terminal.as_deref(), Some("t3"));
    }

    #[test]
    fn send_pipe_roundtrip() {
        let pipe = format!("foreman-test-send-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Send(req, reply, _) => {
                    assert_eq!(req.text.as_deref(), Some("hello"));
                    assert_eq!(req.terminal.as_deref(), Some("t3"));
                    let _ = reply.send(OpenReply {
                        ok: true,
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Send"),
            }
        });
        let req = SendRequest {
            cmd: "send".into(),
            project: Some("p1".into()),
            terminal: Some("t3".into()),
            text: Some("hello".into()),
            keys: vec![],
            settle_ms: None,
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        assert!(reply.expect("no reply").ok);
    }

    #[test]
    fn snapshot_pipe_roundtrip() {
        let pipe = format!("foreman-test-snap-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Snapshot(req, reply, _) => {
                    assert_eq!(req.terminal.as_deref(), Some("t3"));
                    let _ = reply.send(OpenReply {
                        ok: true,
                        history: Some(vec!["line one".into(), "line two".into()]),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Snapshot"),
            }
        });
        let req = SnapshotRequest {
            cmd: "snapshot".into(),
            project: Some("p1".into()),
            terminal: Some("t3".into()),
            attrs: false,
            cursor: false,
            tail: None,
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let r = reply.expect("no reply");
        assert!(r.ok);
        assert_eq!(
            r.history.as_deref(),
            Some(&["line one".to_string(), "line two".to_string()][..])
        );
    }

    #[test]
    fn snapshot_pipe_roundtrip_with_attrs_carries_cells() {
        // The structured (--attrs) path: a reply with cells survives the pipe.
        let pipe = format!("foreman-test-snap-attrs-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::Snapshot(req, reply, _) => {
                    assert!(req.attrs, "request carries attrs flag");
                    let cell = crate::inspect::CellData {
                        ch: 'X',
                        fg: [10, 20, 30],
                        bg: None,
                        bold: false,
                        italic: false,
                        underline: true,
                        strikethrough: false,
                        inverse: false,
                        dim: false,
                        wide: false,
                    };
                    let _ = reply.send(OpenReply {
                        ok: true,
                        history: Some(vec!["X".into()]),
                        cells: Some(vec![vec![cell]]),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::Snapshot"),
            }
        });
        let req = SnapshotRequest {
            cmd: "snapshot".into(),
            project: Some("p1".into()),
            terminal: Some("t3".into()),
            attrs: true,
            cursor: false,
            tail: None,
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let r = reply.expect("no reply");
        assert!(r.ok);
        let cells = r.cells.expect("cells present");
        assert_eq!(cells[0][0].ch, 'X');
        assert!(cells[0][0].underline);
    }

    // ---- view ------------------------------------------------------------

    #[test]
    fn parse_view_args_rejects_non_png_extension() {
        let e = parse_view_args(&s(&["photo.jpg"]), None).unwrap_err();
        assert!(e.contains("not a .png file"), "{e}");
    }

    #[test]
    fn parse_view_args_rejects_missing_file() {
        let e = parse_view_args(&s(&["definitely_missing_9f8c.png"]), None).unwrap_err();
        assert!(e.contains("cannot find"), "{e}");
    }

    #[test]
    fn parse_view_args_resolves_absolute_path_and_project() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("foreman-view-test-{}.png", std::process::id()));
        std::fs::write(&path, b"not a real png, just a real file").unwrap();
        let req = parse_view_args(
            &s(&["--project", "p2", path.to_str().unwrap()]),
            Some("p1".into()),
        )
        .unwrap();
        assert_eq!(req.cmd, "view");
        assert_eq!(req.project.as_deref(), Some("p2"));
        assert!(!req.path.starts_with(r"\\?\"), "{}", req.path);
        assert!(std::path::Path::new(&req.path).is_absolute());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_view_args_defaults_project_from_env() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("foreman-view-test-def-{}.png", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let req = parse_view_args(&s(&[path.to_str().unwrap()]), Some("p9".into())).unwrap();
        assert_eq!(req.project.as_deref(), Some("p9"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_view_args_rejects_unknown_flag() {
        let e = parse_view_args(&s(&["--bogus", "a.png"]), None).unwrap_err();
        assert!(e.contains("--bogus"), "{e}");
    }

    #[test]
    fn parse_view_args_rejects_two_positionals() {
        let e = parse_view_args(&s(&["a.png", "b.png"]), None).unwrap_err();
        assert!(e.contains("unexpected argument"), "{e}");
    }

    #[test]
    fn view_request_wire_roundtrips() {
        let req = ViewRequest {
            cmd: "view".into(),
            project: Some("p1".into()),
            path: r"C:\images\armed.png".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: ViewRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn view_pipe_roundtrip() {
        let pipe = format!("foreman-test-view-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = pipe.clone();
        std::thread::spawn(move || serve(&p2, tx, eframe::egui::Context::default()));
        std::thread::spawn(move || {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                CtrlMsg::View(req, reply, _) => {
                    assert_eq!(req.path, r"C:\images\armed.png");
                    let _ = reply.send(OpenReply {
                        ok: true,
                        terminal: Some("t4".into()),
                        project: Some("p1".into()),
                        ..Default::default()
                    });
                }
                _ => panic!("expected CtrlMsg::View"),
            }
        });
        let req = ViewRequest {
            cmd: "view".into(),
            project: None,
            path: r"C:\images\armed.png".into(),
        };
        let mut reply = None;
        for _ in 0..100 {
            match request(&pipe, &req) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let r = reply.expect("no reply");
        assert!(r.ok);
        assert_eq!(r.terminal.as_deref(), Some("t4"));
    }

    #[test]
    fn parse_kanban_args_worktrees_takes_stray_and_json() {
        let r = parse_kanban_args(&s(&["worktrees"]), Some("p1".into()), None).unwrap();
        let KanbanAction::Request(req) = r else {
            panic!("request");
        };
        assert_eq!(req.action, "worktrees");
        assert_eq!(req.project.as_deref(), Some("p1"));
        assert!(!req.json && !req.stray);
        let r = parse_kanban_args(
            &s(&["worktrees", "--stray", "--json", "--project", "p2"]),
            None,
            None,
        )
        .unwrap();
        let KanbanAction::Request(req) = r else {
            panic!("request");
        };
        assert!(req.json && req.stray);
        assert_eq!(req.project.as_deref(), Some("p2"));
        assert!(parse_kanban_args(&s(&["worktrees", "x"]), None, None).is_err());
        assert!(parse_kanban_args(&s(&["worktrees", "--all"]), None, None).is_err());
    }

    #[test]
    fn kanban_request_cancel_is_wire_compatible_with_v1() {
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "integrate".into(),
            id: Some("a1".into()),
            ..Default::default()
        };
        assert!(!serde_json::to_string(&req).unwrap().contains("\"cancel\""));
        let r: KanbanRequest =
            serde_json::from_str(r#"{"cmd":"kanban","action":"integrate","id":"a1"}"#).unwrap();
        assert!(!r.cancel);
        let r: KanbanRequest = serde_json::from_str(
            r#"{"cmd":"kanban","action":"integrate","id":"a1","cancel":true}"#,
        )
        .unwrap();
        assert!(r.cancel);
    }

    #[test]
    fn parse_kanban_integrate_takes_id_cancel_json_and_project() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let KanbanAction::Request(r) =
            parse_kanban_args(&s(&["integrate", "a1"]), Some("p2".into()), None).unwrap()
        else {
            panic!("integrate is a wire request");
        };
        assert_eq!(r.action, "integrate");
        assert_eq!(r.id.as_deref(), Some("a1"));
        assert_eq!(r.project.as_deref(), Some("p2"));
        assert!(!r.cancel && !r.json);
        let KanbanAction::Request(r) = parse_kanban_args(
            &s(&["integrate", "a1", "--cancel", "--json", "--project", "p9"]),
            None,
            None,
        )
        .unwrap() else {
            panic!()
        };
        assert!(r.cancel && r.json);
        assert_eq!(r.project.as_deref(), Some("p9"));
        assert!(parse_kanban_args(&s(&["integrate"]), None, None).is_err());
        assert!(parse_kanban_args(&s(&["integrate", "a1", "b2"]), None, None).is_err());
        assert!(parse_kanban_args(&s(&["integrate", "a1", "--nope"]), None, None).is_err());
    }

    #[test]
    fn parse_kanban_dispatch_takes_id_agent_worktree_and_project() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let parse = |v: &[&str]| parse_kanban_args(&s(v), Some("p2".into()), None);
        let KanbanAction::Request(r) = parse(&["dispatch", "a1", "--agent", "codex"]).unwrap()
        else {
            panic!("dispatch is a wire request");
        };
        assert_eq!(r.action, "dispatch");
        assert_eq!(r.id.as_deref(), Some("a1"));
        assert_eq!(r.agent.as_deref(), Some("codex"));
        assert_eq!(r.project.as_deref(), Some("p2"));
        assert_eq!(
            r.worktree, None,
            "no flag = the app's setting, decided by the GUI"
        );
        assert!(r.from.is_none(), "dispatch needs no FOREMAN_TERMINAL_ID");

        let KanbanAction::Request(r) = parse(&[
            "dispatch",
            "--worktree",
            "a1",
            "--agent",
            "claude",
            "--project",
            "p9",
        ])
        .unwrap() else {
            panic!()
        };
        assert_eq!(r.worktree, Some(true));
        assert_eq!(r.project.as_deref(), Some("p9"));
        let KanbanAction::Request(r) =
            parse(&["dispatch", "a1", "--agent", "grok", "--no-worktree"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(r.worktree, Some(false));
        assert!(!r.branch);
        let KanbanAction::Request(r) =
            parse(&["dispatch", "a1", "--agent", "claude", "--branch"]).unwrap()
        else {
            panic!()
        };
        assert!(r.branch);
        assert_eq!(r.worktree, None);
        for flag in ["--worktree", "--no-worktree"] {
            let e = parse(&["dispatch", "a1", "--agent", "claude", "--branch", flag]).unwrap_err();
            assert!(e.contains("one of"), "{e}");
        }

        // missing id / agent, bad agent, contradictory or unknown flags
        assert!(
            parse(&["dispatch", "--agent", "claude"])
                .unwrap_err()
                .contains("<id>")
        );
        assert!(parse(&["dispatch", "a1"]).unwrap_err().contains("--agent"));
        assert!(parse(&["dispatch", "a1", "--agent"]).is_err());
        let e = parse(&["dispatch", "a1", "--agent", "gpt"]).unwrap_err();
        assert!(e.contains("unknown agent") && e.contains("claude"), "{e}");
        assert!(
            parse(&[
                "dispatch",
                "a1",
                "--agent",
                "claude",
                "--worktree",
                "--no-worktree"
            ])
            .is_err()
        );
        assert!(parse(&["dispatch", "a1", "b2", "--agent", "claude"]).is_err());
        assert!(parse(&["dispatch", "a1", "--agent", "claude", "--nope"]).is_err());
    }

    #[test]
    fn dispatch_model_roundtrips_and_omission_preserves_old_wire_bytes() {
        let old = r#"{"cmd":"kanban","action":"dispatch","id":"a1","agent":"codex"}"#;
        let req: KanbanRequest = serde_json::from_str(old).unwrap();
        assert!(req.model.is_none());
        assert_eq!(serde_json::to_string(&req).unwrap(), old);
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let KanbanAction::Request(req) = parse_kanban_args(
            &s(&[
                "dispatch",
                "a1",
                "--agent",
                "codex",
                "--model",
                "gpt-6.1-sol",
                "--worktree",
            ]),
            None,
            None,
        )
        .unwrap() else {
            panic!("dispatch is a wire request")
        };
        assert_eq!(req.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(req.worktree, Some(true));
        let parsed: KanbanRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(parsed.model, req.model);
        for args in [
            vec!["dispatch", "a1", "--agent", "claude", "--model"],
            vec!["dispatch", "a1", "--agent", "claude", "--model", ""],
            vec!["dispatch", "a1", "--agent", "codex", "--model", "--branch"],
            vec!["dispatch", "a1", "--agent", "grok", "--model", "x"],
        ] {
            assert!(parse_kanban_args(&s(&args), None, None).is_err());
        }
    }

    #[test]
    fn kanban_request_agent_and_worktree_are_wire_compatible_with_v1() {
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "start".into(),
            id: Some("a1".into()),
            ..Default::default()
        };
        let j = serde_json::to_string(&req).unwrap();
        assert!(
            !j.contains("\"agent\"") && !j.contains("\"worktree\"") && !j.contains("\"branch\""),
            "{j}"
        );
        let r: KanbanRequest = serde_json::from_str(
            r#"{"cmd":"kanban","action":"dispatch","id":"a1","agent":"claude","worktree":false}"#,
        )
        .unwrap();
        assert_eq!(r.agent.as_deref(), Some("claude"));
        assert_eq!(r.worktree, Some(false));
    }

    #[test]
    fn kanban_request_plan_and_wave_are_wire_compatible_with_v1() {
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "edit".into(),
            id: Some("a1".into()),
            title: Some("t".into()),
            ..Default::default()
        };
        let j = serde_json::to_string(&req).unwrap();
        assert!(!j.contains("\"plan\"") && !j.contains("\"wave\""), "{j}");
        // A v1 edit request, from an older CLI, still parses.
        let r: KanbanRequest =
            serde_json::from_str(r#"{"cmd":"kanban","action":"edit","id":"a1","title":"t"}"#)
                .unwrap();
        assert!(r.plan.is_none() && r.wave.is_none());
        let r: KanbanRequest = serde_json::from_str(
            r#"{"cmd":"kanban","action":"edit","id":"a1","plan":"Terminal work","wave":2}"#,
        )
        .unwrap();
        assert_eq!(r.plan.as_deref(), Some("Terminal work"));
        assert_eq!(r.wave, Some(2));
    }

    #[test]
    fn parse_kanban_edit_takes_plan_and_wave() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let KanbanAction::Request(r) = parse_kanban_args(
            &s(&["edit", "a1", "--plan", "Terminal work", "--wave", "2"]),
            None,
            None,
        )
        .unwrap() else {
            panic!("edit is a wire request");
        };
        assert_eq!(r.plan.as_deref(), Some("Terminal work"));
        assert_eq!(r.wave, Some(2));
        // --plan alone and --wave alone each satisfy the at-least-one rule.
        let KanbanAction::Request(r) =
            parse_kanban_args(&s(&["edit", "a1", "--plan", ""]), None, None).unwrap()
        else {
            panic!()
        };
        assert_eq!(r.plan.as_deref(), Some(""));
        assert!(r.wave.is_none());
        assert!(parse_kanban_args(&s(&["edit", "a1", "--wave", "3"]), None, None).is_ok());
        // A non-number wave, and clearing while numbering, are refused
        // client-side rather than round-tripped.
        assert!(parse_kanban_args(&s(&["edit", "a1", "--wave", "two"]), None, None).is_err());
        assert!(parse_kanban_args(&s(&["edit", "a1", "--wave"]), None, None).is_err());
        assert!(
            parse_kanban_args(&s(&["edit", "a1", "--plan", "", "--wave", "2"]), None, None)
                .is_err()
        );
    }

    #[test]
    fn kanban_request_stray_is_wire_compatible_with_v1() {
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "list".into(),
            ..Default::default()
        };
        assert!(!serde_json::to_string(&req).unwrap().contains("\"stray\""));
        let r: KanbanRequest = serde_json::from_str(r#"{"cmd":"kanban","action":"list"}"#).unwrap();
        assert!(!r.stray);
    }

    #[test]
    fn kanban_request_release_is_wire_compatible_with_v1() {
        let req = KanbanRequest {
            cmd: "kanban".into(),
            action: "cut".into(),
            name: Some("v1.0.0".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"kanban","action":"cut","name":"v1.0.0"}"#
        );
        let r: KanbanRequest =
            serde_json::from_str(r#"{"cmd":"kanban","action":"cut","name":"v1.0.0"}"#).unwrap();
        assert!(!r.release);
    }

    #[test]
    fn parse_kanban_args_cut_release_flag() {
        let req = match parse_kanban_args(
            &s(&["cut", "--release", "v0.5.1", "--project", "p2"]),
            None,
            None,
        )
        .unwrap()
        {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert!(req.release);
        assert_eq!(req.name.as_deref(), Some("v0.5.1"));
        assert_eq!(req.project.as_deref(), Some("p2"));
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""release":true"#), "{json}");
        // Plain cut stays record-only; uncut has no such flag.
        let plain = match parse_kanban_args(&s(&["cut", "v0.5.1"]), None, None).unwrap() {
            KanbanAction::Request(r) => r,
            _ => panic!("expected a request"),
        };
        assert!(!plain.release);
        assert!(parse_kanban_args(&s(&["uncut", "v0.5.1", "--release"]), None, None).is_err());
    }
}
