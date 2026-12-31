#!/usr/bin/env bash
# The version of the commit the repository stands on, and the names made from it (see
# AGENTS.md, Releases). It reads the git history and Cargo.toml, nothing else, so a given
# commit always has the same answers, whatever is already published.
#   tools/version.sh version     0.2.0-beta.7, or 0.2.0 on a stable tag: what `--version` says
#   tools/version.sh pkgver      0.2.0beta7, or 0.2.0: the version of the Arch package
#   tools/version.sh tag         v0.2.0-beta.7, or v0.2.0
#   tools/version.sh package     the file makepkg builds, from packaging/arch/PKGBUILD
#   tools/version.sh check-base  fails when Cargo.toml still says a version already released
#   tools/version.sh notes       the text of the release: the commit, and what changed
#
# The base (0.2.0) is the version of Cargo.toml, raised by hand. The N of `beta.N` is the
# number of commits of the history, first parents only, since the last stable tag: the same
# commit has the same number, a later one a higher number, and two changes landing together
# may skip one. On a stable tag vX.Y.Z the version is plain, and the tag must be Cargo.toml's.
set -euo pipefail

STABLE='^v[0-9]+\.[0-9]+\.[0-9]+$'

die() {
  echo "version.sh: $*" >&2
  exit 1
}

root=$(git rev-parse --show-toplevel 2>/dev/null) || die "not inside a git repository"
cd "$root"

# The tags are matched by regex, not by glob: a glob would take v1.2.3x, or a beta, for a release.
stable_tags() { git tag "$@" | { grep -E "$STABLE" || true; } | sort -V; }

base() {
  local version
  version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
  [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "Cargo.toml says \"$version\", not a plain X.Y.Z"
  printf '%s' "$version"
}

# The stable tag on this very commit, if any.
stable_here() { stable_tags --points-at HEAD | tail -n 1; }

# The latest stable tag the history holds, if any.
last_stable() { stable_tags --merged HEAD | tail -n 1; }

version() {
  local cargo here last count
  cargo=$(base)
  here=$(stable_here)
  if [[ -n $here ]]; then
    [[ ${here#v} == "$cargo" ]] || die "tag $here does not match the version of Cargo.toml ($cargo)"
    printf '%s' "$cargo"
    return
  fi
  last=$(last_stable)
  if [[ -n $last ]]; then
    count=$(git rev-list --first-parent --count "$last..HEAD")
  else
    count=$(git rev-list --first-parent --count HEAD)
  fi
  printf '%s-beta.%s' "$cargo" "$count"
}

# pacman puts 0.2.0beta7 before 0.2.0, where 0.2.0.beta7 and 0.2.0_beta7 come after it.
pkgver() { version | sed 's/-beta\./beta/'; }

# What makepkg names the package it builds, which is also what the updater downloads.
package() {
  local file=packaging/arch/PKGBUILD name rel arch
  name=$(sed -n 's/^pkgname=\(.*\)$/\1/p' "$file")
  rel=$(sed -n 's/^pkgrel=\(.*\)$/\1/p' "$file")
  arch=$(sed -n 's/^arch=(\(.*\))$/\1/p' "$file")
  [[ -n $name && -n $rel && -n $arch ]] || die "$file has no pkgname, pkgrel or arch"
  printf '%s-%s-%s-%s.pkg.tar.zst' "$name" "$(pkgver)" "$rel" "$arch"
}

# Only a push to dev asks for it: a pull request must stay green the day after a release,
# when the base is not raised yet.
check_base() {
  local cargo
  cargo=$(base)
  # The released commit itself carries its tag and its version: its own version() checks them.
  if [[ -n $(stable_here) ]]; then
    version >/dev/null
    return
  fi
  if git rev-parse --quiet --verify "refs/tags/v$cargo" >/dev/null; then
    die "v$cargo is already released and Cargo.toml still says $cargo: raise the version of Cargo.toml (the base of the next release)"
  fi
}

# The commit, then the subject of every commit since the beta before (or the last stable
# release when there is none). Written for a file: a subject may hold backticks or quotes.
notes() {
  local cargo sha previous label tag
  cargo=$(base)
  sha=$(git rev-parse HEAD)
  printf 'Built from %s.\n' "$sha"
  [[ -z $(stable_here) ]] || return 0

  previous=
  while read -r tag; do
    if [[ $(git rev-parse "$tag^{commit}") != "$sha" ]]; then previous=$tag; fi
  done < <(git tag --merged HEAD | { grep -E "^v${cargo//./\\.}-beta\\.[1-9][0-9]*\$" || true; } | sort -V)
  [[ -n $previous ]] || previous=$(last_stable)

  if [[ -n $previous ]]; then
    label=${previous#v}
    printf '\nChanges since %s:\n\n' "$label"
    git log --first-parent --format='- %s (%h)' "$previous..HEAD"
  else
    printf '\nChanges:\n\n'
    git log --first-parent --format='- %s (%h)'
  fi
}

case "${1:-}" in
  version) version; echo ;;
  pkgver) pkgver; echo ;;
  tag) printf 'v%s\n' "$(version)" ;;
  package) package; echo ;;
  check-base) check_base ;;
  notes) notes ;;
  *) die "usage: version.sh version|pkgver|tag|package|check-base|notes" ;;
esac
