#!/usr/bin/env bash
# Reads the tags of the releases on stdin, one per line, and prints those to delete: every beta
# but the newest <keep> (10 by default). Only a tag spelled vX.Y.Z-beta.N is ever printed, so
# a stable release, or anything else, is not a candidate whatever the list holds.
#   gh release list --json tagName,isPrerelease --jq '.[]|select(.isPrerelease)|.tagName' \
#     | tools/prune-betas.sh
set -euo pipefail

keep=${1:-10}
[[ $keep =~ ^[0-9]+$ ]] || {
  echo "prune-betas.sh: <keep> must be a number, not \"$keep\"" >&2
  exit 1
}

BETA='^v([0-9]+)\.([0-9]+)\.([0-9]+)-beta\.([1-9][0-9]*)$'

# The betas by number, not by spelling (beta.10 is after beta.9), the newest first.
while IFS= read -r tag || [[ -n $tag ]]; do
  if [[ $tag =~ $BETA ]]; then
    printf '%s %s %s %s %s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}" \
      "${BASH_REMATCH[4]}" "$tag"
  fi
done | sort -k1,1nr -k2,2nr -k3,3nr -k4,4nr | tail -n "+$((10#$keep + 1))" | cut -d' ' -f5
