#!/bin/sh
# Fails unless the four places that name mdya's Rust version name the same
# major.minor version. Run it from the repository root. `just check` and the
# `rust-version-check` job in `ci.yml`, which says why the four must agree,
# both run it.
#
# It uses only the shell and standard POSIX tools, so that `just check` needs
# nothing more installed. That is why it reads the two TOML files line by line
# instead of parsing them: it looks for a `[table]` header and, below it, a
# `key = "value"` line without escapes. Other valid TOML, such as an inline
# table or a multi-line string above the value, can fail the check.

set -eu

fail() {
    if [ "${GITHUB_ACTIONS:-}" = true ]; then
        echo "::error::$1"
    else
        echo "error: $1" >&2
    fi
    exit 1
}

# Usage: toml_string FILE TABLE KEY
# Prints the string that KEY has in [TABLE]; fails unless there is exactly one.
toml_string() {
    awk -v header="[$2]" -v key="$3" '
        BEGIN {
            string = "(\"[^\"\\\\]*\"|\047[^\047]*\047)"
            item = "^[ \t]*" key "[ \t]*=[ \t]*" string "[ \t]*(#.*)?$"
        }
        { sub(/\r$/, "") }
        /^[ \t]*\[/ {
            split($1, before_comment, "#")
            in_table = (before_comment[1] == header)
        }
        in_table && $0 ~ item {
            split($0, part, /["\047]/)
            print part[2]
            found++
        }
        END { exit found != 1 }
    ' "$1"
}

# Usage: readme_version FILE LABEL SUFFIX
# Prints the version in the "- Rust <version> SUFFIX" line of the build
# prerequisites, which run from the LABEL line to the next heading; fails
# unless there is exactly one of each line.
readme_version() {
    awk -v label="$2" -v item="^- Rust [0-9]+[.][0-9]+([.][0-9]+)? $3" '
        { sub(/\r$/, "") }
        /^#/ { in_section = 0 }
        in_section && $0 ~ item {
            print $3
            versions++
        }
        $0 == label {
            in_section = 1
            labels++
        }
        END { exit !(labels == 1 && versions == 1) }
    ' "$1"
}

channel=$(toml_string rust-toolchain.toml toolchain channel) ||
    fail "rust-toolchain.toml: expected one 'channel' string in [toolchain]"
rust_version=$(toml_string Cargo.toml workspace.package rust-version) ||
    fail "Cargo.toml: expected one 'rust-version' string in [workspace.package]"
readme=$(readme_version README.md "Prerequisites:" "or later") ||
    fail "README.md: expected one 'Prerequisites:' line, and one '- Rust <version> or later' line before the next heading"
readme_ja=$(readme_version README.ja.md "前提:" "以降") ||
    fail "README.ja.md: expected one '前提:' line, and one '- Rust <version> 以降' line before the next heading"

echo "rust-toolchain.toml (channel): $channel"
echo "Cargo.toml (rust-version): $rust_version"
echo "README.md: $readme"
echo "README.ja.md: $readme_ja"

distinct=$(printf '%s\n' "$channel" "$rust_version" "$readme" "$readme_ja" |
    cut -d. -f1,2 | sort -u | wc -l)
[ "$distinct" -eq 1 ] ||
    fail "these places name different Rust versions; make them name the same major.minor version"
