#!/usr/bin/env bash
# Copies the workers from $1 to $2, makes their environments and downloads the weights of their models.
set -euo pipefail

source="$1"
target="$2"

if ! command -v uv >/dev/null; then
  echo "uv is not in PATH, install it with: brew install uv" >&2
  exit 1
fi

for worker in "$source"/*/; do
  name="$(basename "$worker")"
  mkdir -p "$target/$name"
  rsync -a --checksum --delete --exclude .venv --exclude __pycache__ "$worker" "$target/$name/"
  UV_PROJECT_ENVIRONMENT=.venv uv sync --frozen --no-dev --directory "$target/$name"
done

uv run --no-project --python 3.12 "$(dirname "$0")/load_models.py" "$target"
