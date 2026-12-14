#!/usr/bin/env bash

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=tools/release-common.sh
source "$script_dir/release-common.sh"

test "$#" -le 1 || die "usage: $0 [--check]"
check_only=false
if test "${1:-}" = --check; then
  check_only=true
elif test "$#" -ne 0; then
  die "usage: $0 [--check]"
fi

release_preflight
verify_release_ci

if git rev-parse -q --verify "refs/tags/$RELEASE_TAG" >/dev/null; then
  die "tag already exists locally: $RELEASE_TAG"
fi
if test -n "$(git ls-remote --tags origin "refs/tags/$RELEASE_TAG")"; then
  die "tag already exists on origin: $RELEASE_TAG"
fi

# Package verification compiles the packaged copy of the crate. In the shared
# target directory, that build's freshness record points at the copy, so a
# later `cargo build` keeps the stale binary after the sources change.
publish_target=target/publish

cargo publish --dry-run --locked --target-dir "$publish_target"

if "$check_only"; then
  printf 'Publication checks passed for glog-tui %s.\n' "$RELEASE_VERSION"
  exit 0
fi

confirm_exactly "publish glog-tui $RELEASE_VERSION"
cargo publish --locked --target-dir "$publish_target"
printf 'Published glog-tui %s. Waiting for crates.io to report it.\n' "$RELEASE_VERSION"

for ((attempt = 1; attempt <= 13; attempt++)); do
  if published=$(published_release_version) && test "$published" = "$RELEASE_VERSION"; then
    if "$script_dir/tag-release.sh"; then
      exit 0
    fi
    die "glog-tui $RELEASE_VERSION was published. Run tools/tag-release.sh to finish tagging."
  fi
  if test "$attempt" -lt 13; then
    sleep 5
  fi
done

die "glog-tui $RELEASE_VERSION was published, but the crates.io wait timed out. Run tools/tag-release.sh once crates.io reports it."
