#!/usr/bin/env bash
# Adds archives to the published release $TAG of the repository $GH_REPO, and to its SHA256SUMS. For the release
# workflow, with these sources checked out:
#
#     attach.sh dist/*.zip
#
# Files of the same name are replaced. The rest of the release stays as it is, whoever put it there.
set -euo pipefail

fail() { echo "::error::$1"; exit 1; }

[[ $# -gt 0 && -f "$1" ]] || fail "There is nothing to attach."

# A Mac may take hours to get here. By then the version may have been taken back and released anew, from other sources.
commit=$(gh api "repos/$GH_REPO/commits/tags/$TAG" --jq .sha) || fail "Could not look up the tag $TAG."
[[ "$commit" == "$(git rev-parse HEAD)" ]] || fail "The tag $TAG is at another commit by now. Nothing was attached."
# Drafts are not found this way.
there=$(gh api "repos/$GH_REPO/releases/tags/$TAG" --jq '.assets[] | select(.state == "uploaded") | .name') ||
  fail "Could not look up the release $TAG."

work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
mkdir "$work/old"
for file in "$@"; do
  (cd "$(dirname "$file")" && sha256sum -- "$(basename "$file")")
done > "$work/new"

if grep -qx SHA256SUMS <<< "$there"; then
  gh release download "$TAG" --pattern SHA256SUMS --dir "$work/old"
else
  # There is none yet, or replacing it was cut off halfway. What is published counts, not what was built.
  while read -r name; do
    [[ "$name" == *.zip || "$name" == *.tar.gz ]] || continue
    gh release download "$TAG" --pattern "$name" --dir "$work/old"
    (cd "$work/old" && sha256sum -- "$name" >> SHA256SUMS)
  done <<< "$there"
  touch "$work/old/SHA256SUMS"
fi
awk 'NR == FNR { new[$2]; print; next } !($2 in new)' "$work/new" "$work/old/SHA256SUMS" |
  sort -k 2 > "$work/SHA256SUMS"
cat "$work/SHA256SUMS"

# The checksums first: launchers may look at any moment.
gh release upload "$TAG" --clobber "$work/SHA256SUMS"
gh release upload "$TAG" --clobber "$@"
