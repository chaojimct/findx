#!/usr/bin/env python3
"""Pack the optional FindX OCR component (ocr-v1) into dist/findx-ocr-v1.zip.

The component is intentionally NOT shipped with the app: the service downloads
it only after the user enables OCR. This script builds the payload from pinned,
hash-verified upstream artifacts:

  * Microsoft ONNX Runtime 1.31.0 (MIT), win-x64 native DLLs from NuGet
  * PP-OCRv6 small det/rec + PP-OCRv4 cls + dictionary (Apache-2.0, RapidOCR
    distribution on ModelScope)

It writes the final zip and fills `ocr/component.json` with the zip digest and
per-file digests so the runtime can verify both the download and every entry.
"""

from __future__ import annotations

import hashlib
import io
import json
import shutil
import sys
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "crates" / "findx2-content" / "ocr" / "component.json"
CACHE = ROOT / "target" / "ocr-pack-cache"
DIST = ROOT / "dist"
ZIP_NAME = "findx-ocr-v1.zip"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def download(url: str, dest: Path, expected_sha: str | None = None) -> Path:
    if dest.is_file() and (expected_sha is None or sha256_file(dest) == expected_sha):
        print(f"cached  {dest.name}")
        return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".part")
    print(f"fetch   {url}")
    with urllib.request.urlopen(url, timeout=120) as resp, tmp.open("wb") as out:
        total = int(resp.headers.get("content-length") or 0)
        done = 0
        while True:
            chunk = resp.read(1 << 20)
            if not chunk:
                break
            out.write(chunk)
            done += len(chunk)
            if total:
                pct = done * 100 // total
                print(f"\r        {done/1048576:6.1f}/{total/1048576:6.1f} MB {pct:3d}%", end="")
        print()
    if expected_sha and sha256_file(tmp) != expected_sha:
        tmp.unlink(missing_ok=True)
        raise SystemExit(f"hash mismatch for {url}")
    tmp.replace(dest)
    return dest


def main() -> int:
    spec = json.loads(MANIFEST.read_text(encoding="utf-8"))
    stage = ROOT / "target" / "ocr-component" / spec["version"]
    if stage.exists():
        shutil.rmtree(stage)
    stage.mkdir(parents=True)

    ort = spec["onnxruntime"]
    nupkg = download(ort["nupkg_url"], CACHE / "microsoft.ml.onnxruntime.1.31.0.nupkg", ort["nupkg_sha256"])
    files: list[dict] = []
    with zipfile.ZipFile(nupkg) as z:
        for entry in ort["entries"]:
            data = z.read(entry["entry"])
            digest = hashlib.sha256(data).hexdigest()
            if digest != entry["sha256"]:
                raise SystemExit(f"nupkg entry hash mismatch: {entry['entry']}")
            (stage / entry["name"]).write_bytes(data)
            files.append({"name": entry["name"], "sha256": digest, "bytes": len(data)})
            print(f"extract {entry['name']} ({len(data)} bytes)")

    for model in spec["models"]:
        path = download(model["url"], CACHE / model["name"], model["sha256"])
        shutil.copy2(path, stage / model["name"])
        digest = sha256_file(stage / model["name"])
        if digest != model["sha256"] or (stage / model["name"]).stat().st_size != model["bytes"]:
            raise SystemExit(f"model hash/size mismatch: {model['name']}")
        files.append({"name": model["name"], "sha256": digest, "bytes": model["bytes"]})
        print(f"model   {model['name']} ({model['bytes']} bytes)")

    notices = ROOT / "docs" / "ocr" / "THIRD-PARTY-NOTICES.txt"
    if notices.is_file():
        shutil.copy2(notices, stage / "THIRD-PARTY-NOTICES.txt")
        files.append(
            {
                "name": "THIRD-PARTY-NOTICES.txt",
                "sha256": sha256_file(stage / "THIRD-PARTY-NOTICES.txt"),
                "bytes": (stage / "THIRD-PARTY-NOTICES.txt").stat().st_size,
            }
        )

    inner = {
        "version": spec["version"],
        "model_set": spec["model_set"],
        "display_name": spec["display_name"],
        "files": files,
    }
    (stage / "manifest.json").write_text(json.dumps(inner, ensure_ascii=False, indent=2), encoding="utf-8")

    DIST.mkdir(exist_ok=True)
    zip_path = DIST / ZIP_NAME
    tmp_zip = zip_path.with_suffix(".zip.part")
    with zipfile.ZipFile(tmp_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for item in sorted(stage.iterdir()):
            z.write(item, arcname=item.name)
    tmp_zip.replace(zip_path)

    zip_sha = sha256_file(zip_path)
    spec["zip_sha256"] = zip_sha
    spec["zip_bytes"] = zip_path.stat().st_size
    spec["files"] = files
    MANIFEST.write_text(json.dumps(spec, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    print()
    print(f"zip     {zip_path} ({spec['zip_bytes']} bytes)")
    print(f"sha256  {zip_sha}")
    print(f"manifest updated: {MANIFEST}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
