import gzip
import io
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile


SCRIPT = Path(__file__).resolve().parents[1] / "scripts/extract_archive.py"


class ArchiveTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        with zipfile.ZipFile(self.root / "pkg.zip", "w") as bundle:
            bundle.writestr("data.txt", "packaged")
        with tarfile.open(self.root / "pkg.tar.gz", "w:gz") as bundle:
            info = tarfile.TarInfo("data.txt")
            info.size = len(b"packaged")
            bundle.addfile(info, io.BytesIO(b"packaged"))
        (self.root / "data.txt.gz").write_bytes(gzip.compress(b"packaged"))

    def invoke(self, *args):
        return subprocess.run([sys.executable, "-B", "-X", "utf8", str(SCRIPT), *args],
                              cwd=self.root, capture_output=True, encoding="utf8")

    def test_listing_only(self):
        files = set(self.root.iterdir())
        for path in files:
            result = self.invoke("--list", path.name)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "data.txt")
            self.assertEqual(set(self.root.iterdir()), files)

    def test_list_rejects_invalid_compression_header(self):
        for ext in ("gz", "xz", "bz2"):
            name = self.root / ("fake." + ext)
            name.write_bytes(b"plain text")
            self.assertNotEqual(self.invoke("--list", name.name).returncode, 0)
            self.assertFalse((self.root / "fake").exists())

    def test_failed_decompression_removes_partial_output(self):
        name = self.root / "broken.txt.gz"
        name.write_bytes(gzip.compress(b"content" * 50000)[:-2])
        dest = self.root / "empty"
        dest.mkdir()
        self.assertNotEqual(self.invoke(name.name, "--dest", str(dest)).returncode, 0)
        self.assertEqual(list(dest.iterdir()), [])

    def test_default_directory_preserved(self):
        dest = self.root / "pkg"
        dest.mkdir()
        old = dest / "data.txt"
        old.write_text("edited")
        self.assertEqual(self.invoke("--list", "pkg.zip").returncode, 0)
        for name in ("pkg.zip", "pkg.tar.gz"):
            self.assertNotEqual(self.invoke(name).returncode, 0)
            self.assertEqual(old.read_text(), "edited")
        self.assertNotEqual(self.invoke("data.txt.gz", "--dest", "pkg").returncode, 0)
        self.assertEqual(old.read_text(), "edited")

    def test_extract_to_new_or_empty_directory(self):
        for i, name in enumerate(("pkg.zip", "pkg.tar.gz", "data.txt.gz")):
            dest = self.root / str(i)
            if i:
                dest.mkdir()
            result = self.invoke(name, "--dest", str(dest))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((dest / "data.txt").read_text(), "packaged")


if __name__ == "__main__":
    unittest.main()
