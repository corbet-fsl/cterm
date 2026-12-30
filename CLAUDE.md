# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

ctrm is a high-performance terminal emulator written in pure Rust. It uses native AppKit/CoreGraphics on macOS and GTK4 on Linux/Windows.

## Build Commands

```bash
cargo build                              # Debug build
cargo build --release                    # Release build (LTO enabled)
cargo run --release                      # Build and run
./run.sh                                 # Quick build + run script

cargo test --all                         # Run all tests (macOS)
cargo test --workspace --exclude ctrm-cocoa  # Run tests (Linux/Windows)
cargo test -p ctrm-core                 # Run tests for a specific crate

cargo fmt --all                          # Format code
cargo fmt --all -- --check               # Check formatting

cargo clippy --workspace --all-targets   # Lint (macOS)
cargo clippy --workspace --exclude ctrm-cocoa --all-targets -- -D warnings  # Lint (Linux/Windows CI)
```

**Linux prerequisites**: `libgtk-4-dev libadwaita-1-dev libpango1.0-dev libcairo2-dev libglib2.0-dev`

## Architecture

```
crates/
├── ctrm-core/    # Terminal emulation: VT parser, screen buffer, PTY, Sixel graphics
├── ctrm-ui/      # UI abstraction traits (TerminalView, TabBar, Window)
├── ctrm-app/     # Application logic: config, sessions, upgrades, daemon reconnect
├── ctrm-cocoa/   # macOS native UI (AppKit, CoreGraphics)
├── ctrm-gtk/     # GTK4 UI (Linux, Windows, cross-platform)
├── ctrm-client/  # gRPC client for connecting to ctrmd daemon
├── ctrm-proto/   # Protobuf/gRPC service definitions
└── ctrm-headless/# ctrmd daemon: owns PTYs, sessions survive UI restarts
```

### Core Data Flow

1. `ctrmd` daemon owns PTY sessions; `ctrm` UI connects via gRPC
2. PTY data → daemon → gRPC stream → client `vte` parser → Screen buffer → UI renderer
3. User input → UI events → gRPC write → daemon → PTY

### Key Abstractions

- **Terminal** (`ctrm-core/term.rs`): High-level API combining Screen, Parser, and PTY
- **Screen** (`ctrm-core/screen.rs`): Display buffer with scrollback, selections, inline images
- **Grid** (`ctrm-core/grid.rs`): Efficient cell storage with attributes and hyperlinks
- **Parser** (`ctrm-core/parser.rs`): ANSI/VT sequence handling via `vte` crate
- **Config** (`ctrm-app/config.rs`): TOML configuration parsing

### Platform-Specific Code

- `ctrm-cocoa`: Uses `objc2-app-kit` for native macOS rendering
- `ctrm-gtk`: Uses `gtk4`, `cairo-rs` for cross-platform rendering
- Conditional compilation separates platform code; ctrm-cocoa is excluded on non-macOS builds

### Special Features

- **Daemon Architecture**: `ctrmd` owns all PTYs; sessions survive ctrm UI restarts/upgrades
- **Seamless Upgrades** (`ctrm-app/upgrade/`): Save window layout to temp file, spawn new binary, reconnect to daemon sessions
- **Graphics**: Sixel (`sixel.rs`), iTerm2 OSC 1337 (`iterm2.rs`), DRCS soft fonts (`drcs.rs`)
- **Streaming Files** (`streaming_file.rs`): Large file transfers spill to disk above 1MB

## Configuration

Config locations:
- macOS: `~/Library/Application Support/com.ctrm.terminal/`
- Linux: `~/.config/ctrm/`
- Windows: `%APPDATA%\ctrm\`

Files: `config.toml`, `sticky_tabs.toml`, `themes/*.toml`

## Workflow

### Committing (default: commit and push as you go)

Commit directly to `master` and `git push` after each logically complete change
that builds — do not leave work uncommitted and do not ask first. This overrides
the usual "branch first / commit only when asked" default. Run `cargo fmt --all`
before each commit, and keep commits scoped to one logical change.

### Release Process

Releases are cut manually. The whole workspace shares one version via
`[workspace.package]`; build the release binaries and publish them as a
Forgejo release for the `vX.Y.Z` tag.

1. Update `CHANGELOG.md` with a new `## [X.Y.Z]` section summarizing the
   changes since the last release.
2. Update `version` in `Cargo.toml` (under `[workspace.package]`); every member
   crate inherits it.
3. Run `cargo fmt --all`.
4. Commit the changelog + version bump.
5. Tag the commit: `git tag vX.Y.Z`.
6. Push commit and tag: `git push && git push origin vX.Y.Z`.

Never delete/recreate tags once pushed—they become releases with published
artifacts.
