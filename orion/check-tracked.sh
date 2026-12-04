#!/usr/bin/env bash
# Fails when a file the Orion harness reads under orion/ or crates/orion-*/ is
# not, or could silently stop being, in git:
#
# - an ignored file that is not committed (other than __pycache__/ and target/),
#   which a clean checkout lacks;
# - a committed file that an ignore rule matches, so a sibling added next to it
#   would be left out of the commit;
# - a baseline patch or a tier-3 input patch that orion/parity/tier2/cases.json
#   names but git does not track.
set -euo pipefail
cd "$(dirname "$0")/.."

status=0
report() {
    local what="$1" list="$2"
    if [ -n "$list" ]; then
        echo "check-tracked: $what:" >&2
        # Indents every line, which a parameter expansion can't.
        # shellcheck disable=SC2001
        sed 's/^/  /' <<<"$list" >&2
        status=1
    fi
}

paths=(orion 'crates/orion-*')
report "ignored and not committed (commit them, or narrow the ignore rule)" \
    "$(git ls-files --others --ignored --exclude-standard -- "${paths[@]}" | grep -Ev '(^|/)(__pycache__|target)/' || true)"
report "committed but matched by an ignore rule (add a negation for them)" \
    "$(git ls-files --cached --ignored --exclude-standard -- "${paths[@]}")"
report "baselines tier2/cases.json names that git does not track" \
    "$(comm -23 \
        <(jq -r '.repos[].cases[].expected // empty | select(. != "checked-in") | "orion/parity/" + .' \
            orion/parity/tier2/cases.json | LC_ALL=C sort -u) \
        <(git ls-files -- orion/parity/baselines | LC_ALL=C sort))"
report "tier-3 inputs tier2/cases.json names that git does not track" \
    "$(comm -23 \
        <(jq -r '.repos[] | .id as $r | .cases[] | select(.mutation == "fuzz")
                | "orion/parity/tier3/\($r)/\(.path).patch"' \
            orion/parity/tier2/cases.json | LC_ALL=C sort -u) \
        <(git ls-files -- orion/parity/tier3 | LC_ALL=C sort))"
exit "$status"
