"""Refresh the reviewed Hugging Face Space snapshot embedded in the Edgee CLI."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import ssl
import sys
import tempfile
from urllib.request import urlopen


MANIFEST = Path(__file__).resolve().parents[1] / "src/commands/reflex/playground/ui.json"
SPACE = "edgee/reflex-code"
HUB = "https://huggingface.co"
SHA = re.compile(r"[0-9a-f]{40}")
# Keep in sync with mime() in playground/ui.rs. Never include the Python server.
ASSET = re.compile(
    r"static/(?:[\w-][\w.-]*/)*[\w-][\w.-]*\.(?:css|m?js|json|svg|jpe?g|png|webp|woff2)",
    re.ASCII,
)
REQUIRED = {"index.html", "static/playground.js", "static/playground.css", "static/examples.json"}


def fetch(url, limit):
    with urlopen(url, timeout=30) as response:
        data = response.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"Unexpected size for {url}")
    return data


def snapshot(ref):
    if ref != "main" and not SHA.fullmatch(ref):
        raise ValueError("Use main or a full Space commit SHA for PLAYGROUND_REVISION")
    info = json.loads(fetch(f"{HUB}/api/spaces/{SPACE}/revision/{ref}?blobs=true", 1024 * 1024))
    revision = info["sha"]
    if not SHA.fullmatch(revision) or ref not in ("main", revision):
        raise ValueError("Unexpected Space revision")

    files = {}
    remaining = 8 * 1024 * 1024
    for item in info["siblings"]:
        name = item["rfilename"]
        if name != "index.html" and not ASSET.fullmatch(name):
            continue
        size, blob = item["size"], item["blobId"]
        if name in files or not SHA.fullmatch(blob) or not 0 < size <= remaining:
            raise ValueError(f"Invalid asset metadata for {name}")
        remaining -= size
        data = fetch(f"{HUB}/spaces/{SPACE}/resolve/{revision}/{name}", size)
        digest = hashlib.sha256(data).hexdigest()
        # LFS blob IDs identify pointers. Verify the resolved bytes against the LFS digest.
        if item.get("lfs"):
            matches = digest == item["lfs"]["sha256"]
        else:
            matches = hashlib.sha1(f"blob {size}\0".encode() + data).hexdigest() == blob
        if len(data) != size or not matches:
            raise ValueError(f"Space content verification failed for {name}")
        if name == "index.html" and not all(s in data for s in (b"{{examples}}", b"</body>")):
            raise ValueError("Space template changed. Review Ui::page before updating")
        if name == "static/examples.json":
            json.loads(data)
        files[name] = dict(name=name, blob=blob, size=size, sha256=digest)

    missing = REQUIRED - files.keys()
    if missing:
        raise ValueError(f"Missing required Space files: {sorted(missing)}")
    return {"revision": revision, "files": [files[name] for name in sorted(files)]}


def update(path, ref, check):
    current = json.loads(path.read_text(encoding="utf-8"))
    latest = snapshot(ref)
    old = {f["name"]: f for f in current["files"]}
    new = {f["name"]: f for f in latest["files"]}
    print(f"Space {SPACE}  {current['revision']} -> {latest['revision']}")
    if old == new:
        print("No playground asset changes. Keeping the current pin.")
        return 0
    for name in sorted(old.keys() | new.keys()):
        if old.get(name) != new.get(name):
            kind = "added" if name not in old else "removed" if name not in new else "changed"
            print(f"  {kind:7} {name}")
    print(f"Review the UI before merging: {HUB}/spaces/{SPACE}/tree/{latest['revision']}")
    if check:
        return 1

    # Replace in one operation only after verifying the entire snapshot.
    with tempfile.TemporaryDirectory(dir=path.parent) as temp:
        candidate = Path(temp) / path.name
        candidate.write_text(json.dumps(latest, indent=2) + "\n", encoding="utf-8")
        candidate.replace(path)
    print(f"Updated {path.name}. Review the diff and run the playground locally.")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="Report changes without writing (exit 1 if changed)")
    args = parser.parse_args()
    try:
        # Python.org macOS installers can lack a default OpenSSL CA bundle.
        if sys.platform == "darwin" and not ssl.get_default_verify_paths().cafile:
            os.environ.setdefault("SSL_CERT_FILE", "/etc/ssl/cert.pem")
        return update(MANIFEST, os.environ.get("PLAYGROUND_REVISION", "main"), args.check)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"Cannot update playground: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
