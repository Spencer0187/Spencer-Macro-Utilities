from __future__ import annotations

import importlib.util
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("keyd_compat_setup", ROOT / "scripts" / "keyd_compat_setup.py")
assert SPEC is not None and SPEC.loader is not None
SETUP = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SETUP)

ORIGINAL = "[ids]\n*\n\n[main]\na = b\n"


class KeydSetupTests(unittest.TestCase):
    def test_wildcard_and_explicit_ids(self):
        self.assertEqual(SETUP.updated_config(ORIGINAL),
                         ORIGINAL.replace("[ids]\n", "[ids]\n-534d:4301\n-534d:4302\n"))
        text = "[ids]\n534d:4301\n[main]\na = b\n"
        self.assertTrue(SETUP.updated_config(text).startswith("[ids]\n-534d:4301\n-534d:4302\n534d:4301\n"))
        untouched = "[ids]\n1ca2:1604\n[main]\na = b\n"
        self.assertEqual(SETUP.updated_config(untouched), untouched)

    def test_deduplication_and_line_endings(self):
        text = "[ids]\r\n*\r\n-534d:4302\r\n[main]\r\n"
        updated = SETUP.updated_config(text)
        self.assertEqual(updated, "[ids]\r\n-534d:4301\r\n-534d:4302\r\n*\r\n[main]\r\n")
        self.assertEqual(SETUP.updated_config(updated), updated)

    def test_multiple_configs_backups_and_repeat(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            config = root / "default.conf"
            config.write_text(ORIGINAL)
            config.chmod(0o640)
            unrelated = root / "other.conf"
            unrelated.write_text("[ids]\n1ca2:1604\n[main]\na = b\n")
            calls = []
            def run(args, check):
                calls.append(args)
            SETUP.setup(root, run)
            self.assertEqual(config.read_text(), SETUP.updated_config(ORIGINAL))
            self.assertEqual(config.stat().st_mode & 0o777, 0o640)
            self.assertEqual(unrelated.read_text(), "[ids]\n1ca2:1604\n[main]\na = b\n")
            backups = list(root.glob("*.bak"))
            self.assertEqual(len(backups), 1)
            self.assertEqual(backups[0].read_text(), ORIGINAL)
            self.assertEqual(calls[-1], ["keyd", "reload"])
            SETUP.setup(root, run)
            self.assertEqual(list(root.glob("*.bak")), backups)

    def test_validation_and_reload_failure_restore(self):
        for failure in ("check", "reload"):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                config = root / "default.conf"
                config.write_text(ORIGINAL)
                config.chmod(0o640)
                checks = 0
                def run(args, check):
                    nonlocal checks
                    checks += args[1] == "check"
                    if args[1] == failure and check and (failure != "check" or checks == 2):
                        raise subprocess.CalledProcessError(1, args)
                with self.assertRaises(subprocess.CalledProcessError):
                    SETUP.setup(root, run)
                self.assertEqual(config.read_text(), ORIGINAL)
                self.assertEqual(config.stat().st_mode & 0o777, 0o640)

    def test_managed_config_not_replaced(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            config = root / "source"
            config.write_text(ORIGINAL)
            link = root / "managed.conf"
            link.symlink_to(config)
            with self.assertRaises(RuntimeError):
                SETUP.setup(root, lambda *_args, **_kwargs: None)
            self.assertTrue(link.is_symlink())
            self.assertEqual(config.read_text(), ORIGINAL)

    @unittest.skipUnless(shutil.which("keyd"), "requires keyd executable")
    def test_actual_keyd_config_validation_without_daemon_reload(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            config = root / "default.conf"
            config.write_text(ORIGINAL)
            def run(args, check):
                if args[1] == "check":
                    subprocess.run(args, check=check, capture_output=True)
            SETUP.setup(root, run)
            self.assertEqual(config.read_text(), SETUP.updated_config(ORIGINAL))


if __name__ == "__main__":
    unittest.main()
