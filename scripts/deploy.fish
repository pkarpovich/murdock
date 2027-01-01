#!/usr/bin/env fish
# Builds murdock, installs it on this Mac and starts it.

cd (dirname (status filename))/..
set -l app /Applications/Murdock.app
set -l config $HOME/.config/murdock/config.toml

if not test -f $config
    echo "$config does not exist, see README.md" >&2
    exit 1
end

scripts/bundle.sh
and target/bundle/Murdock.app/Contents/MacOS/murdock uninstall
and rsync -a --delete target/bundle/Murdock.app/ $app/
and codesign --verify --strict $app
and $app/Contents/MacOS/murdock install
