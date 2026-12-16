#!/usr/bin/env bash
# Refuse to ship local workspaces, build output, or real credentials again.
#
# The old script named the actual machine credential and LAN host, which meant
# the guard itself kept those strings in every checkout. This one checks the
# shapes instead: local-only paths, private keys and GitHub tokens. Test values
# in fixtures are deliberately allowed.
set -euo pipefail

cd "$(dirname "$0")/.."

local_paths='(^|/)(\.zcode|\.cargo)(/|$)|(^|/)CONTEXT\.md$|(^|/)(target|target-win|dist|build)(/|$)|(^|/)\.env($|\.)|\.(pem|key|p12|pfx|kdbx|log|tmp|deb|debug)$'
if git ls-files | grep -nE "$local_paths"; then
  echo >&2
  echo "A local workspace, build output, or credential file is tracked." >&2
  echo "Remove it from the index and add a matching .gitignore rule." >&2
  exit 1
fi

# The vendored russh parser compares PEM header literals and its upstream
# tests include throwaway key fixtures. None are credentials; exclude those
# exact upstream files while still scanning the rest of the tree.
if git grep -nE 'BEGIN (RSA|OPENSSH|EC|DSA) PRIVATE KEY|AKIA[0-9A-Z]{16}|ghp_[A-Za-z0-9]{36}' -- . ':!ci/no-known-secrets.sh' ':!CONTEXT.md' ':!vendor/russh/src/helpers.rs' ':!vendor/russh/src/keys/mod.rs' ':!vendor/russh/src/keys/format/mod.rs' ':!vendor/russh/src/keys/format/tests.rs'; then
  echo >&2
  echo "A private key or access token is in the tracked tree." >&2
  exit 1
fi

echo "OK: no local-only paths or private keys in the tracked tree"
