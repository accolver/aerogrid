#!/usr/bin/env bash
set -euo pipefail

# Use the hosted runner's signed Ubuntu mirrors without consulting vendor feeds.
sources=/etc/apt/sources.list.d/ubuntu.sources
if [[ ! -s $sources ]]; then
    echo "Missing Ubuntu archive sources: $sources" >&2
    exit 1
fi
apt=(sudo apt-get -o "Dir::Etc::sourcelist=$sources" -o Dir::Etc::sourceparts=-)
"${apt[@]}" update
"${apt[@]}" install -y --no-install-recommends "$@"
