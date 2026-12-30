"""Offline tests for the playground manifest updater."""

import contextlib
import hashlib
import importlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


updater = importlib.import_module("update-playground")


class PlaygroundUpdate(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "ui.json"
        self.path.write_text(json.dumps({"revision": "a" * 40, "files": []}))
        self.revision = "b" * 40
        self.assets = {
            "static/playground.js": b"js",
            "static/examples.json": b"{}",
            "index.html": b"<body>{{examples}}</body>",
            "static/playground.css": b"css",
            "static/img/card.jpg": b"image",
        }
        self.siblings = [
            {"rfilename": name, "size": len(data),
             "blobId": hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest()}
            for name, data in self.assets.items()
        ]
        self.siblings[-1].update(blobId="c" * 40, lfs={"sha256": hashlib.sha256(b"image").hexdigest()})

    def fetch(self, url, limit):
        if "/api/spaces/" in url:
            return json.dumps({"sha": self.revision, "siblings": self.siblings}).encode()
        prefix = f"{updater.HUB}/spaces/{updater.SPACE}/resolve/{self.revision}/"
        self.assertTrue(url.startswith(prefix))
        return self.assets[url[len(prefix):]]

    def update(self, check=False, ref="main"):
        with patch.object(updater, "fetch", self.fetch), contextlib.redirect_stdout(io.StringIO()):
            return updater.update(self.path, ref, check)

    def test_preview_then_apply_one_immutable_snapshot(self):
        self.siblings.extend({"rfilename": name} for name in (
            "app.py", "static/fonts.py", "static/../other.js", "static/.hidden.js",
        ))
        before = self.path.read_bytes()
        self.assertEqual(self.update(check=True), 1)
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual(self.update(ref=self.revision), 0)
        manifest = json.loads(self.path.read_text())
        self.assertEqual(manifest["revision"], self.revision)
        self.assertEqual([f["name"] for f in manifest["files"]], sorted(self.assets))
        for f in manifest["files"]:
            self.assertEqual(f["sha256"], hashlib.sha256(self.assets[f["name"]]).hexdigest())
        image = next(f for f in manifest["files"] if f["name"].endswith(".jpg"))
        self.assertEqual(image["blob"], "c" * 40)

        # A server-only commit should not produce a CLI diff.
        before = self.path.read_bytes()
        self.revision = "d" * 40
        self.siblings.reverse()
        self.assertEqual(self.update(), 0)
        self.assertEqual(self.path.read_bytes(), before)

    def test_corrupt_content_never_overwrites_the_manifest(self):
        before = self.path.read_bytes()
        for name in ("static/playground.js", "static/img/card.jpg"):
            with self.subTest(name=name), patch.dict(self.assets, {name: b"x" * len(self.assets[name])}):
                with self.assertRaisesRegex(ValueError, "verification failed"):
                    self.update()
                self.assertEqual(self.path.read_bytes(), before)

    def test_wrong_revision_and_missing_required_assets_are_rejected(self):
        with self.assertRaisesRegex(ValueError, "revision"):
            self.update(ref="d" * 40)
        self.siblings.pop(0)
        with self.assertRaisesRegex(ValueError, "playground.js"):
            self.update()


if __name__ == "__main__":
    unittest.main()
