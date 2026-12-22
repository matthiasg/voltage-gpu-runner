#!/usr/bin/env python3
"""Fill the CI-built entries of the catalog template from built files.

    python ci/render_catalog.py --template catalog.json --dist dist \
        --base-url https://github.com/OWNER/REPO/releases/download/v0.2.0 --out dist/catalog.json

Every artifact whose url starts with "{release}/" must exist in --dist; its url becomes
--base-url/<name> and its sha256 and size are computed from the file. Artifacts pinned in the
template (weights, cuBLAS, the official Basalt archive) are left as they are. Fails if any
artifact is still unpinned afterwards.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path


def sha256(p: Path) -> str:
    h = hashlib.sha256()
    with p.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def artifacts(cat: dict):
    for e in cat["engines"].values():
        for b in e["builds"]:
            yield b["artifact"]
        yield from e.get("support", [])
    if cat.get("cublas"):
        yield cat["cublas"]["artifact"]
    for m in cat["models"].values():
        yield from m["weights"]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--template", type=Path, required=True)
    ap.add_argument("--dist", type=Path, required=True)
    ap.add_argument("--base-url", required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--allow-missing", action="store_true",
                    help="leave entries unpinned when their file is not in --dist (for partial CI runs)")
    a = ap.parse_args()
    cat = json.loads(a.template.read_text(encoding="utf-8"))
    base = a.base_url.rstrip("/")
    missing = []
    for art in artifacts(cat):
        if not art["url"].startswith("{release}/"):
            continue
        name = art["url"].split("/", 1)[1]
        f = a.dist / name
        if not f.is_file():
            missing.append(name)
            continue
        art["url"] = f"{base}/{name}"
        art["sha256"] = sha256(f)
        art["size"] = f.stat().st_size
        print(f"pinned {name}: {art['size']} bytes, sha256 {art['sha256']}")
    if missing and not a.allow_missing:
        sys.exit(f"render_catalog: not built: {', '.join(missing)}")
    unpinned = [x["name"] for x in artifacts(cat) if not x.get("sha256") or x.get("size") is None]
    if unpinned and not a.allow_missing:
        sys.exit(f"render_catalog: still unpinned: {', '.join(unpinned)}")
    a.out.write_text(json.dumps(cat, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {a.out}" + (f" (unpinned: {', '.join(missing)})" if missing else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())
