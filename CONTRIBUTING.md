# Contributing to scry

Thanks for contributing.

## Local setup

Prerequisites:

- Rust toolchain (`cargo`)
- `git`
- Interactive terminal (for running `scry`)

From a fresh clone:

```bash
cargo build --release --locked
cargo check --locked
```

## Commit message conventions

Conventional-commit-style prefixes keep the history readable:

- `feat:` user-facing feature work
- `fix:` bug fixes
- `chore:` maintenance, refactors, tooling, internal cleanups
- `docs:` documentation-only changes

Examples:

```text
feat: add keyboard shortcut help overlay
chore: simplify diff cache invalidation
docs: clarify install instructions
```

## Releases

Versioning is manual: bump `version` in `Cargo.toml`, then tag and push
`vX.Y.Z`. There is no automated publish step.

## Pull requests

- Keep PRs focused and describe the user-facing impact
- Run `just check` (or `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`) before opening/updating a PR; CI runs the same gate
- Update docs when behavior changes
