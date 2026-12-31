#!/bin/sh
# Runs unit tests, then the end-to-end suites.
# The e2e suites need a Chrome/Chromium: set CHROME_PATH (see README).
# Optional: PLAYWRIGHT_DIR (a dir with @playwright/test + playwright.config.js)
# makes the `record` suite also run its exported spec under real Playwright.
set -e
cd "$(dirname "$0")/.."
# Isolate config discovery: a real ~/.chromium-mcp/config.json must not
# change what the suites see.
RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"; CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME CARGO_HOME
HOME="$(mktemp -d)"; export HOME
cargo build
cargo test
python3 tests/e2e/run_smoke_tools.py
python3 tests/e2e/run_profiles.py | grep -E "FAIL|FAILED|size"
if [ -z "$CHROME_PATH" ]; then
  echo "CHROME_PATH not set: skipping browser e2e suites"; exit 0
fi
for t in snapshot network guardrails policy locators record explore uimap observe tabs archive http; do
  echo "== e2e: $t"; python3 tests/e2e/run_$t.py | grep -E "FAIL|FAILED"
done
