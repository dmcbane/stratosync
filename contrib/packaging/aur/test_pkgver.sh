#!/usr/bin/env bash
# Tests pkgver() in the PKGBUILD against throwaway git repos.
# Run: bash contrib/packaging/aur/test_pkgver.sh
set -euo pipefail

pkgbuild="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/PKGBUILD"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
failures=0

# check NAME TAG COMMITS_AFTER_TAG EXPECTED_REGEX   (empty TAG = untagged repo)
check() {
    local name="$1" tag="$2" commits="$3" expected="$4" dir="$tmp/$1" actual i
    local git=(git -C "$dir/stratosync" -c user.name=t -c user.email=t@example.com
               -c commit.gpgsign=false -c tag.gpgsign=false)
    mkdir -p "$dir/stratosync"
    "${git[@]}" init -q
    "${git[@]}" commit -q --allow-empty -m init
    if [[ -n "$tag" ]]; then "${git[@]}" tag -a "$tag" -m "$tag"; fi
    for ((i = 0; i < commits; i++)); do
        "${git[@]}" commit -q --allow-empty -m "c$i"
    done
    actual="$(cd "$dir" && bash -c 'source "$1"; pkgver' _ "$pkgbuild")"
    # makepkg rejects empty versions and any containing - : / or whitespace.
    if [[ "$actual" =~ ^${expected}$ && ! "$actual" =~ [-:/[:space:]] ]]; then
        echo "ok   $name: $actual"
    else
        echo "FAIL $name: got '$actual', want /$expected/"
        failures=$((failures + 1))
    fi
}

fallback="$(bash -c 'source "$1"; echo "$pkgver"' _ "$pkgbuild")"
check stable        v0.12.0         0 '0\.12\.0\.r0\.g[0-9a-f]+'
check stable-ahead  v0.12.0         3 '0\.12\.0\.r3\.g[0-9a-f]+'
check beta          v0.13.0-beta.16 0 '0\.13\.0beta\.16\.r0\.g[0-9a-f]+'
check beta-ahead    v0.13.0-beta.16 2 '0\.13\.0beta\.16\.r2\.g[0-9a-f]+'
check untagged      ''              0 "${fallback//./\\.}"

if ((failures > 0)); then
    echo "$failures test(s) failed"
    exit 1
fi
echo "all tests passed"
