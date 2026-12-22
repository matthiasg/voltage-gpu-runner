#!/usr/bin/env bash
# Build Perence's qwen4_live_server from engines/perence (per its docs/BUILDING.md)
# for sm_120a (RTX PRO 6000 / RTX 50xx Blackwell) and an x86-64-v4 CPU. Perence loads
# libcuda and cuBLAS with dlopen at run time, so no GPU or driver is needed to build.
#
#   ci/build-perence.sh OUT_DIR
set -euo pipefail

OUT=${1:?usage: build-perence.sh OUT_DIR}
SRC=engines/perence
JOBS=${JOBS:-$(nproc)}
COMMIT=$(git -C "$SRC" rev-parse HEAD)
SHORT=$(git -C "$SRC" rev-parse --short=7 HEAD)
NAME="perence-${SHORT}-sm120a-x86-64-v4-linux-x64"
NVCC_ARGS=(-O3 -gencode arch=compute_120a,code=sm_120a --use_fast_math -DQWEN4_ENABLE_PDL -cubin)
export RUSTFLAGS="-C target-cpu=x86-64-v4"
W=$(mktemp -d)
mkdir -p "$W/$NAME/bin" "$W/$NAME/lib"

if [ -d patches/perence ] && ls patches/perence/*.patch >/dev/null 2>&1; then
  for p in patches/perence/*.patch; do echo "== apply $p"; git -C "$SRC" apply --index "$(pwd)/$p"; done
fi

echo "== cubin sm_120a"
start=$(date +%s)
nvcc "${NVCC_ARGS[@]}" "$SRC/crates/qwen4-kernels/kernels/qwen4_sm120.cu" -o "$W/$NAME/lib/qwen4_sm120a.cubin"
echo "== cargo build qwen4_live_server (-j ${JOBS})"
(cd "$SRC" && cargo build --release --locked --features cuda --bin qwen4_live_server -j "${JOBS}")
build_s=$(( $(date +%s) - start ))
cp "$SRC/target/release/qwen4_live_server" "$W/$NAME/bin/"
strip "$W/$NAME/bin/qwen4_live_server" || true
cp "$SRC/LICENSE" "$SRC/README.md" "$W/$NAME/"
mkdir -p "$W/$NAME/docs" && cp "$SRC/docs/BUILDING.md" "$W/$NAME/docs/"
{
  echo "engine: perence (qwen4_live_server)"
  echo "source: https://github.com/PcificLtd/perence"
  echo "commit: ${COMMIT}"
  echo "patches: $(ls patches/perence/*.patch 2>/dev/null | tr '\n' ' ' || true)"
  echo "nvcc_args: ${NVCC_ARGS[*]}"
  echo "rustflags: ${RUSTFLAGS}"
  echo "rustc: $(rustc --version)"
  echo "nvcc: $(nvcc --version | tail -1)"
  echo "cuda_packages: $(dpkg-query -W -f '${Package}=${Version} ' 'cuda-nvcc-13-0' 'libcublas-dev-13-0' 2>/dev/null)"
  echo "build_seconds: ${build_s}"
  echo "built_at: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "ci_run: ${GITHUB_SERVER_URL:-}/${GITHUB_REPOSITORY:-}/actions/runs/${GITHUB_RUN_ID:-}"
} > "$W/$NAME/BUILDINFO"
mkdir -p "$OUT"
tar -C "$W" -czf "$OUT/${NAME}.tar.gz" --owner=0 --group=0 "$NAME"
cp "$W/$NAME/BUILDINFO" "$OUT/${NAME}.BUILDINFO"
(cd "$OUT" && sha256sum "${NAME}.tar.gz" > "${NAME}.tar.gz.sha256")
rm -rf "$W"
ls -l "$OUT"
cat "$OUT/${NAME}.BUILDINFO"
