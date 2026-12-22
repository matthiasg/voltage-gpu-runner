#!/usr/bin/env bash
# Minimal CUDA 13.0.2 toolkit for GPU-less build runners (Ubuntu 24.04, x86_64):
# nvcc, the CUDA runtime and cuBLAS development files, at the exact package
# versions of the CUDA 13.0.2 release (NVIDIA's redistrib_13.0.2.json), from
# NVIDIA's apt repository. The repository key package is pinned by SHA-256.
set -euo pipefail

KEYRING=cuda-keyring_1.1-1_all.deb
KEYRING_SHA256=d2a6b11c096396d868758b86dab1823b25e14d70333f1dfa74da5ddaf6a06dba

cd "${RUNNER_TEMP:-/tmp}"
curl -fsSLO "https://developer.download.nvidia.com/compute/cuda/repos/ubuntu2404/x86_64/${KEYRING}"
echo "${KEYRING_SHA256}  ${KEYRING}" | sha256sum -c -
sudo dpkg -i "${KEYRING}"
sudo apt-get update -q
sudo apt-get install -y -q --no-install-recommends \
  ninja-build ccache \
  cuda-nvcc-13-0=13.0.88-1 cuda-crt-13-0=13.0.88-1 libnvvm-13-0=13.0.88-1 \
  cuda-cudart-13-0=13.0.96-1 cuda-cudart-dev-13-0=13.0.96-1 cuda-cccl-13-0=13.0.85-1 \
  cuda-nvrtc-13-0=13.0.88-1 cuda-nvrtc-dev-13-0=13.0.88-1 \
  cuda-cuobjdump-13-0=13.0.85-1 cuda-nvdisasm-13-0=13.0.85-1 \
  libcublas-13-0=13.1.0.3-1 libcublas-dev-13-0=13.1.0.3-1

CUDA=/usr/local/cuda-13.0
"${CUDA}/bin/nvcc" --version
if [ -n "${GITHUB_PATH:-}" ]; then
  echo "${CUDA}/bin" >> "${GITHUB_PATH}"
  echo "CUDA_PATH=${CUDA}" >> "${GITHUB_ENV}"
fi
