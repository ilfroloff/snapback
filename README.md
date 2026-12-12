<p align="center">
  <img src=".github/assets/logo.gif" width="120" alt="snapback" />
</p>

# snapback [![Coverage Status](https://coveralls.io/repos/github/ilfroloff/snapback/badge.svg?branch=main)](https://coveralls.io/github/ilfroloff/snapback?branch=main)

Every Claude Code session and agent — one live board

![snapback demo](website/public/demo.gif)

Terminal board for Claude Code: every session, background agent and its subagents across your repos and worktrees, live. See which agent needs you, reply, fork or stop it without leaving, and find any session by what was said.

For developers who run Claude Code in many repos and worktrees at once.

- **One live board** — the repo and all its worktrees grouped by branch, `-a` for every repo, updating as agents write.
- **Agent status at a glance** — needs input, working, done, failed.
- **Subagents live** — a session's subagents show in the preview and update as they run.
- **Act without leaving** — `Ctrl-R` reply, `Ctrl-X f` fork, `Ctrl-X w` move to another worktree, `Ctrl-K` stop, `Ctrl-N` start a background agent (optionally one of your agents, model per message), `Enter` resume or attach and return to the board.
- **Find a session by what was said** — `Tab` searches transcripts and the preview jumps to the hit.
- **Background hand-off copies grouped** under one head, foldable into a single `(+N)` row.

## Why snapback over Claude Code alone

Claude Code is built for one session at a time. Run it across repos and
worktrees — or spawn a few background agents — and the picture scatters.
snapback puts it back together.

| | Claude Code alone | snapback |
| --- | --- | --- |
| `-p`, SDK and `/loop` sessions | hidden from the picker | shown (`--everything`) |
| Background agents | one at a time | all at once, live |
| Subagents | buried in the session | shown and followed live |
| Search | session names | inside full transcripts |
| Act on an agent | switch between picker and CLI | reply, fork, move, stop, start from one board |
| Scope | one project | every repo and worktree (`-a`) |

One board, everything live — no more grepping `~/.claude` to find which agent needs you.

## Install

```sh
npx snapback-tui install
# or
bunx snapback-tui install
```

Installs prebuilt binaries for macOS (arm64/x64) and Linux (x64/arm64) — no Rust toolchain needed. The npm package is `snapback-tui`; the commands it installs are `snapback` and `sb`. To install somewhere other than `~/.local/bin`, set `SNAPBACK_INSTALL_DIR`. To uninstall, delete the two binaries — `install` prints the exact command.

### From source

Needs the Rust toolchain ([rustup.rs](https://rustup.rs)):

```sh
# from a local checkout:
cargo install --path .

# or straight from GitHub, latest main:
cargo install --git https://github.com/ilfroloff/snapback

# or a specific pinned release:
cargo install --git https://github.com/ilfroloff/snapback --tag vX.Y.Z
```

Pick `vX.Y.Z` from the [Releases page](https://github.com/ilfroloff/snapback/releases).

### VS Code extension

Download the `.vsix` from the [Releases page](https://github.com/ilfroloff/snapback/releases) and install via **"Extensions: Install from VSIX..."** in VS Code. The extension opens snapback in a fullscreen terminal pane with one command — see [editors/vscode/README.md](editors/vscode/README.md) for details.

## Quick start

```sh
sb        # this folder's sessions
sb -p     # this project: the repo and all its worktrees
sb -a     # every folder, grouped repo → branch
```

| Key | Action |
| --- | ------ |
| `Tab` | search transcripts as well as names |
| `Enter` | resume or attach, then return to the board |
| `Ctrl-R` | quick reply |
| `Ctrl-K` | stop an agent |
| `Ctrl-N` | start a background agent |
| `Esc` | clear search / back from a subagent / quit |

All keys: `sb --help` · Full guide: [docs/GUIDE.md](docs/GUIDE.md)

## Safety

snapback reads your sessions; the only file it writes is its hidden-session list under `~/.config/snapback`. Delete always asks first.

## Requirements

`claude` on your `PATH`; macOS or Linux.

## Contributing

See [`AGENTS.md`](AGENTS.md).

## License

Apache-2.0 — see [LICENSE](LICENSE).
