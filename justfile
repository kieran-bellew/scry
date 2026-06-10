# scry dev tasks — run `just` (or `just --list`) to see them.

# List the available recipes.
default:
    @just --list

# Full local gate, matching CI: format check, lint, test.
check: fmt-check lint test

# Run the test suite.
test:
    cargo test

# Clippy with warnings denied (matches CI).
lint:
    cargo clippy --all-targets -- -D warnings

# Format the workspace in place.
fmt:
    cargo fmt --all

# Check formatting without writing (matches CI).
fmt-check:
    cargo fmt --all --check

# Build + install the release binary so the `scryw` alias picks it up.
install:
    cargo install --path . --force

# Run scry from source against the current repo (pass extra args after `--`).
run *ARGS:
    cargo run -- {{ARGS}}
