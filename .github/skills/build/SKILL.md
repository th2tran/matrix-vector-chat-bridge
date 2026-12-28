---
name: build
description: Run Cargo builds, checks, and tests with the appropriate version bump.
---

# Cargo versioning

Before every explicitly invoked `cargo build`, `cargo check`, or `cargo test`
command in this repository:

1. Inspect the pending staged, unstaged, and untracked changes. Choose the bump
   based on their impact: `major` for breaking changes, `minor` for
   backward-compatible features, or `patch` for fixes and other changes.
2. From the repository root, run
   `python3 ./scripts/bump_version.py <major|minor|patch>` with the chosen
   bump. If it fails, stop and report the error instead of running Cargo.
3. Run the intended command as `command cargo build`, `command cargo check`,
   or `command cargo test`, preserving its arguments. This bypasses any
   interactive shell hook that would otherwise bump the version a second time.

Repeat this procedure before each such Cargo command, including retries. Keep
the resulting `Cargo.toml` and `Cargo.lock` version changes. Cargo subprocesses
started internally by a build do not require a separate manual bump.