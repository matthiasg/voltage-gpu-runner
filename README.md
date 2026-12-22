# voltage-gpu-runner

`volt-runner` is a single static Linux binary that runs one batch job on a
rented GPU machine (written for VoltageGPU confidential VMs, but it only
needs Linux, an NVIDIA driver and outbound HTTPS). It does the whole job by
itself and then deletes the machine:

1. reads its configuration from environment variables (or an env file
   delivered over SSH after attestation),
2. picks what to run: either a bundle manifest (`BUNDLE`), or a model from
   the catalog (`MODEL=nano`), after preflight checks of driver, GPU, CPU and
   disk; then downloads only the files that run needs (engine, weights,
   cuBLAS if missing), with resume and streaming SHA-256 + size verification,
3. starts the engine (any OpenAI-compatible server, e.g. `llama-server`)
   and waits until it is healthy,
4. pulls work items from a hub, forwards each one to the local engine and
   reports every result immediately, retrying until the hub acknowledges the
   exact output hash,
5. sends heartbeats with progress and a cost estimate,
6. at the end sends a final report, wipes its work directory, and deletes
   its own machine through the provider API.

The runner contains no CUDA, vLLM or model code. Everything engine-specific
is in the bundle manifest or the catalog.

Status: **v0.2**. Tested end to end against mocks (Windows and the Linux CI
runner). The engines are compiled by CI on GPU-less runners; neither the
engines built here nor the runner have yet run on a real rented GPU machine.

## Lifecycle

```
start ──> telemetry probe (push or pull) ──> first heartbeat
      ──> manifest (BUNDLE) | catalog + preflight + plan (MODEL)
      ──> download + verify every artifact ──> unpack
      ──> engine start ──> health OK
      ──> job loop (next -> engine -> results -> ack) ... queue empty
      ──> flush unacknowledged results ──> final report
      ──> wipe WORK_DIR ──> drain telemetry ──> DELETE own pod
      ──> (if delete fails) shutdown -h now
```

Every exit path goes through the same tail (final report -> wipe -> delete):

| Trigger | Final `status` | Exit code |
|---|---|---|
| queue empty, all results acknowledged | `completed` | 0 |
| queue empty, some results never acknowledged | `completed_with_lost_results` | 3 |
| preflight refusal (driver, GPU, VRAM, disk, CPU without fallback) | `failed` | 1 |
| download / checksum / size / unpack / engine failure | `failed` | 1 |
| `MAX_RUNTIME` reached | `max_runtime` | 1 |
| no work for `IDLE_TIMEOUT` (hub answers "wait" or is unreachable) | `idle_timeout` | 1 |
| SIGTERM / SIGINT (Ctrl+C on Windows) | `signal` | 1 |
| hub replies `{"stop": true}` to a heartbeat | `hub_stop` | 1 |
| invalid configuration | (no report) self-delete if `VOLTAGE_POD_ID` is set | 2 |

On a hard stop (max runtime, signal, hub stop) in-flight engine requests are
dropped; the hub is expected to re-queue items it handed out but never got a
result for (lease timeout on the hub side).

## Security model

* **No secrets in the repository or in images.** The binary and the bundle
  are public or at least non-secret; all credentials arrive at runtime.
* **Configuration only after attestation.** The hub creates the VM, verifies
  the confidential-computing attestation, and only then connects over SSH and
  starts the runner with env vars, or with an env file that the runner
  deletes after reading (`--consume-env-file`).
* **Per-batch, short-lived tokens.** `RUNNER_TOKEN` should be valid for one
  batch only and expire soon after `MAX_RUNTIME`. It is sent only to the hub's
  own origins (`JOB_URL`, `BUNDLE`), never to third-party artifact hosts, and
  it is removed from the engine's environment.
* **Separate OTLP credential.** `OTEL_EXPORTER_OTLP_HEADERS` should carry a
  per-batch ingest token that can only write telemetry, not the hub token.
* **Pinned inputs.** Every artifact has a SHA-256 and size in the manifest or
  catalog; `BUNDLE_SHA256` / `CATALOG_SHA256` pin the manifest or catalog
  itself. Weights are pinned to a Hugging Face commit and their LFS SHA-256. Any mismatch aborts the run before
  the engine starts, and the machine is deleted.
* **Loopback only.** The pull-mode telemetry endpoint binds `127.0.0.1`
  only and requires `RUNNER_TOKEN`. The engine should listen on `127.0.0.1`
  too (the bind address is part of the manifest `command`, the runner does
  not enforce it).
