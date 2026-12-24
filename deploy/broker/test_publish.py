"""Upload spool tests for the restricted publisher; never contact the host."""
import contextlib
import importlib.util
import io
import os
import pathlib
import runpy
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

SOURCE = pathlib.Path(__file__).with_name("publish.py")
SHA, OTHER = "a" * 40, "b" * 40


@unittest.skipUnless(os.name == "posix", "requires POSIX file locks")
class SpoolTests(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location("publisher", SOURCE)
        self.publisher = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.publisher)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name).resolve() / "incoming"

    def publish(self, command, payload=b"", free=100 * 1024**3):
        with patch.object(self.publisher, "ROOT", self.root), \
                patch.object(self.publisher.os, "geteuid", return_value=1001), \
                patch.object(self.publisher.shutil, "disk_usage", return_value=SimpleNamespace(free=free)), \
                patch.object(self.publisher.sys, "stdin", SimpleNamespace(buffer=io.BytesIO(payload))), \
                patch.dict(os.environ, {"SSH_ORIGINAL_COMMAND": command}):
            self.publisher.main()

    def archive(self, sha):
        return self.root / sha / ("vozen-rust-" + sha + ".tar.gz")

    def leave(self, path, content=b"left behind"):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        return path

    def test_put_removes_archives_of_other_revisions(self):
        self.leave(self.archive(OTHER))
        self.leave(self.root / OTHER / "upload-killed")
        self.leave(self.root / SHA / "upload-killed")
        self.publish("put " + SHA, b"new archive")
        self.assertEqual(self.archive(SHA).read_bytes(), b"new archive")
        self.assertEqual([path.name for path in (self.root / SHA).iterdir()], [self.archive(SHA).name])
        self.assertFalse((self.root / OTHER).exists())

    def test_put_recovers_from_a_spool_over_the_capacity_limit(self):
        for sha in ("b" * 40, "c" * 40, "d" * 40):
            with self.leave(self.archive(sha)).open("r+b") as stream:
                stream.truncate(3 * 1024**3 // 2)
        self.publish("put " + SHA, b"new archive")
        self.assertEqual(self.archive(SHA).read_bytes(), b"new archive")

    def test_put_leaves_unrelated_names_alone(self):
        unrelated = self.leave(self.root / "notes" / "upload-instructions")
        self.publish("put " + SHA, b"new archive")
        self.assertTrue(unrelated.exists())

    def test_put_refuses_when_disk_is_low(self):
        self.leave(self.archive(OTHER))
        with self.assertRaisesRegex(self.publisher.Refusal, "less than 3 GiB free"):
            self.publish("put " + SHA, b"new archive", free=3 * 1024**3 - 1)
        self.assertFalse((self.root / SHA).exists())
        self.assertFalse(self.archive(OTHER).exists())
        self.publish("put " + SHA, b"new archive", free=3 * 1024**3)
        self.assertTrue(self.archive(SHA).exists())

    def test_cleanup_removes_only_the_named_revision(self):
        self.leave(self.archive(SHA))
        self.leave(self.root / SHA / "upload-killed")
        self.leave(self.archive(OTHER))
        self.publish("cleanup " + SHA)
        self.assertFalse((self.root / SHA).exists())
        self.assertTrue(self.archive(OTHER).exists())
        self.publish("cleanup " + SHA)

    def test_only_fixed_refusals_are_explained(self):
        real = pathlib.Path
        spool = str(self.publisher.ROOT)
        for free, message in ((0, "refused: less than 3 GiB free for the incoming archive"),
                              (100 * 1024**3, "refused or failed.")):
            with self.subTest(free=free), contextlib.redirect_stderr(io.StringIO()) as errors, \
                    patch("pathlib.Path", side_effect=lambda value: self.root if real(value) == real(spool) else real(value)), \
                    patch("os.geteuid", return_value=1001), \
                    patch("shutil.disk_usage", return_value=SimpleNamespace(free=free)), \
                    patch("sys.stdin", SimpleNamespace(buffer=io.BytesIO(b""))), \
                    patch.dict(os.environ, {"SSH_ORIGINAL_COMMAND": "put " + SHA}), \
                    self.assertRaises(SystemExit):
                runpy.run_path(str(SOURCE), run_name="__main__")
            self.assertEqual(errors.getvalue().strip(), "Restricted publisher " + message)


if __name__ == "__main__":
    unittest.main()
