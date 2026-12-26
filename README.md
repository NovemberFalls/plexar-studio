# Plexar Studio

A desktop workspace for Claude Code, Codex CLI and Antigravity CLI sessions. Run terminals side by side or in a scrolling layout grouped by project, with saved conversation history, session state, token usage and API-equivalent cost estimates. Native desktop app for Windows, written in Rust and TypeScript; the sidecar builds and tests on Linux.

**AGPL-3.0** · [Latest release](https://github.com/NovemberFalls/plexar-studio/releases/latest)

**3.0.0:** Plexar Studio is rewritten in Rust and TypeScript: same features, a sidecar that uses about a tenth of the memory, and much faster history loading. See the [release notes](CHANGELOG.md). The Python app (2.x) lives on the [`python` branch](https://github.com/NovemberFalls/plexar-studio/tree/python).

> **See it in action:** [watch the demo on X](https://x.com/Falls_November/status/2085765847985819687/video/1) for how Studio looks today and how to use it.

---

## Prerequisites

Install and authenticate at least one supported CLI. The desktop installer bundles the Studio server; building from source also needs the Rust toolchain and Node.js.

| Requirement | Check with | Install from |
|---|---|---|
| **Claude CLI** | `claude --version` | [claude.com/download](https://claude.com/download) or `npm install -g @anthropic-ai/claude-code` |
| **Codex CLI** | `codex --version` | [OpenAI Codex](https://github.com/openai/codex) |
| **Antigravity CLI** | `agy --version` | [antigravity.google](https://antigravity.google) |
| **Rust (stable)** | `cargo --version` | [rustup.rs](https://rustup.rs/) (source builds only) |
| **Node.js 20+** | `node --version` | [nodejs.org](https://nodejs.org/) (source builds only) |
| cmake + libclang | `cmake --version` | optional, only to build dictation (`--features studio-server/whisper`) |

Run `claude`, `codex` or `agy` in a terminal once to confirm authentication before starting Studio. All three CLIs run natively on Windows here; WSL is not required. Studio deliberately disables Claude's auto-updater inside sessions.

### Upgrading from 2.x

3.0.0 listens on port **8520** and keeps its data in `~/.plexar-studio-rust`. On first start it imports your 2.x settings, history, usage and pricing from `~/.plexar-studio` (the old folder is not modified). API keys are not copied automatically: open **Settings > Keys** and press **Import**. If you use a Cloudflare tunnel for remote access, point its public hostname at `http://127.0.0.1:8520`.

---

## Quick Start (from source)

```powershell
git clone https://github.com/NovemberFalls/plexar-studio.git
cd plexar-studio
npm --prefix frontend ci
cargo run -p studio-server                 # API on http://127.0.0.1:8520
```

In a second terminal, from the repository root:

```powershell
npm --prefix frontend run dev              # Vite on http://localhost:5174, proxies to 8520
```

Open **http://localhost:5174** and click **+** in the Projects drawer to create your first session.

The Python 2.x version is on the `python` branch (`git checkout python`); it uses port 8420 and its own setup instructions.

---

## Using It

### Sessions

Click **+** (or `Ctrl+Shift+N`), choose Claude Code, Codex or Antigravity, pick a working directory and a compatible model, and open. **Bypass permissions** is a per-session toggle; review it before enabling it.

The model picker follows the selected CLI. Existing sessions retain their CLI and native conversation identity when restored, including native Codex resumes. The active-session view distinguishes unavailable or last-known conversation data instead of assigning another session's messages or usage to it.

Antigravity sessions use your Google sign-in. "Account default" starts on the model saved in the CLI, and `/model` inside the session changes it. Studio does not read its transcript, token usage or limits (use `/usage` in the session), and an Antigravity session is not reopened after the backend restarts (use `/resume`).

Each pane header has two ways out:

- **`–` Hide** takes the pane off the grid and leaves the session running. It stays in the sidebar; click it there to bring it back with its output intact.
- **`×` End session** kills the terminal, then shows a 12-second **Undo** that resumes the same conversation.

Sessions never time out on their own. A session whose program has exited is cleared after about 30 seconds.

### Agent workers and Claude's agents

Two kinds of agent show up nested under a session in the sidebar:

**Workers** are real panes an agent started for itself, through Studio. Ask an agent in a pane to "use Studio workers" (the [`plexar-studio-workers`](skills/plexar-studio-workers/SKILL.md) skill), or run `/coordinator` for a small standing team. The parent row shows a count such as `2w`, and a `!` when a worker is waiting on you (a question, an approval, or Claude's *trust this folder?* prompt in a fresh worktree). Click a worker to open it in a pane and type into it like any other session. A worker running a plain shell is tagged `sh` and its pane shows **SHELL** rather than a working/idle state. Workers stay until the agent closes them or you do; **Hide** works on them too.

Limits are enforced by Studio, not left to the agent: one level deep, at most 8 workers per session, never more permission than the parent, and an agent cannot answer a question a worker is asking you.

**Claude's own agents** are the agents a Claude Code session runs inside itself with its Agent tool (for example during an orchestrated run). They have no terminal, so they are rows rather than panes: the task description, the model, and a dot (pulsing while running, green when done, grey if stopped without finishing). The parent row shows `running/total`, such as `1/3a`. Click one to read its latest output, which is its report once done. They clear themselves 30 minutes after finishing; running ones always stay listed.

How agents drive workers, and the HTTP routes behind both views, are under [HTTP API](#http-api-fastapi).

### Codex history

Scroll upward in a Codex pane to reach saved user and assistant messages automatically. Continue upward to load older messages. Scroll down past the newest saved messages, press Escape, or choose **Back to live terminal** to return. **Conversation history** remains available as a direct entry point.

This works in docked and popout panes and leaves the CLI running. Saved messages come from Codex's native conversation record; they are separate from raw terminal output and do not include every tool display. Terminal reconnects also replay a bounded 8 MiB output buffer. Truncated or unavailable history is labelled; restarting the backend does not preserve that in-memory raw-output buffer.

While saved history loads, the live terminal stays visible. Reopening uses cached messages while checking the current conversation; failed or timed-out requests offer **Refresh**. If you keep typing during the request, **Show saved messages** lets you open the result when ready without losing input focus.

### Layouts

`Ctrl+Shift+1` through `Ctrl+Shift+8` set how many panes are visible. `Ctrl+1`–`Ctrl+8` focus a pane.

- **3, 5 and 7** have a large featured cell. Which pane is featured only changes when you say so — via **Make featured** in the pane menu, or by dropping a pane into the big cell. Clicking into a terminal to type never reshuffles the grid.
- **Drag a pane header** onto another to swap them. **Drag a session from the sidebar** into any pane to place it there.
- **Pop out** any pane into its own OS window.
- In **scrolling layout**, click a project folder to jump to it. The folder highlight follows scrolling, and pane dragging stays within its folder. Switching layouts keeps terminal instances mounted.

### Sessions that talk to each other

The **Bridge** icon in any pane header opens three modes:

- **Relay** — one-shot. Send this session's latest reply, or a custom message, to another session.
- **Auto** — an autonomous loop between two sessions (a lead and a worker), bounded by a turn cap and stopped by a `BRIDGE-DONE` sentinel, by you, or by either session dying.
- **Channel** — hub topology: one lead, N workers. The lead sees all worker output; its own output broadcasts to every worker.

Delivery waits for the receiving session to be idle *and* for you to stop typing in it, so an injected message can never fragment what you're in the middle of writing. Large messages are handed off via a temp file rather than pasted, because a terminal input pipe drops bytes under a big fast burst.

Auto and Channel show a warning and a confirm-twice gate before starting. Panes in an active bridge glow.

### Fleet, attention and review

- **Needs you** (bell in the rail): panes waiting on an approval or an answer, with a count badge.
- **Run log** (rail): every finished agent and codex run, searchable. Entries are kept 90 days by default; set retention to 0 to keep them forever.
- **Review changes** (sidebar row button): the session's diff, with Accept (merge) or Reject (remove the worktree) for sessions in a linked worktree.
- **Fleet bar** (top of Fleet): live/busy/idle/waiting counts, interrupt every busy pane, or end all after a listed confirmation.
- **Settings > Harness setup / CLI health / Launch profiles**: shared MCP servers and permissions, installed CLI versions with update, and saved launch combos. Custom harnesses are defined through `/api/harnesses`.

### Cost, usage and reports

**Reports** (chart icon in the rail) covers spend by session, model, day and tool.

Prices are snapshotted daily from OpenRouter and **cost is frozen at ingest** — history never silently re-prices when a model's rate changes. Figures that were priced after the fact, or that have no known price, are labelled as such rather than being folded into a number that looks exact.

**Spend guardrails** (Settings ▸ Spend) can warn or block at a cap, with real and API-equivalent spend tracked separately — under a subscription, an Anthropic turn is not money billed, and the caps reflect that. Blocks apply to bridges and new sessions; **interactive typing is never blocked**. If the underlying pricing isn't trustworthy enough to hard-block on, a block downgrades to an alert and says so.

Subscription limits follow the focused session: Claude account utilization or the quota windows observed in that Codex session. Codex headers show the current context ring separately from cumulative tokens. API-equivalent estimates are not subscription charges and exclude tools, Fast mode and regional price adjustments; unsupported pricing remains unknown.

Reports tables and the Diagnostics log viewer fill the available space. Diagnostics offers **ALL** to read retained logs, including rotated files, within the retention limit.

### Engine (local and alternate providers)

**Engine** (CPU icon) shows what your selected inference provider is doing right now — live requests, loaded models, and an API explorer. Providers are registered server-side and **their URLs and credentials never reach the browser**.

Studio can optionally own a local vLLM container's lifecycle (off by default), or simply observe an engine you run yourself. LM Studio and OpenRouter are also supported. Claude Code is model-agnostic underneath; Studio makes the swap a dropdown.

### Files, clipboard, search

Drag files onto any pane to upload (up to 50 MB each: code, images, PDFs, JSON, CSV, …) — the path is pasted into the prompt. `Ctrl+V` pastes text, or uploads a clipboard image and pastes its path. `Ctrl+Shift+V` and `Alt+V` also request clipboard paste, with a native Windows image fallback when browser clipboard access is unavailable. Paste failures are shown in a notification; reconnect or session changes require pasting again in the intended pane. Pasting an image does not submit the prompt. `Ctrl+Shift+F` searches terminal scrollback.

### Tasks (Plexar Framework preview)

The **Tasks** view is a window onto Plexar Framework, our task framework for queuing and
running agent work across repos. The framework is still being built and isn't public yet, so
for most people Tasks will say it isn't running. We'll open-source it when it's ready.

### Keyboard shortcuts

The full, verified list is in **Settings ▸ Keybindings** — it is generated from the code that actually handles the keys, so it does not drift. Highlights:

| Shortcut | Action |
|---|---|
| `Ctrl+Shift+N` | New session |
| `Ctrl+Shift+E` | Toggle the Projects drawer (`Ctrl+Shift+B` also works) |
| `Ctrl+Shift+1`–`8` | Show 1–8 panes |
| `Ctrl+1`–`8` | Focus pane 1–8 |
| `Ctrl+Shift+F` | Search in the focused terminal |
| `Ctrl+C` | Copy selection, or interrupt when nothing is selected |
| `Ctrl+V` / `Ctrl+Shift+V` / `Alt+V` | Paste clipboard text or image |
| `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | Terminal zoom in / out / reset |

Remapping is not wired yet. `Ctrl+K` opens the Projects drawer and focuses its filter; the command palette itself is not built.

### Themes

Two dark palettes ship: **VA Night** and **Plexar Studio Blue**. Settings ▸ Appearance also lets you override individual design tokens and save named palettes of your own.

---

## MCP Servers

Sessions use the [MCP servers](https://modelcontextprotocol.io/) configured for their selected CLI. Configure Claude Code, Codex and Antigravity through their respective CLI settings.

Find servers via the [official registry](https://registry.modelcontextprotocol.io/) or the [reference implementations](https://github.com/modelcontextprotocol/servers).

---

## Configuration

Most settings live in the app (**Settings**, gear icon) and persist to `~/.plexar-studio-rust/settings.json`. The path is shown in the UI.

A few are environment variables read by the sidecar at startup:

| Variable | Default | Description |
|---|---|---|
| `HOST` | `127.0.0.1` | Bind address. See the security note below before changing this. |
| `PORT` | `8520` | Server port |
| `CLAUDE_CLI_PATH` | none | Full path to the `claude` executable, if it isn't discoverable |
| `CODEX_CLI_PATH` | none | Full path to the `codex` executable, if it isn't discoverable |
| `ANTIGRAVITY_CLI_PATH` | none | Full path to the `agy` executable, if it isn't discoverable |
| `OPENROUTER_API_KEY` | none | Enables OpenRouter models |
| `COCKPIT_PRICING_REFRESH_HOURS` | `24` | How often to poll for model prices |

Provider and local-engine variables (`COCKPIT_PLEXAR_*`, `COCKPIT_VLLM_*`, `COCKPIT_LMSTUDIO_URL`, ...) are read at startup, each with a default.

### Security note on `HOST`

The server has **no authentication**. It binds loopback only, and every route plus the terminal WebSocket is protected by a browser-origin guard: an origin allowlist *and* a loopback `Host` check, because loopback alone is not a trust boundary against a browser you happen to be using.

Setting `HOST=0.0.0.0` exposes it to your network and stands the `Host` check down deliberately (a loud warning is logged at startup). Do that only on a network you control.

---

## HTTP API

The desktop app is a window over a local Rust (axum) server, so everything the UI does can also be scripted. While Studio is running, the route reference is at **<http://127.0.0.1:8520/docs>**.

```bash
# List sessions
curl http://127.0.0.1:8520/api/terminals

# Start a Claude Code session in a folder
curl -X POST http://127.0.0.1:8520/api/terminals -H "Content-Type: application/json" -d '{"name": "api-demo", "workdir": "C:/Code/my-project", "harness": "claude-code"}'

# Run a slash command in a session
curl -X POST http://127.0.0.1:8520/api/terminals/<id>/command -H "Content-Type: application/json" -d '{"command": "/status"}'
```

Terminal I/O streams over `WS /ws/terminal/{id}`: raw keystrokes in, terminal output out.

---

## Building the Desktop App Yourself

From the repository root, in PowerShell:

```powershell
./scripts/build-installer.ps1
```

This builds the frontend, then the release sidecar and `plexar-studio-cli` (the sidecar embeds the frontend, so the order matters), copies them into `app/binaries/`, and runs the Tauri NSIS build. The result is an **unsigned** local installer. Signed releases use `scripts/release.ps1`; see [RELEASING.md](RELEASING.md).

---

## Project Structure

```
Cargo.toml            workspace
crates/studio-server/ the sidecar: routes, PTYs, state tracking, stores
crates/studio-cli/    plexar-studio-cli, the agent CLI used by worker sessions
app/                  Tauri desktop shell
frontend/             React + TypeScript UI (vite, vitest)
scripts/              installer and release scripts
skills/               agent skill for spawning workers
```

---

## Testing

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
npm --prefix frontend test
npx --prefix frontend tsc --noEmit -p frontend
npm --prefix frontend run lint
```

All of it runs on push and PR via GitHub Actions (Windows and Linux).

---

## Troubleshooting

**"Could not find the `claude` CLI"** — Studio searches `PATH` first, then standard install locations (`~/.local/bin`, the npm global dir, `%LOCALAPPDATA%\Programs\claude`, `/usr/local/bin`, Homebrew). In order of likelihood:

1. **Not installed.** Install it and verify with `claude --version`.
2. **Studio's `PATH` is stale.** The common case: Studio was already running, or was launched from Explorer or a long-lived shell whose `PATH` predates the install. **Fully quit and relaunch.**
3. **Installed somewhere nonstandard.** Set `CLAUDE_CLI_PATH` to the full path before launching.

The error message lists every directory that was searched — read it before guessing.

**"[Session ended]" immediately** — inspect Diagnostics and run the selected `claude`, `codex` or `agy` CLI manually in the same working directory to see its startup error. Confirm authentication and executable selection.

**Port 8520 already in use** — if it is another Plexar Studio, the new one attaches to it. If something else holds the port, Studio names it and refuses to touch it; stop it or set `$env:PORT="9000"` before `cargo run -p studio-server` (and update Vite's development proxy).

**A pane says the backend is down and never recovers** — if it instead says the origin was refused, that is the origin guard, and reloading the app fixes it. The two are distinguished deliberately, because waiting fixes one and never fixes the other.

---

## Privacy

Studio stores its own settings and records locally (`~/.plexar-studio-rust/`) and reads native CLI conversation records from their local storage. The selected CLI sends prompts and code to its configured provider as part of normal operation. Studio does not operate a hosted session service.

For accuracy, Studio does make a small number of outbound requests, all of which you can see in the source:

- **openrouter.ai** — daily model *price list* poll for reference cost estimates. No usage data is sent by that poll.
- **api.anthropic.com** — reads your subscription utilization, using the Claude CLI's own stored token. Read-only; Studio never refreshes or rotates that token.
- **github.com** — the desktop app's update check on launch.
- Any **provider you configure yourself** (a local engine, OpenRouter) receives the traffic you direct to it. Nothing is sent to a provider you have not selected.

No telemetry, no analytics, no account.

---

## Tech Stack

| Layer | Technology |
|---|---|
| Backend | Rust (axum, tokio), ConPTY on Windows / Unix PTY |
| Frontend | React, strict TypeScript, Vite, xterm.js, Tailwind CSS |
| Desktop | Tauri 2 (Rust + WebView2) |
| Storage | SQLite (usage, pricing) |
| Packaging | NSIS installer |

---

## Support & Contributing

Open an [issue on GitHub](https://github.com/NovemberFalls/plexar-studio/issues), or use the **Support** link at the bottom of the sidebar, which opens the [BITS service desk](https://desk.boord-its.com).

Contributions welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).

---

## History

Earlier versions (as Claude Cockpit) included an **Orchestrator Mode**: one Claude session directing others via MCP and a file-based workspace. It was removed in v1.1.0 — routing agent-to-agent communication through a browser-facing HTTP server added latency and coupling that made it fragile. The idea returned in a better shape as the session **Bridge** and **Channel** features described above, which talk to PTYs directly.

---

## License

Plexar Studio is licensed under the [GNU Affero General Public License v3.0](LICENSE).

Copyright (c) 2026 NovemberFalls
