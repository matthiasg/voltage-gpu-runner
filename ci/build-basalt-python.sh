#!/usr/bin/env bash
# Build the Python runtime for Basalt's server (serve/): a relocatable CPython
# (python-build-standalone, installed by a pinned uv) with the packages of
# engines/basalt/uv.lock installed into it by hash. No venv: `basalt serve
# --python <dir>/python/bin/python3` runs it directly, wherever it is unpacked,
# and the VM needs no uv, no PyPI and no system Python.
#
#   ci/build-basalt-python.sh OUT_DIR
set -euo pipefail

OUT=${1:?usage: build-basalt-python.sh OUT_DIR}
SRC=engines/basalt
UV_VERSION=0.12.19
UV_SHA256=23bf5552d220e0842b65c862097b2ebaeba0064b74eda5e565e77fd25969d8c8
PY_REQUEST=cpython-3.12-linux-x86_64-gnu

VER=$(sed -n 's/^project(basalt VERSION \([0-9.]*\).*/\1/p' "$SRC/CMakeLists.txt")
COMMIT=$(git -C "$SRC" rev-parse HEAD)
NAME="basalt-${VER}-python-linux-x64"
W=$(mktemp -d)

curl -fsSL -o "$W/uv.tar.gz" \
  "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-x86_64-unknown-linux-gnu.tar.gz"
echo "${UV_SHA256}  $W/uv.tar.gz" | sha256sum -c -
tar -xzf "$W/uv.tar.gz" -C "$W"
UV="$W/uv-x86_64-unknown-linux-gnu/uv"
export UV_NO_CONFIG=1 UV_PYTHON_DOWNLOADS=automatic UV_CACHE_DIR="$W/cache"

UV_PYTHON_BIN_DIR="$W/bin" "$UV" python install "$PY_REQUEST" --install-dir "$W/pythons"
# the real directory (cpython-3.12.N-...), not uv's minor-version symlink (cpython-3.12-...)
PYDIR=$(find "$W/pythons" -mindepth 1 -maxdepth 1 -type d -name 'cpython-3.12.*-linux-x86_64-gnu' | head -1)
[ -n "$PYDIR" ] && [ ! -L "$PYDIR" ] || { echo "no CPython 3.12 directory in $W/pythons"; ls -l "$W/pythons"; exit 1; }
rm -f "$PYDIR"/lib/python3.12/EXTERNALLY-MANAGED

# Install into the interpreter where uv put it (uv resolves its paths from
# there), then copy the finished tree; the smoke test below proves the copy runs
# from anywhere.
(cd "$SRC" && "$UV" export --frozen --no-dev --no-emit-project --format requirements-txt -o "$W/requirements.txt")
"$UV" pip install --python "$PYDIR/bin/python3" --require-hashes --no-deps --compile-bytecode -r "$W/requirements.txt"
mkdir -p "$W/stage/$NAME"
cp -a "$PYDIR" "$W/stage/$NAME/python"
# every symlink in the copy must stay inside it
if find "$W/stage/$NAME/python" -type l -lname '/*' | grep -q .; then
  echo "absolute symlinks in the Python tree:"; find "$W/stage/$NAME/python" -type l -lname '/*' -ls; exit 1
fi
PY="$W/stage/$NAME/python/bin/python3"

# relocation smoke test: move the tree, hide the original install, import
# everything the server needs
mv "$W/stage/$NAME" "$W/moved"
mv "$W/pythons" "$W/pythons.hidden"
"$W/moved/python/bin/python3" -I -c "import numpy, jinja2, markupsafe, regex, yaml, tqdm, PIL, pypdf, psutil, sys; print('python ok', sys.version.split()[0], sys.prefix)"
mv "$W/pythons.hidden" "$W/pythons"
mv "$W/moved" "$W/stage/$NAME"

{
  echo "component: python runtime for basalt serve"
  echo "basalt_version: ${VER}"
  echo "basalt_commit: ${COMMIT}"
  echo "python: $("$PY" -c 'import sys; print(sys.version.split()[0])') ($(basename "$PYDIR"), python-build-standalone via uv ${UV_VERSION})"
  echo "packages (uv.lock, by hash):"
  grep -E '^[a-z0-9_.-]+==' "$W/requirements.txt" | sed 's/ .*//; s/^/  /'
  echo "use: basalt serve --python <unpacked>/${NAME}/python/bin/python3"
  echo "built_at: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "ci_run: ${GITHUB_SERVER_URL:-}/${GITHUB_REPOSITORY:-}/actions/runs/${GITHUB_RUN_ID:-}"
} > "$W/stage/$NAME/BUILDINFO"
mkdir -p "$OUT"
tar -C "$W/stage" -czf "$OUT/${NAME}.tar.gz" --owner=0 --group=0 "$NAME"
cp "$W/stage/$NAME/BUILDINFO" "$OUT/${NAME}.BUILDINFO"
(cd "$OUT" && sha256sum "${NAME}.tar.gz" > "${NAME}.tar.gz.sha256")
rm -rf "$W"
ls -l "$OUT"
cat "$OUT/${NAME}.BUILDINFO"