* **Disk wipe.** At the end every file under `WORK_DIR` is overwritten with
  zeros and deleted (best effort; on SSDs and copy-on-write volumes this is
  not a guarantee, which is why the machine is also deleted).
* **Self-delete.** The runner deletes its own pod through the provider API.
  If that fails after retries and it runs as root on Linux, it powers off.
  It never powers off when `DRY_RUN` is set, when `SHUTDOWN_FALLBACK=false`,
  or when `VOLTAGE_POD_ID` is unknown.
* **Provider-side backstop.** Do not rely on the runner alone: configure the
  provider's hard stop / maximum lifetime for the pod, and let the hub alert
  when heartbeats stop while the pod still exists.
* Secrets never appear in `--check-config` output or logs (they print as
  `<redacted>`).

## Configuration

All configuration comes from environment variables. With
`--env-file PATH` the file is read first (`KEY=VALUE` lines, `#` comments,
optional quotes, optional `export `); the process environment wins over the
file. `--consume-env-file` deletes the file right after reading it.
`--check-config` validates and prints the redacted configuration, then exits.

Durations accept `90s`, `15m`, `2h 30m` or a plain number of seconds.

### Hub and job

| Variable | Default | Meaning |
|---|---|---|
| `JOB_URL` | required | Hub base URL, e.g. `https://hub.example` |
| `RUNNER_TOKEN` | required | Bearer token for the hub (per batch) |
| `BATCH_ID` | required | Batch id, `[A-Za-z0-9._-]` |
| `BUNDLE` | one of `BUNDLE`/`MODEL` | Manifest URL (fetched with the bearer token) or local path |
| `BUNDLE_SHA256` | none | Expected SHA-256 of the manifest bytes |
| `MODEL` | one of `BUNDLE`/`MODEL` | Catalog model id, e.g. `nano`, `muse` (see [Model catalog](#model-catalog)) |
| `CATALOG` | latest release's `catalog.json` | Catalog URL or local path. The token is sent only if it is on `JOB_URL`'s origin |
| `CATALOG_SHA256` | none | Expected SHA-256 of the catalog bytes (strongly recommended) |
| `ENGINE_FALLBACK` | `official` | CPU without the optimized build's flags: `official` = use the catalog's fallback build (upstream archive), `none` = abort, `always` = always use the fallback build |
| `PREFLIGHT_FACTS_FILE` | none | Testing only: read the machine facts (GPU, CPU flags, disk, cuBLAS) from a JSON file instead of probing |
| `CONCURRENCY` | `1` (catalog mode: the model's `concurrency`) | Parallel workers pulling items |
| `ITEM_TIMEOUT` | `10m` | Timeout of one engine request |
| `WORK_DIR` | `/var/lib/volt-runner` (Linux), `./volt-work` elsewhere | Downloads and engine working dir; wiped at the end |
| `WIPE_MODE` | `overwrite` | `overwrite` (zeros, then delete), `delete`, `none` |

### Limits, retries, heartbeat, cost

| Variable | Default | Meaning |
|---|---|---|
| `MAX_RUNTIME` | `6h` | Hard limit for the whole run |
| `IDLE_TIMEOUT` | `15m` | End the run when no item arrived for this long |
| `HEARTBEAT_INTERVAL` | `60s` | Heartbeat period (first one is sent at startup) |
| `REPORT_RETRIES` | `5` | Retries per result after the first attempt |
| `REPORT_BACKOFF_BASE` | `2s` | First retry delay, doubled each retry |
| `REPORT_BACKOFF_MAX` | `120s` | Cap for one retry delay |
| `REPORT_RETRY_BUDGET` | `10m` | Max total time a result may stay unacknowledged |
| `HOURLY_PRICE` | none | Machine price per hour, enables cost estimates |
| `HOURLY_PRICE_CURRENCY` | `USD` | Currency label for the estimates |

### Telemetry

| Variable | Default | Meaning |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | none | OTLP/HTTP base URL; `/v1/traces`, `/v1/logs`, `/v1/metrics` are appended. Unset = pull mode |
| `OTEL_EXPORTER_OTLP_HEADERS` | none | `key=value,key2=value2`, values URL-encoded (`authorization=Bearer%20xyz`) |
| `OTEL_EXPORTER_OTLP_PROTOCOL` | `http/protobuf` | `http/protobuf` or `http/json`; `grpc` is not implemented and falls back to `http/protobuf` |
| `OTEL_SERVICE_NAME` | `voltage-gpu-runner` | `service.name` resource attribute |
| `TELEMETRY_BUFFER_MB` | `64` | Pull-mode ring size; oldest batches are dropped (and counted) when full |
| `TELEMETRY_PULL_PORT` | `4319` | Pull endpoint port on `127.0.0.1` (`0` = any free port, reported in heartbeats) |
| `PULL_DRAIN_GRACE` | `120s` | In pull mode, how long to wait for the hub to fetch the remaining telemetry before deleting the machine |
| `RUST_LOG` | `info` | Console log filter (stderr) |

### Provider / self-delete

| Variable | Default | Meaning |
|---|---|---|
| `VOLTAGE_API_URL` | `https://api.voltagegpu.com` | Provider API base URL |
| `VOLTAGE_API_KEY` | none | Sent as `X-API-Key` |
| `VOLTAGE_POD_ID` | none | Pod to delete: `DELETE {VOLTAGE_API_URL}/api/volt/pods/{id}` |
| `DRY_RUN` | `0` | Never call the provider API; log what would be deleted. An unparsable value counts as dry run |
| `SHUTDOWN_FALLBACK` | `1` | Allow `shutdown -h now` (root, Linux) when the API delete fails |

The delete call follows the provider's API documentation at the time of
writing (`DELETE /api/volt/pods/{id}`, header `X-API-Key`). Any non-2xx answer
(including 404) counts as failure, so a wrong pod id falls back to power-off.

## Bundle manifest

```json
{
  "schema": 1,
  "artifacts": [
    {"name": "llama-server", "url": "https://artifacts.example/llama-server",
     "sha256": "<64 hex>", "size": 123456789, "executable": true},
    {"name": "model.gguf", "url": "model.gguf", "sha256": "<64 hex>", "size": 4500000000},
    {"name": "tuning.tar.gz", "url": "tuning.tar.gz", "sha256": "<64 hex>",
     "size": 1048576, "unpack": "tar.gz"}
  ],
  "engine": {
    "command": ["{artifact:llama-server}", "--host", "127.0.0.1", "--port", "{port}",
                "-m", "{artifact:model.gguf}"],
    "env": {"TUNING_DIR": "{artifact:tuning.tar.gz}"},
    "port": 0,
    "health_url": "http://127.0.0.1:{port}/health",
    "base_url": "http://127.0.0.1:{port}",
    "startup_timeout": "20m"
  }
}
```

* `name`: file name under `WORK_DIR/artifacts/`, `[A-Za-z0-9._-]` only.
* `url`: absolute `http(s)` URL, or relative to the manifest URL.
* Downloads go to `<name>.part` and resume with an HTTP `Range` request if a
  partial file exists; the hash is computed while streaming. A body larger
  than `size` is aborted immediately.
* `unpack`: `tar` or `tar.gz`; extracted into `WORK_DIR/artifacts/<name>.d/`
  (entries escaping that directory are rejected). `{artifact:<name>}` then
  points to the directory.
* `command` is an argv list, no shell. Placeholders: `{artifact:NAME}`,
  `{port}`, `{work_dir}`, `{artifacts_dir}`. `port: 0` picks a free port.
* Engine stdout/stderr lines are forwarded as log records (console and OTLP).

A full example is in [`examples/bundle.example.json`](examples/bundle.example.json).

Additions in v0.2 (used by the catalog, available to bundles too):

* `dir` on an artifact: a sub-directory of `WORK_DIR/artifacts` (`a/b`,
  validated segments). Its placeholder key is then `DIR/NAME`
  (`{artifact:qwen4/config.json}`), and `{artifacts_dir}/DIR` is a model
  directory made of several files.
* `unpack: "tar.xz"` (pure-Rust xz; decompressed to a temporary `.tar` first).
* `engine.files`: `[{"name": "basalt_config.json", "content": {...}}]` are
  written to `WORK_DIR/engine-files/` after the port is chosen and before the
  engine starts; `{file:NAME}` is the path. String values inside `content` are
  rendered like the command, and a string that is exactly `"{port}"` becomes a
  JSON number.
* On Linux the engine runs in its own process group; at the end the group
  gets SIGTERM and, after 15 s, SIGKILL, so engines that spawn their own GPU
  processes (Basalt's Python server does) do not outlive the runner.

## Model catalog

With `MODEL=<id>` the runner loads [`catalog.json`](catalog.json) (from
`CATALOG`, pinned with `CATALOG_SHA256`), gathers machine facts, runs the
preflight checks and turns the catalog entry into an ordinary manifest that
lists only what this run needs: one engine build, its support files, cuBLAS
only when the machine has none, and the selected model's weights. Two
models share the engine: switching from `nano` to `muse` changes only the
weights that are downloaded.

| Model | Engine | Weights (pinned, anonymous download) | Min VRAM |
|---|---|---|---|
| `nano` | Basalt 0.10.0 | `jesdga/Mistral-5-Nano-Basalt` `Mistral-5-Nano-Preview-MXFP4.basalt` (59.2 GB) | 80 GiB |
| `muse` | Basalt 0.10.0 | `jesdga/Muse-Glimmer-1.5-Basalt` `Muse-Glimmer-1.5-30B-NVFP4.basalt` (19.3 GB) | 29.3 GiB |
| `qwen4-perence` | Perence `0a29cc6` (**experimental**) | `RadixArk/Qwen4-35B-A3B-NVFP4` (11 shards + tokenizer/config) and `RadixArk/Qwen4-35B-A3B-Dflash2` | 31.3 GiB |

Model licences are the model authors'. Mistral 5 Nano is under the Mistral 5
Ecosystem Open-Weight License, whose commercial terms apply to serving it.

### Where the files come from

* **Weights**: Hugging Face, anonymously. All three repositories are public
  and not gated, so no token is needed. Every URL is pinned to a commit
  (`https://huggingface.co/<repo>/resolve/<commit>/<file>`) and every file has
  the SHA-256 and size of its LFS object from the Hub API, so the download is
  verified like any other artifact.
* **cuBLAS 13**: NVIDIA's public redistributable
  (`libcublas-linux-x86_64-13.1.0.3-archive.tar.xz`, the cuBLAS of CUDA
  13.0.2; SHA-256 from NVIDIA's `redistrib_13.0.2.json`). It is downloaded
  only when `libcublas.so.13` and `libcublasLt.so.13` are not already in the
  loader cache (`ldconfig -p`) or in an `LD_LIBRARY_PATH` directory; the
  engine then gets its `lib/` in front of `LD_LIBRARY_PATH`.
* **Engines**: built by this repository's CI from the pinned submodules and
  attached to a release, plus the official Basalt `linux-x64` archive from
  Basalt's own GitHub release as fallback (pinned by SHA-256).

The `catalog.json` in the repository is a **template**: the CI-built engine
entries have `"sha256": null`, `"size": null` and a `{release}/...` URL. The
release job fills them in (`ci/render_catalog.py`) and attaches the complete
`catalog.json`; the runner refuses unpinned entries. Weights, cuBLAS and the
official Basalt archive are already pinned in the template.

### Catalog format

```json
{
  "schema": 1,
  "engines": {
    "basalt": {
      "version": "0.10.0",
      "source": {"repo": "https://github.com/jesdga95/basalt", "commit": "<sha>"},
      "min_driver": "580.95.05",
      "bad_drivers": [{"min": "615", "below": "615.71.09", "reason": "..."}],
      "compute_caps": ["12.0"],
      "needs_cublas": true,
      "support": [{"name": "basalt-0.10.0-python-linux-x64.tar.gz", "url": "{release}/...",
                   "sha256": null, "size": null, "unpack": "tar.gz"}],
      "vars": {"python": "{artifact:basalt-0.10.0-python-linux-x64.tar.gz}/basalt-0.10.0-python-linux-x64/python/bin/python3"},
      "builds": [
        {"id": "sm120-x86-64-v4", "cpu_flags": ["avx512f", "avx512bw", "avx512vl"],
         "artifact": {...}, "vars": {"engine_root": "{artifact:<archive>}/<top dir>"}},
        {"id": "official-linux-x64", "fallback": true, "artifact": {...}, "vars": {...}}
      ]
    }
  },
  "cublas": {"version": "13.1.0.3", "libs": ["libcublas.so.13", "libcublasLt.so.13"],
             "artifact": {...}, "lib_dir": "libcublas-linux-x86_64-13.1.0.3-archive/lib"},
  "models": {
    "muse": {
      "engine": "basalt", "engine_version": "0.10.0", "min_vram_mib": 30000,
      "weights": [{"name": "...basalt", "url": "https://huggingface.co/.../resolve/<commit>/...",
                   "sha256": "<lfs sha256>", "size": 19307681408}],
      "concurrency": 8,
      "serve": {
        "command": ["{var:engine_root}/bin/basalt", "serve", "--config", "{file:basalt_config.json}",
                    "--python", "{var:python}"],
        "env": {"HOME": "{work_dir}"},
        "health_url": "http://127.0.0.1:{port}/health",
        "startup_timeout": "30m",
        "files": [{"name": "basalt_config.json", "content": {"version": 2,
          "models": [{"model": "{artifact:...basalt}", "alias": "muse", "gpu": 0, "kv": "int8",
                      "vision": "dynamic", "max-context": 131072, "max-running": 8}],
          "server": {"host": "127.0.0.1", "port": "{port}", "health-loading": "503"}}}]
      }
    }
  }
}
```

* Artifacts are bundle-manifest artifacts plus `unpacked_size` (for the disk
  check; archives without it count as 3x their size).
* `serve` is a manifest `engine` section; it may also use `{var:NAME}` from the
  engine's and the chosen build's `vars` (the build's win).
* `concurrency` is the number of hub workers when `CONCURRENCY` is not set;
  it matches Basalt's `max-running`.
* Basalt's `health-loading: 503` makes `/health` answer 503 until the weights
  are loaded, so the runner's "2xx = healthy" check waits for the real load.

### Preflight

Before anything large is downloaded, the runner checks (catalog mode only):

| Check | Source | Refused when |
|---|---|---|
| NVIDIA driver present | `nvidia-smi --query-gpu=name,driver_version,compute_cap,memory.total --format=csv,noheader,nounits` | `nvidia-smi` missing or failing, no GPU |
| Driver version | same | below the engine's `min_driver` (580.95.05 for both engines: CUDA 13.0 / Basalt's documented Linux minimum) |
| Known bad drivers | same | `615.x` below `615.71.09` (Basalt docs: every reply loops endlessly) |
| GPU architecture | `compute_cap` of GPU 0 | not in the engine's `compute_caps` (`12.0`) |
| VRAM | `memory.total` of GPU 0 | below the model's `min_vram_mib` |
| Disk | `df -Pk WORK_DIR` | free space below the sum of all planned artifacts (+ unpacked size) + 2 GiB |
| CPU | `flags` in `/proc/cpuinfo` | lacks `avx512f`, `avx512bw`, `avx512vl`: use the fallback build (`ENGINE_FALLBACK=official`), or abort (`none`) |
| cuBLAS 13 | `ldconfig -p`, `LD_LIBRARY_PATH` | (never refused) missing means the catalog's cuBLAS is added to the downloads |

A refusal ends the run like a checksum error: final report with
`status: failed` and the reason (prefixed `preflight:`), wipe, self-delete.
The checks are pure functions over parsed facts (`preflight.rs`,
`catalog::plan`) and are unit-tested with fake `nvidia-smi`, `/proc/cpuinfo`,
`df` and `ldconfig` output; `PREFLIGHT_FACTS_FILE` injects facts for the
end-to-end tests.

### Why sm_120 (RTX PRO 6000 Blackwell) only

The target machines are confidential VMs with an RTX PRO 6000 Blackwell
(compute capability 12.0; RTX 50xx cards are 12.0 too). Building for one
architecture keeps the CUDA build within a hosted runner's time and disk, and
lets kernels use the `sm_120a` block-scaled FP4/FP8 tensor-core instructions
these engines are written for; Basalt itself builds for exactly one compute
capability per binary. Other GPUs are refused by the preflight instead of
failing later with "no kernel image". The host side is built for
`x86-64-v4` tuned for Sapphire Rapids, because TDX hosts are Sapphire Rapids
or newer and have AVX-512; the upstream Basalt archive (runtime CPU
dispatch, no AVX-512 requirement) is the fallback for anything else.

## Engines

The engines are git submodules pinned to exact commits:

| Path | Upstream | Pinned commit | Notes |
|---|---|---|---|
| `engines/basalt` | https://github.com/jesdga95/basalt | `a4cfc94f798402d9895a55a68fdd3fafcc6ec429` (tag `v0.10.0`) | built with `BASALT_MODELS=mistral5;museglimmer` |
| `engines/perence` | https://github.com/PcificLtd/perence | `0a29cc6e837d51fd14b3b8f6d7b83b3d9e59a2b2` | experimental, see below |

Clone with `git clone --recurse-submodules`, or `git submodule update --init
--depth 1 engines/basalt` for one engine. Dependabot proposes submodule
updates weekly; a bump also needs the catalog's engine version and artifact
names updated in the same pull request.

**Perence**: `0a29cc6` is the upstream commit of the Perence build this
entry was chosen after, but that build carried a large set of additional,
unpublished changes that are not applied here. CI therefore builds plain upstream `0a29cc6` for Linux, the catalog
marks `perence` and `qwen4-perence` as experimental, and the command line
uses only upstream flags (FP8 KV cache, NVFP4 LM head, DFlash2). `patches/perence/*.patch`
would be applied by CI if added.

### Python runtime for Basalt

Basalt's server (`serve/`) is Python. The official archive ships
`pyproject.toml` + `uv.lock` and expects the user to run `uv sync`, which
needs uv, PyPI and possibly a Python download on the VM. For an offline-ish VM
start, CI builds a separate archive `basalt-<ver>-python-linux-x64.tar.gz`:
a relocatable CPython 3.12 (python-build-standalone, installed by a pinned
uv 0.12.19 whose download is SHA-256-checked) with exactly the packages of
the submodule's `uv.lock`, installed by hash (`--require-hashes`), and
byte-compiled. There is no venv (venvs hard-code absolute paths); the runner
starts `basalt serve --python <unpacked>/python/bin/python3`. CI moves the
tree to another path and imports every package to prove it is relocatable.
The same archive serves the optimized build and the official fallback build.
FFmpeg (only for video input) is not included.

## How CI builds

[`.github/workflows/build.yml`](.github/workflows/build.yml) runs on push to
`main`, pull requests, tags `v*` and manual dispatch, on free GitHub-hosted
`ubuntu-24.04` runners (no GPU; everything is compile-only). Separate jobs keep
each within 16 GB RAM, ~14 GB disk (more after `ci/free-disk.sh`) and 6 h:

| Job | What | Output |
|---|---|---|
| `runner` | `cargo fmt --check`, `clippy -D warnings`, `cargo test --workspace`, static musl release build (`RUSTFLAGS=-C target-cpu=x86-64-v3`, LTO, codegen-units=1, strip) | `volt-runner-x86_64-linux-musl` |
| `basalt` | CUDA 13.0.2 (exact apt package versions, `ci/install-cuda.sh`), GCC 13, Ninja, ccache; `Release`, `BASALT_MODELS=mistral5;museglimmer`, `CMAKE_CUDA_ARCHITECTURES=120`, `-march=x86-64-v4 -mtune=sapphirerapids`, `BASALT_CUDA_RUNPATH=OFF`, `BASALT_PYTHON_ENV=OFF`; packaged with Basalt's own `tools/package_release.py` layout | `basalt-0.10.0-sm120-x86-64-v4-linux-x64.tar.gz` |
| `basalt-python` | the Python runtime above | `basalt-0.10.0-python-linux-x64.tar.gz` |
| `perence` | same toolkit; `nvcc -gencode arch=compute_120a,code=sm_120a` cubin + `cargo build --release --features cuda --bin qwen4_live_server` with `target-cpu=x86-64-v4` (Perence loads libcuda/cuBLAS with `dlopen`, so it links without a GPU) | `perence-0a29cc6-sm120a-x86-64-v4-linux-x64.tar.gz` |
| `catalog` | fills the template from the built files, writes `SHA256SUMS` | `catalog.json`, `SHA256SUMS` |
| `release` | tags `v*` only: creates the GitHub release with every file | release assets |

Every archive has a `.sha256` and a `BUILDINFO` (submodule commit, flags,
toolkit and compiler versions, build time) next to it and inside it. Workflow
artifacts are kept 14 days. Basalt has no LTO option, so its build uses none.

To publish: push a tag `vX.Y.Z`; then start runners with
`CATALOG=https://github.com/<owner>/<repo>/releases/download/vX.Y.Z/catalog.json`
and `CATALOG_SHA256=<sha256 of that file>`.

### Adding a model

1. Make sure the weights are in a public, non-gated Hugging Face repo, and
   pin them: `python tools/hf_pin.py <repo> <file>...` (add `--dir <name>`
   for a model made of several files). It resolves `main` to a commit and
   prints catalog artifact entries with the LFS SHA-256 and size, without
   downloading the large files.
2. If the model needs an architecture the Basalt build leaves out, add its id
   to `BASALT_MODELS` in `ci/build-basalt.sh` (the upstream fallback archive
   has every model).
3. Add an entry under `models` in `catalog.json`: `engine`,
   `engine_version`, `min_vram_mib`, `weights`, `concurrency` and `serve`
   (copy `muse` for Basalt).
4. `cargo test` (the catalog template is parsed by a unit test), push, tag a
   release.

## Hub protocol

All calls are `POST {JOB_URL}/v1/runner/{BATCH_ID}/...` with
`Authorization: Bearer {RUNNER_TOKEN}` and JSON bodies.

### `next` - get one item

Request: `{"runner_id": "<hex>", "worker": 0}`

| Response | Meaning |
|---|---|
| `200` + item | process this item |
| `204` (or `200` with empty body / `{}` / `null`) | queue finished for this runner |
| `202`, `429`, `503` (+ optional `Retry-After` seconds) | nothing yet, ask again; counts towards `IDLE_TIMEOUT` |

Item:

```json
{"id": "item-17", "kind": "chat", "request": {"model": "m", "messages": [...]}}
```

`kind`: `chat` (default, `/v1/chat/completions`), `completions`,
`embeddings`, `rerank`; or give `"path": "/v1/..."` explicitly. `request` is
forwarded unchanged except that `stream` is forced to `false`.

### `results` - report one result

```json
{
  "runner_id": "...", "item_id": "item-17",
  "status": "ok", "engine_status": 200,
  "output": "<raw engine response body as a string>",
  "output_sha256": "<sha256 of the UTF-8 bytes of output>",
  "error": null,
  "usage": {"prompt_tokens": 12, "completion_tokens": 80, "total_tokens": 92},
  "started_at_unix_ms": 1767225600000, "duration_ms": 950,
  "cost_estimate": 0.00066
}
```

`status` is `error` (with `error` set) when the engine returned non-2xx or
was unreachable; that still counts as a result. The hub must answer, after
it has stored the result durably:

```json
{"item_id": "item-17", "sha256": "<same output_sha256>"}
```

Anything else (non-2xx, other id, other hash) counts as not acknowledged:
the result stays in memory and is retried with exponential backoff. After
`REPORT_RETRIES` retries or `REPORT_RETRY_BUDGET` the result is logged as
`RESULT LOST` and listed in the final report. Losing results is accepted;
the machine is deleted anyway.

Per-item `cost_estimate` = `HOURLY_PRICE x duration / 3600 / CONCURRENCY`
(wall-clock attribution; the hub can re-attribute from `duration_ms` and
token counts).

### `heartbeat`

Sent at startup and every `HEARTBEAT_INTERVAL`:

```json
{
  "runner_id": "...", "batch_id": "...", "seq": 0, "version": "0.1.0",
  "phase": "download", "telemetry_mode": "push", "telemetry_pull_addr": null,
  "trace_id": "<32 hex>",
  "items_done": 0, "items_failed": 0,
  "results_acked": 0, "results_unacked": 0, "results_lost": 0,
  "bytes_downloaded": 0, "elapsed_s": 0.01,
  "cost_estimate": {"hourly_price": 2.5, "currency": "USD", "so_far": 0.0}
}
```

`phase`: `starting`, `download`, `engine_start`, `running`, `engine_stop`,
`reporting`, `final`. The reply may be `{"stop": true}` to end the run
gracefully. The hub should alert when heartbeats stop while the pod still
exists.

### `final`

```json
{
  "runner_id": "...", "batch_id": "...", "status": "completed", "reason": "completed",
  "items_done": 5, "items_failed": 0, "results_acked": 5, "lost_results": [],
  "bytes_downloaded": 4600000000, "started_at_unix_ms": 1767225600000,
  "elapsed_s": 812.4,
  "cost_estimate": {"hourly_price": 2.5, "currency": "USD", "total": 0.56},
  "telemetry_mode": "push", "trace_id": "<32 hex>", "dry_run": false
}
```

The cost estimate covers the runner's lifetime only; the hub adds the time
between pod creation and runner start.

## Telemetry modes

The runner emits OTLP traces (one trace per run; spans `runner`, `download`,
`download.artifact`, `verify`, `unpack`, `engine_start`, `item`, `report`,
`final_report`, `wipe`, `delete`), logs (runner events and engine
stdout/stderr) and metrics (`runner.heartbeat`, `runner.items_done`,
`runner.items_failed`, `runner.bytes_downloaded`, `runner.results_unacked`,
`runner.results_lost`, `runner.cost_estimate`). Resource attributes:
`service.name`, `service.version`, `batch.id`, `runner.id`,
`cloud.resource_id` (pod id).

**Push** (preferred): at startup the runner sends one empty trace export to
the endpoint. If it is accepted, telemetry is pushed as OTLP/HTTP
(`application/x-protobuf`, or JSON with `http/json`) once per second.

**Pull** (fallback): if the probe fails, no endpoint is configured, or a push
fails twice in a row later (switch is one-way), batches are serialized as
OTLP/JSON into a bounded in-memory ring (`TELEMETRY_BUFFER_MB`) and served on
`127.0.0.1:TELEMETRY_PULL_PORT`:

```
GET /v1/telemetry?cursor=0&max=100
Authorization: Bearer {RUNNER_TOKEN}

{"next_cursor": 12, "dropped": 0, "pending": 12,
 "batches": [{"seq": 0, "signal": "traces", "payload": {<ExportTraceServiceRequest as OTLP/JSON>}}, ...]}
```

Requesting with `cursor=N` acknowledges and frees all batches below `N`. The
hub reaches the endpoint through an SSH tunnel
(`ssh -L 4319:127.0.0.1:4319 ...`) and forwards each `payload` unchanged to
its collector at `/v1/{signal}` with `Content-Type: application/json`. The
mode and the pull address are in every heartbeat. Before deleting the machine
the runner waits up to `PULL_DRAIN_GRACE` for the hub to fetch everything;
the `delete` span itself can only be delivered in push mode.

The runner uses the `opentelemetry-proto` message types directly instead of
the OpenTelemetry SDK pipeline, so that push and pull share exactly the same
records and the switch loses nothing.

## Building

Requirements: a recent stable Rust toolchain. No OpenSSL: TLS is rustls with
`ring` and the bundled Mozilla root certificates (`webpki-roots`).

```sh
cargo build --release -p volt-runner
cargo test --workspace          # unit + end-to-end tests against mocks
```

The end-to-end tests (`crates/volt-runner/tests/e2e.rs`) start an in-process
mock hub, artifact server, OTLP collector and provider API, serve the
`mock-engine` binary as a downloadable artifact and run the real
`volt-runner` binary against them: happy path with resume, unpack, push
telemetry and self-delete; wrong checksum; unacknowledged-result retries;
lost results; pull mode with a dead collector plus `DRY_RUN`; idle timeout;
max runtime; hub stop; env file handling. `crates/volt-runner/tests/catalog_e2e.rs`
runs catalog mode: fallback build plus cuBLAS (`tar.xz`) download and a
rendered engine config, the optimized build without cuBLAS, a preflight
refusal (driver 615.50) before any download, and `ENGINE_FALLBACK=none`.

### Static Linux binary (from any host)

Using [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) and
[Zig](https://ziglang.org) as the cross linker:

```sh
rustup target add x86_64-unknown-linux-musl
cargo install cargo-zigbuild
# zig must be on PATH
cargo zigbuild --release -p volt-runner --target x86_64-unknown-linux-musl
# -> target/x86_64-unknown-linux-musl/release/volt-runner (static, stripped)
```

On Linux, `cargo build --release --target x86_64-unknown-linux-musl` with
`musl-tools` installed works as well.

### Mock stack for manual testing

```sh
cargo build -p mock-services
target/debug/mock-hub --engine target/debug/mock-engine --model <any file>
# prints the env vars to start volt-runner with (DRY_RUN=1)
```

## Workspace layout

```
crates/volt-runner      the runner (binary + library)
crates/mock-services    mock hub, mock OpenAI engine, mock OTLP collector,
                        mock provider API (library + mock-hub, mock-engine binaries)
catalog.json            model catalog template (see "Model catalog")
engines/                pinned engine submodules (basalt, perence)
ci/                     CI build scripts (CUDA install, engine builds, catalog render)
tools/hf_pin.py         pin Hugging Face files for the catalog
examples/               example manifest and env file (placeholders only)
```

## License

Licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
* MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. Unless you explicitly state otherwise, any contribution
intentionally submitted for inclusion in the work by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without any additional
terms or conditions.
