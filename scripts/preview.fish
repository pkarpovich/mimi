#!/usr/bin/env fish

set -l install no
for arg in $argv
    switch $arg
        case --install
            set install yes
        case '*'
            echo "usage: preview.fish [--install]" >&2
            exit 2
    end
end

set -l root (path resolve (status dirname)/..)
cd $root; or exit 1

cargo build --release --features preview; or exit 1

set -l built (bash scripts/bundle.sh --preview target/release/mimi target/release/bundle -)
or exit 1
set -l app $built[-1]
echo "built $app"

if test $install = yes
    set -l installed "/Applications/Mimi Preview.app"
    rm -rf $installed
    ditto $app $installed; or exit 1
    $installed/Contents/MacOS/mimi install; or exit 1
    echo "installed $installed"
end
