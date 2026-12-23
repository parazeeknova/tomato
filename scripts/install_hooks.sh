#!/usr/bin/env sh
set -eu

REPO_ROOT="$(git rev-parse --show-toplevel)"

chmod +x "$REPO_ROOT/.githooks/run_hook" \
         "$REPO_ROOT/.githooks/pre-commit" \
         "$REPO_ROOT/.githooks/commit-msg"

git -C "$REPO_ROOT" config core.hooksPath .githooks
echo "[hooks] configured core.hooksPath = .githooks"

# Warm up the cached hook binary so the first commit is instant.
"$REPO_ROOT/.githooks/run_hook" status
