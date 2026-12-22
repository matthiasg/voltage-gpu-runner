#!/usr/bin/env bash
# Free space on a hosted runner (~14 GB free by default) before big builds.
set -euo pipefail
df -h / | tail -1
sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc /usr/local/.ghcup \
  /opt/hostedtoolcache/CodeQL /usr/local/share/boost /usr/share/swift || true
sudo docker image prune --all --force >/dev/null 2>&1 || true
df -h / | tail -1
