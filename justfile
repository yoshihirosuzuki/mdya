default:
    @just --list

# CI runs every step of `check` but the advisory scan per pull request
# (`ci.yml`). The scan is a scheduled monitor there (`audit.yml`), not a
# pull-request gate, so a local run is the only per-change signal for it.
#
# CI also runs `lockfile-check` and `release-workflow-check` per pull request.
# They stay out of `check`, because each needs a tool that most changes have
# no use for.

# The cargo-audit check runs first even though the scan itself runs last: it
# is the only step that fails on a missing tool rather than on the code, and
# learning that after a cold-cache `cargo test --workspace` costs half an hour.

# Rust version check + format check + lint + test + advisory scan.
check: _require-cargo-audit rust-version-check fmt-check lint test audit

# Check that every place that names the Rust version agrees.
rust-version-check:
    sh .github/scripts/rust-version-check.sh

# Verify formatting.
fmt-check:
    cargo fmt --all --check

# Apply formatting.
fmt:
    cargo fmt --all

# Run clippy in workspace, warnings are errors. This also checks the stdout,
# environment variable, and panic rules in Cargo.toml `[lints.clippy]` and
# clippy.toml.
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Run the full test suite.
test:
    cargo test --workspace

# Most integration tests under tests/ are ignored by default, each one that
# runs a real embedding model among them, and neither `check` nor CI runs
# them. `--test '*'` selects the integration tests only, and leaves out the
# ignored tests and doc examples in src/: some of those fetch up to 2.3 GB for
# each model or need Ollama, and are run by hand as their modules describe.
# The first run fetches two embedding models into target/: the default one,
# about 150 MB, and a second one of about 90 MB.

# Run the integration tests that are ignored by default.
integration:
    cargo test --test '*' -- --ignored

# The advisory database is fetched over the network on every run: a stale copy
# would miss exactly the advisories published since the last run. Offline, run
# `cargo audit --no-fetch --stale` by hand — `--no-fetch` alone still errors
# once the local database is 90 days old. This recipe is part of `check` even
# though it needs the network: the scan takes seconds, and a dependency bump
# that pulls in a vulnerable crate should not have to wait for the nightly job
# to surface.

# Scan deps against RustSec; needs cargo-audit and network access.
audit: _require-cargo-audit
    cargo audit --deny warnings

_require-cargo-audit:
    @command -v cargo-audit >/dev/null || { echo "cargo-audit not found; install it with: cargo install cargo-audit --locked"; exit 1; }

# The two recipes below stop unless the tool is at the version that CI
# installs, which they read from the workflow that installs it. What `gh
# actions-lock --verify` rejects differs between versions, so another version
# could pass here and fail in CI. dist refuses to run at a version other than
# `cargo-dist-version`, but then tells you to run `dist init`, which changes
# `dist-workspace.toml`.

# Verify actions.lock; needs a logged-in gh, gh-actions-lock and network access.
lockfile-check: _require-gh-actions-lock
    gh actions-lock --verify

# `gh extension install` leaves another version that is already installed in
# place, even with `--pin`, so that one has to be removed first.
_require-gh-actions-lock:
    @want=$(sed -n 's/.*gh-actions-lock --pin //p' .github/workflows/lockfile-check.yml); \
    found=$(gh actions-lock --version 2>/dev/null); \
    [ "$found" = "actions-lock version $want" ] || { echo "gh-actions-lock $want is needed (found: ${found:-none}); install it with: ${found:+gh extension remove actions-lock && }gh extension install github/gh-actions-lock --pin $want"; exit 1; }

# Check release.yml against dist-workspace.toml; needs cargo-dist and network access.
release-workflow-check: _require-dist
    dist generate --check

_require-dist:
    @want=$(sed -n 's|.*/cargo-dist/releases/download/v\([^/]*\)/.*|\1|p' .github/workflows/release-workflow-check.yml); \
    found=$(dist --version 2>/dev/null); \
    [ "$found" = "cargo-dist $want" ] || { echo "cargo-dist $want is needed (found: ${found:-none}); install it with: cargo install cargo-dist --locked --version $want"; exit 1; }

# Print the dependency tree with features enabled, for native-dep auditing.
inspect-deps:
    cargo tree -e features
