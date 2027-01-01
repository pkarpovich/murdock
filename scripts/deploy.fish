#!/usr/bin/env fish
# Builds murdock, installs it on this Mac and starts it.

cd (dirname (status filename))/..
set -l app /Applications/Murdock.app
set -l config $HOME/.config/murdock/config.toml
set -l workers "$HOME/Library/Application Support/murdock/workers"

if not test -f $config
    echo "$config does not exist, see README.md" >&2
    exit 1
end

scripts/bundle.sh
and target/bundle/Murdock.app/Contents/MacOS/murdock uninstall
and rsync -a --delete target/bundle/Murdock.app/ $app/
and codesign --verify --strict $app
or exit 1

for name in gigaam parakeet senko
    mkdir -p $workers/$name
    and rsync -a --delete --exclude .venv --exclude __pycache__ --exclude .pytest_cache --exclude tests workers/$name/ $workers/$name/
    and uv sync --frozen --no-dev --directory $workers/$name
    or exit 1
end

# A file inside the signed application would break its signature, so the workers are outside it.
uv run --no-project --python 3.12 scripts/load_models.py $workers
and $app/Contents/MacOS/murdock install
