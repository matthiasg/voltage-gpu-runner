#!/usr/bin/env bash
# Build Basalt from engines/basalt for one GPU architecture (sm_120: RTX PRO 6000 /
# RTX 50xx Blackwell) and a Sapphire Rapids-or-newer CPU baseline, and package it like
# the official linux-x64 release archive plus a BUILDINFO file.
#
#   ci/build-basalt.sh OUT_DIR
#
# Env: BASALT_MODELS (default "mistral5;museglimmer"), JOBS (default nproc).
set -euo pipefail

OUT=${1:?usage: build-basalt.sh OUT_DIR}
SRC=engines/basalt
MODELS=${BASALT_MODELS:-mistral5;museglimmer}
JOBS=${JOBS:-$(nproc)}
CPU_FLAGS="-march=x86-64-v4 -mtune=sapphirerapids"
CUDA_ARCH=120

VER=$(sed -n 's/^project(basalt VERSION \([0-9.]*\).*/\1/p' "$SRC/CMakeLists.txt")
COMMIT=$(git -C "$SRC" rev-parse HEAD)
NAME="basalt-${VER}-sm120-x86-64-v4-linux-x64"
CMAKE_ARGS=(
  -G Ninja
  -DCMAKE_BUILD_TYPE=Release
  -DBUILD_TESTING=OFF
  "-DBASALT_MODELS=${MODELS}"
  -DBASALT_PYTHON_ENV=OFF
  -DBASALT_CUDA_RUNPATH=OFF
  "-DCMAKE_CUDA_ARCHITECTURES=${CUDA_ARCH}"
  "-DCMAKE_C_FLAGS=${CPU_FLAGS}"
  "-DCMAKE_CXX_FLAGS=${CPU_FLAGS}"
)
if command -v ccache >/dev/null; then
  CMAKE_ARGS+=(-DCMAKE_C_COMPILER_LAUNCHER=ccache -DCMAKE_CXX_COMPILER_LAUNCHER=ccache
               -DCMAKE_CUDA_COMPILER_LAUNCHER=ccache)
fi

echo "== configure basalt ${VER} (${COMMIT})"
cmake -S "$SRC" -B build-basalt "${CMAKE_ARGS[@]}"
echo "== build (-j ${JOBS})"
start=$(date +%s)
cmake --build build-basalt -j "${JOBS}"
build_s=$(( $(date +%s) - start ))

echo "== package"
tmp=$(mktemp -d)
python3 "$SRC/tools/package_release.py" --tag "v${VER}" --platform linux-x64 --root "$SRC" --out "$tmp"
mkdir -p "$tmp/x"
tar -xzf "$tmp/basalt-v${VER}-linux-x64.tar.gz" -C "$tmp/x"
mv "$tmp/x/basalt-v${VER}-linux-x64" "$tmp/x/${NAME}"
{
  echo "engine: basalt"
  echo "version: ${VER}"
  echo "source: https://github.com/jesdga95/basalt"
  echo "commit: ${COMMIT}"
  echo "models: ${MODELS}"
  echo "cuda_architectures: ${CUDA_ARCH} (sm_120; RTX PRO 6000 Blackwell / RTX 50xx)"
  echo "c_cxx_flags: ${CPU_FLAGS} (CUDA host code: toolchain defaults)"
  echo "cmake_args: ${CMAKE_ARGS[*]}"
  echo "lto: off (Basalt has no LTO option; not enabled upstream)"
  echo "python: not bundled here; see the basalt-${VER}-python-linux-x64 archive"
  echo "cublas: not bundled; loaded at run time as libcublas.so.13 (RUNPATH off)"
  echo "nvcc: $(nvcc --version | tail -1)"
  echo "cuda_packages: $(dpkg-query -W -f '${Package}=${Version} ' 'cuda-nvcc-13-0' 'cuda-cudart-dev-13-0' 'libcublas-dev-13-0' 2>/dev/null)"
  echo "gcc: $(gcc --version | head -1)"
  echo "cmake: $(cmake --version | head -1)"
  echo "build_seconds: ${build_s}"
  echo "built_at: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "ci_run: ${GITHUB_SERVER_URL:-}/${GITHUB_REPOSITORY:-}/actions/runs/${GITHUB_RUN_ID:-}"
} > "$tmp/x/${NAME}/BUILDINFO"
mkdir -p "$OUT"
tar -C "$tmp/x" -czf "$OUT/${NAME}.tar.gz" --owner=0 --group=0 "${NAME}"
cp "$tmp/x/${NAME}/BUILDINFO" "$OUT/${NAME}.BUILDINFO"
(cd "$OUT" && sha256sum "${NAME}.tar.gz" > "${NAME}.tar.gz.sha256")
rm -rf "$tmp"
ls -l "$OUT"
cat "$OUT/${NAME}.BUILDINFO"
