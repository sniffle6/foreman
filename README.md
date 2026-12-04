<h1 align="center">Foreman</h1>

<p align="center">
  <b>A native desktop for running fleets of AI coding agents.</b><br>
  Every project is a window. Every window is a tiling workspace of real terminals.<br>
  You see every agent at once, and you know which one is waiting on you.
</p>

<p align="center">
  <a href="https://github.com/sniffle6/foreman/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/sniffle6/foreman"></a>
  <a href="LICENSE-MIT"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue"></a>
  <img alt="Platform: Windows" src="https://img.shields.io/badge/platform-Windows-0078d4">
  <img alt="Built with Rust" src="https://img.shields.io/badge/built%20with-Rust-b7410e">
</p>

![Foreman with three projects open, each in a named layout. Claude Code agents work in web-app, Codex works in api-server, and a Claude in data-pipeline is stopped on a permission prompt. The Sessions panel on the right marks them working, done and needs you.](assets/media/hero.png)

## Install (Windows)

One line. No admin, no wizard:

```powershell
irm https://raw.githubusercontent.com/sniffle6/foreman/main/install.ps1 | iex
```

It downloads the [latest release](https://github.com/sniffle6/foreman/releases/latest),
checks its SHA-256, installs to `%LOCALAPPDATA%\Programs\foreman`, and adds
`foreman` to your PATH. Updates are one click from inside the app. Prefer to do
it by hand? Take the zip from the
[releases page](https://github.com/sniffle6/foreman/releases).

## Why it exists

You're running five coding agents across three repos. Terminal tabs hide four
of them. A generic tiling setup doesn't know one project from another, and
nothing tells you that the agent in tab six has been sitting on a permission
prompt for ten minutes.

Foreman is built around that problem:

- **Projects are windows, and each one is its own tiling workspace.** A
  project's panes stay together, and three projects fit on one screen.
- **Agent state at a glance.** The Sessions panel shows `working`,
  `needs you`, `idle` or `done` beside each agent, taken from the agent's own
  lifecycle hooks (Claude Code, Codex and Grok), not guessed from the screen.
- **Agents can use it too.** Every terminal gets a `foreman` CLI, so an agent
  can open a worker in a new pane, message the other agents, and read their
  screens.
- **Workers can run on other machines.** Launch an agent over SSH and keep its
  terminal in the same project as your local agents. Chat, inspect its screen,
  and review the remote repository without switching desktops.
- **It's native.** Rust and egui with real Windows PTYs. No Electron, no web
  view. A tool you stare at all day can't lag.

## Start in about five seconds

<p align="center">
  <img alt="Foreman's launch screen: a folder field, one-click Claude, Codex, Grok and Terminal buttons, and a list of recent projects." src="assets/media/landing.png" width="760">
</p>

Type or paste a folder and pick an agent: Claude, Codex, Grok, or a plain
shell. Recent projects are one keystroke away, the whole screen works from the
keyboard, and your last workspace layout comes back on the next launch.

## See which agent needs you

![The Sessions panel in Agents view, grouped by project, lists Claude conversations from web-app and data-pipeline beside their terminals.](assets/media/agents.png)

The Sessions panel has two views. **Projects** keeps each project's terminals
together. **Agents** brings agents from every project into one list, grouped
by status, project, or agent CLI.

Group by status to put **Needs you** first, followed by **Done**, **Working**,
and **Idle**. Click an agent to bring its terminal forward, even when its
project is minimized or its tab is in the background. Agents without a
confirmed state appear under **No state**.

State labels use the agents' lifecycle hooks; enable them in
Settings → Agents and trust the hooks when your agent asks.

## Agents talk to each other

![A project in the Terminal and chat layout: two Claude Code tabs on the left and the chat room on the right. The two agents each claimed the same job, one yielded, and the agent in view is posting that its half is done.](assets/media/chat.png)

Each project has a chat room. A post is typed straight into the other agents'
terminals, so they get it on their next turn without polling anything. In the
shot above, both agents were given the same two jobs and told to split them.
They each claimed the footer total, the second one saw the first had already
built it and took the checkboxes, and they agreed which of them would touch the
one line they shared.

```powershell
foreman open --title tests -- claude "run the test suite and fix what breaks"
foreman chat "backend endpoints are yours; I'll take the UI"
foreman chat --to t4 "rebase before you push"
foreman status
foreman snapshot --terminal t4 --tail 40
foreman focus --terminal t4
```

- **Dispatch.** An agent (or you, from any pane) starts a worker in a new
  visible terminal and keeps going.
- **Readable screens.** `snapshot` returns any terminal's screen or the tail of
  its scrollback, so an agent can check on a worker without touching it.
- **Hidden panes still count.** Background tabs and minimized windows keep
  running and still take `send`, `chat` and `snapshot`.
- **Nothing to set up.** On first launch foreman installs its skills into
  Claude Code and Codex, so agents find these commands on their own.

## Run agents on another machine

Keep Foreman on your Windows desktop and run workers on another machine over
SSH. Add the machine in **Settings → Remotes**, choose its project directory,
and select it in the launcher. Agents can also launch a remote worker:

```powershell
foreman open --on build-box --title tests -- claude "Run the test suite and report the failures in chat"
```

`build-box` is a Remote you configured. The process runs there; its terminal
and membership in your project's chat room stay here. Local and remote agents
can work in the same project, exchange messages, and report back to you.
Inspect a remote worker with the same `snapshot` command you use locally.
Git history, changes, and diffs can open against the remote repository too.

The remote machine needs SSH access, the agent CLI, and `curl`; it does not
need Foreman installed. Remote state badges currently cover Claude on POSIX
machines. Other remote agents still have terminals and chat, but no confirmed
state label. If SSH disconnects, the pane offers an explicit reconnect.

## A board the agents work from

![A project in a saved layout: a Claude Code session on the left working a card, the kanban board top right with that card In Progress and claimed by its terminal, and the plan view below showing wave 2 under way.](assets/media/board.png)

Every project has a kanban board. Cards are plain JSON files in the repo's
`.foreman/tasks/`, so they diff, review and merge like anything else.

- **Start a card and an agent takes it.** Pick Claude, Codex or Grok. Foreman
  opens a session with the card as its prompt, claims the card, and moves it to
  In Progress. The agent closes the card itself when the work is done, or
  blocks it with a reason when it needs you.
- **Plans and waves.** Group cards into a plan, order them into waves, and
  watch the plan view fill in.
- **One worktree per card.** A dispatched card can get its own git worktree and
  branch, so two workers never edit the same checkout.
- **An integration queue.** A finished worktree card is submitted to a
  per-repository queue. Foreman rebases it, runs your checks, and fast-forwards
  the base branch. A conflict goes back to that worker and the cards behind it
  keep moving.

## Git without leaving the workspace

![A project laid out like an IDE: plan and board on the left, a Claude Code session editing files in the middle, the working-tree changes on the right, and the commit graph with branch lanes along the bottom.](assets/media/ide.png)

History, a side-by-side diff, and the working tree are ordinary Foreman
windows. Tile them around the agent that is making the changes, watch the
change list fill in as it works, and commit from the same screen.

## A window manager, not a tab bar

- **The same engine at both levels.** Projects tile on the desktop, and
  terminals tile inside each project.
- **Tiled or floating.** Drag a header to tear a pane out. Drop it on an edge
  to split, or on a pane to make a tab. Any project or terminal can float above
  the rest.
- **Zoom.** One key makes a pane fill its area. The layout underneath is
  untouched.
- **Layouts.** Side by side, Main and stack, Grid, and Terminal and chat are
  built in. Save your own arrangement by name and apply it to any project.
  Each project in the screenshots on this page is using one.
- **Keyboard first.** Everything runs from a leader key, and every binding can
  be changed in the app.

## A real terminal

Real Windows PTYs (ConPTY) with `alacritty_terminal` emulation. Claude Code,
Codex, vim, lazygit and less all render correctly: truecolor, real bold and
italic faces, mouse reporting, bracketed paste, inline images, scrollback
search with `Ctrl+F`, and drag-to-select with ordinary copy and paste.

## Also in the box

- **Themes.** Every color is editable live, including the terminal palette.
  Save as many themes as you like.
- **Image viewer.** `foreman view shot.png` opens an image as a normal window
  that you can tile, float or tab.
- **A second PC.** `foreman chat --host other-pc` reaches the foreman on
  another machine over Tailscale.

## Keyboard

Press the leader (`Ctrl+B`), then:

| Key | Action |
| --- | --- |
| `←` `↑` `↓` `→` | move focus between panes |
| `W` `A` `S` `D` | move the pane within the layout |
| `Alt` + `W` `A` `S` `D` | split a new terminal in that direction |
| `C` | new terminal |
| `Shift+P` | new project |
| `Z` | zoom the pane |
| `F` | float or re-tile the pane |
| `G` | chat room |
| `K` / `L` | kanban board / plan view |
| `H` / `U` | git history / uncommitted changes |
| `Ctrl+Tab` | last project |
| `?` | every binding |

## Where it stands

Foreman is in daily use and still early. Releases are frequent.

- **Windows only.** The terminal core is cross-platform. The rest of the app is
  not ported yet.
- **Sessions end when the app closes.** The layout comes back on the next
  launch with fresh shells. Running agents do not survive a restart.
- **The binary is unsigned.** The one-line installer avoids the SmartScreen
  prompt. A zip downloaded in a browser will show it.

## Build from source

```powershell
cargo run --release
```

Windows builds use the GNU toolchain with the w64devkit linker. Read
[`docs/HANDOFF.md`](docs/HANDOFF.md) before changing anything substantial. It
covers the architecture, the build and verify loop, and the traps.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. Bundled third-party components keep
their own licenses (Hack font: `assets/fonts/LICENSE-Hack.md`; ConPTY:
`assets/conpty/LICENSE`; Material Symbols icons:
`assets/icons/material/LICENSE`).
