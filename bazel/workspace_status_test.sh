#!/usr/bin/env bash
# Checks the versions bazel/workspace_status.sh stamps, with and without
# MONOREPO_PRERELEASE, for a commit after a weekly tag and for a repository
# without one. Each case runs in a git repository the test creates, with no
# user or system git config.

set -o errexit -o nounset -o pipefail

status_script="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"

export HOME="${TEST_TMPDIR}/home"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
unset XDG_CONFIG_HOME
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
export GIT_AUTHOR_DATE="2026-02-03T12:00:00Z" GIT_COMMITTER_DATE="2026-02-03T12:00:00Z"
unset MONOREPO_PRERELEASE
mkdir -p "${HOME}"

failures=0

# Runs the status script in repository $1 with MONOREPO_PRERELEASE=$2 and
# checks key $3 against $4. In $4, `SHA8` stands for the first 8 characters of
# the commit and `SHA` for git's short form of it.
expect() {
    local repo=$1 prerelease=$2 key=$3 want=$4 got sha
    sha=$(git -C "${repo}" rev-parse HEAD)
    want=${want//SHA8/${sha:0:8}}
    want=${want//SHA/$(git -C "${repo}" rev-parse --short HEAD)}
    got=$(cd "${repo}" && MONOREPO_PRERELEASE=${prerelease} "${status_script}" | awk -v key="${key}" '$1 == key {print $2}')
    if [[ "${got}" != "${want}" ]]; then
        echo "FAIL: ${repo##*/} MONOREPO_PRERELEASE=${prerelease} ${key}: got ${got:-nothing}, want ${want}" >&2
        failures=$((failures + 1))
    fi
}

new_repo() {
    local repo="${TEST_TMPDIR}/$1"
    git init --quiet "${repo}"
    git -C "${repo}" commit --quiet --allow-empty -m first
    echo "${repo}"
}

tagged=$(new_repo tagged)
git -C "${tagged}" tag 2026.5
git -C "${tagged}" commit --quiet --allow-empty -m second
git -C "${tagged}" commit --quiet --allow-empty -m third
# The status script's own describe ignores v-tags, so a pre-release tag on HEAD
# changes nothing.
git -C "${tagged}" tag v2026.5.2-pre

for prerelease in "" false; do
    expect "${tagged}" "${prerelease}" STABLE_MONOREPO_VERSION "2026.5.2+SHA"
    expect "${tagged}" "${prerelease}" STABLE_MONOREPO_SHORT_VERSION "2026.5.2"
    expect "${tagged}" "${prerelease}" STABLE_MONOREPO_IMAGE_TAG_VERSION "2026.5.2-SHA"
done
expect "${tagged}" true STABLE_MONOREPO_VERSION "2026.5.2-pre+SHA"
expect "${tagged}" true STABLE_MONOREPO_SHORT_VERSION "2026.5.2-pre"
expect "${tagged}" true STABLE_MONOREPO_IMAGE_TAG_VERSION "2026.5.2-pre-SHA"

# No weekly tag: the version comes from the commit date, ISO week 6 of 2026.
untagged=$(new_repo untagged)
expect "${untagged}" "" STABLE_MONOREPO_VERSION "2026.6.0+SHA8"
expect "${untagged}" "" STABLE_MONOREPO_SHORT_VERSION "2026.6.0"
expect "${untagged}" true STABLE_MONOREPO_VERSION "2026.6.0-pre+SHA8"
expect "${untagged}" true STABLE_MONOREPO_SHORT_VERSION "2026.6.0-pre"

if ((failures > 0)); then
    exit 1
fi
echo PASS
