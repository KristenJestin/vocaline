#!/bin/sh
# Installs Vocaline on Arch Linux from a release, in one command:
#   curl -fsSL https://raw.githubusercontent.com/KristenJestin/vocaline/dev/install.sh | sh
#   … | sh -s -- --beta
# The package is checked against the sha256 GitHub publishes, installed with `sudo pacman -U`
# (which asks for the password and the confirmation), then the models are downloaded and the
# service started. Where a Vocaline that can update itself is installed, it is the one that moves.
# Everything is in `main`, called on the last line: a download cut short runs nothing.
set -eu

API=https://api.github.com/repos/KristenJestin/vocaline

fail() {
  echo "install.sh: $*" >&2
  exit 1
}

# Reads releases of GitHub's API on stdin and prints `<version> <sha256> <url>` for each package,
# `-` for a sha256 GitHub does not give. An asset's `digest` comes before its address.
packages() {
  sed -n \
    -e 's/.*"digest": *null.*/D -/p' \
    -e 's/.*"digest": *"sha256:\([0-9a-f]\{64\}\)".*/D \1/p' \
    -e 's|.*"browser_download_url": *"\(https://github.com/[^"]*/vocaline-\([0-9.]*\(beta[0-9]*\)\{0,1\}\)-1-x86_64\.pkg\.tar\.zst\)".*|U \2 \1|p' |
    awk '$1 == "D" { sum = $2 } $1 == "U" { print $2, (sum == "" ? "-" : sum), $3; sum = "" }'
}

# The highest version of such lines: `~` makes `sort` put a beta before the release it leads to.
highest() {
  sed 's/^\([0-9.]*\)beta/\1~beta/' | sort -k 1,1V | tail -n 1 | sed 's/~beta/beta/'
}

main() {
  beta=
  case "$*" in
    '') ;;
    --beta) beta=--beta ;;
    *) fail "expected nothing or --beta, not \"$*\"" ;;
  esac

  [ "$(id -u)" -ne 0 ] || fail "run it as yourself, not as root: it asks for sudo when it needs it"
  [ "$(uname -m)" = x86_64 ] || fail "the package is for x86_64 only"
  for needed in pacman sudo curl sha256sum systemctl; do
    command -v "$needed" >/dev/null || fail "$needed is not there: this installs an Arch Linux package"
  done
  # Piped into sh, stdin is this script: the questions are asked on the terminal itself.
  (: </dev/tty) 2>/dev/null || fail "no terminal: sudo and pacman ask their questions in one"

  if pacman -Q vocaline >/dev/null 2>&1 && vocaline --help 2>/dev/null | grep -q '^  update '; then
    vocaline update $beta </dev/tty
    start='enable --now'
  else
    download_and_install
    start=enable
  fi

  vocaline setup || fail "the models are not all there: run \`vocaline setup\` again, then \`systemctl --user enable --now vocaline.service\`"
  systemctl --user daemon-reload
  # shellcheck disable=SC2086 # two words on purpose
  systemctl --user $start vocaline.service
  # An older version that ran is still in memory. `vocaline update` sees to it by itself.
  [ "$start" != enable ] || systemctl --user restart vocaline.service
  echo "ready: $(vocaline --version). To update it later: vocaline update"
}

download_and_install() {
  folder=$(mktemp -d)
  trap 'rm -rf "$folder"' EXIT
  trap 'exit 130' INT TERM

  if [ -n "$beta" ]; then
    list="$API/releases?per_page=100"
  else
    list="$API/releases/latest"
  fi
  curl -fsSL --proto '=https' --proto-redir '=https' -A vocaline -o "$folder/releases.json" "$list" ||
    fail "GitHub's releases could not be read"
  found=$(packages <"$folder/releases.json" | highest)
  [ -n "$found" ] || fail "GitHub has no release of vocaline with a package"
  # shellcheck disable=SC2086 # split into its three words on purpose
  set -- $found
  [ "$2" != - ] || fail "GitHub publishes no sha256 for vocaline $1: nothing was installed"

  echo "installing: vocaline $1"
  package="$folder/${3##*/}"
  curl -fL --proto '=https' --proto-redir '=https' --progress-bar -A vocaline -o "$package" "$3" ||
    fail "the package could not be downloaded"
  echo "$2  $package" | sha256sum --check --status ||
    fail "the package does not match the sha256 GitHub publishes: nothing was installed"
  sudo pacman -U "$package" </dev/tty || fail "pacman did not install the package"
}

main "$@"
