#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-only
# Say when a tool the workflows download by version and SHA-256 has a newer release:
#
#   GH_TOKEN=... scripts/check-tool-pins.sh [FOLDER]
#
# FOLDER is the one with the workflow files (.github/workflows by default). Needs the GitHub CLI (gh).
#
# cargo-deny and Inno Setup are named in the workflows by a version and the SHA-256 of the file that is
# downloaded, in ci.yml and in release.yml, and are changed by hand. Dependabot looks after the actions
# and knows nothing of these two, so nothing said when they fell behind: at 1.1.4 cargo-deny was two
# minor versions old and Inno Setup a whole major one. For cargo-deny that is more than tidiness: it is
# the one check of the crates, it runs inside the release, and an old one can stop reading what the
# advisory database has since begun to write, on the day of a release.
#
# A newer release is a warning on the run (an annotation), not a failure: the pinned tool is still the
# one that was looked at, and a pull request about something else should not turn red for it. So is a
# question GitHub did not answer. What fails is what a change here got wrong: a tool whose version is
# not found, or that the workflows name with two versions (the two files are to be changed together).
set -eu

folder=${1:-"$(dirname "$0")/../.github/workflows"}
[ -d "$folder" ] || { echo "usage: check-tool-pins.sh [FOLDER]" >&2; exit 2; }
command -v gh >/dev/null 2>&1 || { echo "check-tool-pins: the GitHub CLI (gh) is needed" >&2; exit 2; }

# One GET, tried three times, and only the answer that arrived is passed on (see check-action-pins.sh:
# gh prints the body of an error on standard output as well).
ask() {
    tries=0
    until answer=$(gh api "$@" 2>/dev/null); do
        tries=$((tries + 1))
        [ "$tries" -lt 3 ] || return 1
        sleep "${A2O_PIN_CHECK_WAIT:-5}"
    done
    [ -z "$answer" ] || printf '%s\n' "$answer"
}

failed=0
# <tool's name> <the variable that holds its version> <its repository> <what its tags put before the
# version> <what they put between the numbers>
check() {
    tool=$1 variable=$2 repository=$3 prefix=$4 separator=$5
    pinned=$(sed -n "s/^[[:space:]]*$variable:[[:space:]]*\([^[:space:]#]*\).*\$/\1/p" "$folder"/*.yml |
        tr -d "\"'" | sort -u)
    if [ -z "$pinned" ]; then
        echo "::error::No $variable was found in $folder: the check for a newer $tool does not know what is used."
        failed=1
        return 0
    fi
    if [ "$(printf '%s\n' "$pinned" | wc -l)" -ne 1 ]; then
        echo "::error::The workflows name $tool with more than one version ($(printf '%s' "$pinned" | tr '\n' ' ')): $variable and its SHA-256 are changed together in every file."
        failed=1
        return 0
    fi
    if ! tag=$(ask "repos/$repository/releases/latest" --jq .tag_name) || [ -z "$tag" ]; then
        echo "::warning::Could not ask $repository for its latest release (asked three times); whether $tool $pinned is still the newest is not known from this run."
        return 0
    fi
    latest=$(printf '%s\n' "${tag#"$prefix"}" | tr "$separator" .)
    if ! printf '%s\n' "$latest" | grep -Eq '^[0-9]+(\.[0-9]+)*$'; then
        echo "::warning::The latest release of $repository is named $tag, which is not a version this check can read; look at $tool $pinned by hand."
        return 0
    fi
    if [ "$pinned" = "$latest" ] || [ "$(printf '%s\n%s\n' "$pinned" "$latest" | sort -V | tail -n 1)" = "$pinned" ]; then
        echo "ok  $tool $pinned (the latest release of $repository is $latest)"
    else
        echo "::warning::$tool $pinned is used, and $repository has released $latest. To bump: $variable and the SHA-256 beside it, in every workflow that names them."
    fi
}

check cargo-deny CARGO_DENY_VERSION EmbarkStudios/cargo-deny '' .
check 'Inno Setup' INNO_SETUP_VERSION jrsoftware/issrc is- _
if [ "$failed" -ne 0 ]; then
    echo "check-tool-pins: see the errors above" >&2
    exit 1
fi
