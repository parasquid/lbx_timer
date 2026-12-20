#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

printf 'Checking Rust formatting...\n'
cargo fmt --all -- --check

printf 'Running Clippy...\n'
cargo clippy --locked --all-targets -- -D warnings

printf 'Running serial Rust tests with Tiny-Skia...\n'
ICED_TEST_BACKEND=tiny-skia cargo test --locked --all-targets -- --test-threads=1

printf 'Running isolated Hubstaff mock tests...\n'
python3 -m unittest discover -s scripts -p 'test_mock_hubstaff.py'

printf 'Running release packaging tests...\n'
python3 scripts/test_release_package.py
