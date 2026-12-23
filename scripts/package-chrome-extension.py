#!/usr/bin/env python3
"""Zips d1v-chrome/extension for upload to the Chrome Web Store.

The store refuses a manifest with a `key` and assigns the listing an id of its own, so
the uploaded manifest has none. After the first upload, add that id to the allowed ids
(see "Web Store release" in d1v-chrome/README.md).
"""

from __future__ import annotations

import argparse
import json
import sys
import zipfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
EXTENSION = REPO_ROOT / "d1v-chrome" / "extension"


def package(source: Path, output: Path) -> Path:
    output.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(output, "w", zipfile.ZIP_DEFLATED) as archive:
        for path in sorted(source.rglob("*")):
            relative = path.relative_to(source)
            if path.is_dir() or any(part.startswith(".") for part in relative.parts):
                continue
            content = path.read_bytes()
            if relative.as_posix() == "manifest.json":
                manifest = json.loads(content)
                manifest.pop("key", None)
                content = (json.dumps(manifest, indent=2, ensure_ascii=False) + "\n").encode()
            # A fixed date: the same files give the same archive.
            entry = zipfile.ZipInfo(relative.as_posix(), (1980, 1, 1, 0, 0, 0))
            entry.external_attr = 0o644 << 16
            archive.writestr(entry, content, zipfile.ZIP_DEFLATED)
    return output


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--output", type=Path, help="the zip file to write (default: under target/)")
    args = parser.parse_args()
    version = json.loads((EXTENSION / "manifest.json").read_text(encoding="utf-8"))["version"]
    output = args.output or REPO_ROOT / "target" / f"d1v-chrome-extension-{version}.zip"
    print(package(EXTENSION, output))
    return 0


if __name__ == "__main__":
    sys.exit(main())
