"""Release manifest checks independent of the host platform."""
import hashlib
from pathlib import Path
import tempfile
import unittest
import zipfile

from test_package import TAG, VERSION, scoop_manifest


class ManifestTest(unittest.TestCase):
    def test_exact_archive_layout_and_digest(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / f"diffslice-{TAG}-x86_64-pc-windows-msvc.zip"
            with zipfile.ZipFile(path, "w") as archive:
                archive.writestr("diffslice.exe", b"unexpected")
            with self.assertRaises(ValueError):
                scoop_manifest(path)
            with zipfile.ZipFile(path, "w") as archive:
                archive.writestr(path.stem + "/diffslice.exe", b"example")
            manifest = scoop_manifest(path)
            self.assertEqual(manifest["version"], VERSION)
            item = manifest["architecture"]["64bit"]
            self.assertEqual(item["extract_dir"], path.stem)
            self.assertTrue(item["url"].endswith("/" + TAG + "/" + path.name))
            self.assertEqual(item["hash"], hashlib.sha256(path.read_bytes()).hexdigest())
