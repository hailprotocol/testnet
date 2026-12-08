#!/usr/bin/env bash
# Fails if a tracked file contains characters the
# project style avoids: middle dot U+00B7, en dash U+2013, em dash U+2014,
# horizontal bar U+2015 and the ellipsis character U+2026.
set -euo pipefail
cd "$(dirname "$0")/.."

files=$(git ls-files | grep -v 'package-lock.json$' | grep -v 'Cargo.lock$' || true)
bad=0
for ch in $'\u00b7' $'\u2013' $'\u2014' $'\u2015' $'\u2026'; do
  if hits=$(printf '%s\n' $files | xargs -r grep -n -F "$ch" --); then
    printf 'banned character U+%04X:\n%s\n' "'$ch" "$hits"
    bad=1
  fi
done
if [ "$bad" -ne 0 ]; then
  exit 1
fi
echo "text check passed ($(printf '%s\n' $files | wc -l) files)"
