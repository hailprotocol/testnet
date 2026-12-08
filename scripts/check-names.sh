#!/usr/bin/env bash
# Fails if a tracked file, or with --history any commit message or any file in
# any commit, contains a name that must not appear in this public project.
# The list is stored base64 encoded so that this file does not contain it.
# Latin names match as whole words, case insensitive; others match anywhere.
set -euo pipefail
cd "$(dirname "$0")/.."

encoded="bGlseQ== cGZjdA== cGVvcGxlZnVuZA== Z2FpYQ== c2hpcm8= cmFuZw== 7Iuc66Gc 656R 66eI66Gc aGFtbWVy bWV0YS1rbmlnaHQ= a2lyYnk= cG9wc3Rhcg=="
pattern=""
for e in $encoded; do
  n=$(printf '%s' "$e" | base64 -d)
  if printf '%s' "$n" | LC_ALL=C grep -q '^[a-z-]*$'; then
    pattern="$pattern|\\b$n\\b"
  else
    pattern="$pattern|$n"
  fi
done
pattern="${pattern#|}"

bad=0
if hits=$(git ls-files -z | xargs -0 -r grep -n -i -P "$pattern" -- 2>/dev/null); then
  printf 'banned name in a tracked file:\n%s\n' "$hits"
  bad=1
fi
if [ "${1:-}" = "--history" ]; then
  if hits=$(git log --all --format='%H %an %ae %B' | grep -n -i -P "$pattern"); then
    printf 'banned name in commit metadata:\n%s\n' "$hits"
    bad=1
  fi
  for c in $(git rev-list --all); do
    if hits=$(git grep -n -i -P "$pattern" "$c" -- 2>/dev/null); then
      printf 'banned name in %s:\n%s\n' "$c" "$hits"
      bad=1
    fi
  done
fi
if [ "$bad" -ne 0 ]; then
  exit 1
fi
echo "name check passed"
