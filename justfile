# ipckit unified VX + just development & CI entry point
# Usage: vx just <recipe>  (or: vx just --list)

set shell := ["sh", "-cu"]
set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]

default:
    @vx just --list

# Verify the pinned VX and just toolchain (org-wide contract).
toolchain-ci:
    vx just --version
    vx lock --check

# Check Rust workspace compiles across all features
check:
    vx cargo check --workspace --all-targets

# Format Rust workspace
fmt:
    vx cargo fmt --all

# Check Rust formatting (CI mode — no writes)
fmt-check:
    vx cargo fmt --all -- --check

# Run Clippy across all workspace crates and targets
clippy:
    vx cargo clippy --workspace --all-targets -- -D warnings

# Run Rust workspace unit, feature, and doc tests
test-rust:
    vx cargo test --workspace
    vx cargo test -p ipckit --features async,backend-interprocess
    vx cargo test --doc

# Build editable Python extension into .venv and run pytest suite
[unix]
test-python:
    #!/usr/bin/env sh
    set -eu
    if [ ! -d .venv ]; then vx python -m venv .venv; fi
    .venv/bin/python -m pip install --disable-pip-version-check -q maturin pytest pytest-timeout
    PYO3_USE_ABI3_FORWARD_COMPATIBILITY=1 .venv/bin/python -m maturin develop --features python-bindings,ext-module
    .venv/bin/python -m pytest tests/ -v --timeout=60

[windows]
test-python:
    if (-not (Test-Path .venv)) { vx python -m venv .venv }
    & .\.venv\Scripts\python.exe -m pip install --disable-pip-version-check -q maturin pytest pytest-timeout
    $env:PYO3_USE_ABI3_FORWARD_COMPATIBILITY = "1"; & .\.venv\Scripts\python.exe -m maturin develop --features python-bindings,ext-module
    & .\.venv\Scripts\python.exe -m pytest tests/ -v --timeout=60

# Build Rust API docs with warnings denied
doc:
    vx cargo doc -p ipckit --no-deps --document-private-items

# Build pure-Python stubs-only fallback wheel for Python 3.7
build-py37-lite:
    vx python scripts/build_py37_pure_wheel.py

# Run full CI verification suite locally
test: fmt-check clippy test-rust test-python
