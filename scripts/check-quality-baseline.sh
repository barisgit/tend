#!/usr/bin/env bash
set -euo pipefail

# Measure tracked Rust sources in the working tree, including staged additions.
measurements=$(
    git ls-files --deduplicate -z -- '*.rs' |
        while IFS= read -r -d '' path; do
            [[ -f "$path" ]] || continue
            awk -v path="$path" '
                {
                    source = $0
                    gsub(/"([^"\\]|\\.)*"/, "\"\"", source)
                    sub(/\/\/.*/, "", source)
                    if (source !~ /^[[:space:]]*#!?\[/ && attribute == "") next
                    attribute = attribute " " source
                    if (source !~ /\][[:space:]]*$/) next

                    # Count lint names, not reasons. One attribute can expect several lints.
                    while (match(attribute, /(\[|,)[[:space:]]*expect[[:space:]]*\([^)]*\)/)) {
                        lints = substr(attribute, RSTART, RLENGTH)
                        attribute = substr(attribute, RSTART + RLENGTH)
                        sub(/reason[[:space:]]*=.*/, "", lints)
                        expects += gsub(/clippy[[:space:]]*::[[:space:]]*(too_many_lines|cognitive_complexity)[[:space:]]*[,)]/, "", lints)
                    }
                    attribute = ""
                }
                END { printf "%d\t%d\t%s\n", NR, expects, path }
            ' "$path"
        done
)

awk -F '\t' '
    FILENAME == ARGV[1] { limit[$2] = $1; next }
    NF {
        expects += $2
        actual[$3] = $1
        if ($1 > 600) {
            cap = ($3 in limit) ? limit[$3] : 600
            if ($1 > cap) {
                printf "%s: %d lines, allowed %d\n", $3, $1, cap
                failed = 1
            }
        }
    }
    END {
        actual["quality baseline expects"] = expects
        if (expects > limit["quality baseline expects"]) {
            printf "quality baseline expects: %d, allowed %d\n",
                expects, limit["quality baseline expects"]
            failed = 1
        }
        for (key in limit) {
            if (actual[key] < limit[key]) {
                printf "%s: quality baseline is stale (%d recorded, %d now); prune quality-baseline.tsv\n",
                    key, limit[key], actual[key]
                failed = 1
            }
        }
        exit failed
    }
' quality-baseline.tsv - <<< "$measurements"
