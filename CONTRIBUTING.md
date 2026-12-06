# Contributing to Plexar Studio

Thank you for your interest in contributing to Plexar Studio! This guide will help you get started.
Plexar Studio 3.0.0 is a Rust + TypeScript app. The earlier Python app (2.x) lives on the
`python` branch.

## Development Setup

1. **Clone the repository:**
   ```bash
   git clone https://github.com/NovemberFalls/plexar-studio.git
   cd plexar-studio
   ```

2. **Install the toolchains:** Rust (stable, with `clippy`) and Node.js 20+. Dictation is an
   optional feature (`--features studio-server/whisper`) that also needs cmake and libclang.

3. **Install frontend dependencies:**
   ```bash
   cd frontend && npm install
   ```

4. **Start the sidecar** (from the repository root):
   ```bash
   cargo run -p studio-server
   ```
   The server listens on port 8520 and keeps its data in `~/.plexar-studio-rust`.

5. **Start the frontend dev server:**
   ```bash
   cd frontend && npm run dev
   ```
   Vite proxies API calls to the sidecar on 8520.

## Code Style

### Rust
- Log with `tracing`; no `println!` in the sidecar.
- Every child process must be started through `crates/studio-server/src/process.rs`
  (`hidden_command` and friends) so no console window appears.
- Never block the async runtime: disk and process work belongs in `spawn_blocking`.
- `cargo clippy --workspace --all-targets -- -D warnings` must be clean.

### Frontend
- Strict TypeScript (`npx tsc --noEmit -p .`).
- **CSS:** Use hover utility classes defined in `index.css` instead of JavaScript `onMouseEnter`/`onMouseLeave` handlers.
- **React components:** Sidebar sub-components (`SessionItem`, `LocationNode`, `InstanceGroup`) must be defined at module scope, not nested inside parent components. Pass all dependencies via props.
- **Dialogs:** no `window.prompt`/`confirm`/`alert`; build an in-app dialog.
- **Themes:** two dark palettes are defined in `themeData`. Use the `useTheme` hook for theme context.

## Testing

```bash
cargo test --workspace
cd frontend && npm test
cd frontend && npx tsc --noEmit -p . && npm run lint
```
All must pass before submitting a PR.

## Pull Request Process

1. Fork the repository.
2. Create a feature branch from `master`.
3. Make your changes, ensuring all tests pass and lint is clean.
4. Submit a pull request against `master`.
5. CI (Windows and Linux) must pass before the PR will be reviewed.
6. A maintainer will review your PR and may request changes.

## Platform

The pre-built desktop app targets **Windows 10/11** (ConPTY). The sidecar also builds and runs
its tests on **Linux** (Unix PTY backend). Please test changes on Windows before submitting a
PR, especially anything touching `pty.rs`, `pty_manager.rs` or process spawning.

## License

By contributing to Plexar Studio, you agree that your contributions will be licensed under the GNU Affero General Public License v3.0.
