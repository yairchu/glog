#!/usr/bin/env bash
# Prepare an offline OpenSauced checkout for the glog demo.
# In Log, j j t hides release chores. Search /numOf and press Enter twice
# to see how the navigation badge handles a count of zero.
# :grep humanizeNumber -- lib finds the formatter used just below the fix.
# Enter opens the results, then Enter twice follows the definition through
# Blame to the earlier change that added comma formatting. G shows its tests.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
repo="$root/target/demo/opensauced"
tip=e652ffca0f9cc7ca44206ffada48a6395861e55a
# Keep the common ancestor of both sides of the first merge in the graph.
base=4a6686695906501c5adc194dfaf78d87c4a6d1e7

if [[ ! -e "$repo" && ! -L "$repo" ]]; then
  mkdir -p "$root/target/demo"
  staging=$(mktemp -d "$root/target/demo/opensauced.XXXXXXXX")
  trap 'rm -rf -- "$staging"' EXIT
  git init -q "$staging"
  # Include blobs so opening a patch or running Blame never needs a fetch.
  git -C "$staging" fetch --no-tags --depth=32 https://github.com/open-sauced/app.git "$tip"
  git -C "$staging" checkout -q --detach "$tip"
  mv "$staging" "$repo"
  trap - EXIT
fi

if [[ ! -d "$repo/.git" ]] ||
   [[ $(git -C "$repo" rev-parse HEAD) != "$tip" ]] ||
   [[ $(git -C "$repo" merge-base HEAD^1^1 HEAD^1^2) != "$base" ]] ||
   ! changes=$(git -C "$repo" status --porcelain --untracked-files=normal) ||
   [[ -n "$changes" ]]; then
  echo "Expected a clean OpenSauced demo checkout at $tip in $repo." >&2
  echo "Move the existing directory aside and rerun $0 to prepare a fresh copy." >&2
  exit 1
fi

printf 'cd %q && glog\n' "$repo"
