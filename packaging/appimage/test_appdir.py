"""AppDir layout checks. They do not import freefall or run appimagetool.

A fake binary is staged, then the AppDir is checked for usr/bin, the desktop
entry, AppRun, and an icon.
"""

from __future__ import annotations

import importlib.util
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def load_stager():
    spec = importlib.util.spec_from_file_location("freefall_stage_appdir", HERE / "stage_appdir.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


stage = load_stager()


class LayoutTests(unittest.TestCase):
    def test_unix_newlines(self) -> None:
        self.assertEqual(stage.unix_bytes(b"#!/bin/sh\r\nexec x \"$@\"\r"), b"#!/bin/sh\nexec x \"$@\"\n")

    def test_cli_stages_fake_binary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "not-the-final-name.bin"
            payload = b"\x7fELF-fake-freefall-linux"
            binary.write_bytes(payload)
            dest = root / "AppDir"
            result = subprocess.run(
                [sys.executable, str(HERE / "stage_appdir.py"), str(binary), "-o", str(dest)],
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            files = set(stage.relative_files(dest))
            self.assertEqual(
                files,
                {
                    ".DirIcon",
                    "AppRun",
                    "freefall-linux.desktop",
                    "freefall-linux.svg",
                    "usr/bin/freefall-linux",
                },
            )
            self.assertEqual((dest / "usr" / "bin" / "freefall-linux").read_bytes(), payload)
            self.assertEqual(binary.read_bytes(), payload)
            apprun = (dest / "AppRun").read_bytes()
            self.assertNotIn(b"\r", apprun)
            self.assertEqual(apprun, stage.unix_bytes((HERE / "AppRun").read_bytes()))
            text = apprun.decode("utf-8")
            self.assertTrue(text.startswith("#!/bin/sh\n"))
            self.assertIn('exec "$HERE/usr/bin/freefall-linux" "$@"', text)
            desktop = (dest / "freefall-linux.desktop").read_bytes()
            self.assertNotIn(b"\r", desktop)
            desktop_text = desktop.decode("utf-8")
            self.assertIn("Type=Application\n", desktop_text)
            self.assertIn("Name=Freefall\n", desktop_text)
            self.assertIn("Exec=freefall-linux\n", desktop_text)
            self.assertIn("Icon=freefall-linux\n", desktop_text)
            self.assertIn("Terminal=true\n", desktop_text)
            self.assertEqual(list(dest.rglob("*.desktop")), [dest / "freefall-linux.desktop"])
            self.assertNotIn("Freefall icon placeholder", (dest / "freefall-linux.svg").read_text(encoding="utf-8"))
            self.assertEqual(stage.find_icon(ROOT), ROOT / "favicon.svg")
            self.assertEqual((dest / "freefall-linux.svg").read_bytes(), (ROOT / "favicon.svg").read_bytes())
            dir_icon = (dest / ".DirIcon").read_bytes()
            self.assertTrue(dir_icon.startswith(b"\x89PNG\r\n\x1a\n"))
            self.assertEqual(dir_icon[12:16], b"IHDR")
            self.assertEqual(struct.unpack(">II", dir_icon[16:24]), (128, 128))
            self.assertIn("usr/bin/freefall-linux", result.stdout)
            self.assertIn("This stages an AppDir only. It does not build an AppImage.", result.stdout)
            self.assertIn("ARCH=x86_64 appimagetool", result.stdout)
            self.assertIn("Freefall-x86_64.AppImage", result.stdout)
            self.assertEqual(list(dest.rglob("*.AppImage")), [])
            if sys.platform != "win32":
                self.assertTrue((dest / "AppRun").stat().st_mode & 0o111)
                self.assertTrue((dest / "usr" / "bin" / "freefall-linux").stat().st_mode & 0o111)

    def test_repo_favicon_is_used_when_present(self) -> None:
        favicon = ROOT / "favicon.svg"
        pages = ROOT / "docs" / "favicon.svg"
        self.assertTrue(favicon.is_file(), "favicon.svg at the repo root is the icon this stager copies")
        self.assertEqual(pages.read_bytes(), favicon.read_bytes())
        self.assertEqual(stage.find_icon(ROOT), favicon)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "freefall-linux"
            binary.write_bytes(b"bin")
            dest = root / "AppDir"
            stage.stage_appdir(binary, dest)
            self.assertEqual((dest / "freefall-linux.svg").read_bytes(), favicon.read_bytes())

    def test_placeholder_when_repo_has_no_icon(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            empty = root / "empty-repo"
            empty.mkdir()
            binary = root / "freefall-linux"
            binary.write_bytes(b"bin")
            dest = root / "AppDir"
            files = stage.stage_appdir(binary, dest, repo=empty)
            text = (dest / "freefall-linux.svg").read_text(encoding="utf-8")
            self.assertIn("Freefall icon placeholder", text)
            self.assertIn("freefall-linux.svg", files)
            self.assertIn(".DirIcon", files)
            self.assertTrue((dest / ".DirIcon").read_bytes().startswith(b"\x89PNG\r\n\x1a\n"))

    def test_png_icon_is_copied_and_replaces_a_previous_svg(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "freefall-linux"
            binary.write_bytes(b"bin")
            dest = root / "AppDir"
            stage.stage_appdir(binary, dest, repo=root)
            png = root / "mark.png"
            png.write_bytes(b"\x89PNG-fake")
            stage.stage_appdir(binary, dest, icon=png)
            self.assertEqual((dest / "freefall-linux.png").read_bytes(), b"\x89PNG-fake")
            self.assertEqual((dest / ".DirIcon").read_bytes(), b"\x89PNG-fake")
            self.assertFalse((dest / "freefall-linux.svg").exists())

    def test_icon_already_inside_appdir_is_kept(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "freefall-linux"
            binary.write_bytes(b"bin")
            dest = root / "AppDir"
            stage.stage_appdir(binary, dest, repo=root)
            svg = dest / "freefall-linux.svg"
            original = svg.read_bytes()
            stage.stage_appdir(binary, dest, icon=svg)
            self.assertEqual(svg.read_bytes(), original)
            self.assertIn("Freefall icon placeholder", original.decode("utf-8"))
            self.assertTrue((dest / ".DirIcon").read_bytes().startswith(b"\x89PNG\r\n\x1a\n"))
            png = dest / "freefall-linux.png"
            png.write_bytes(b"\x89PNG-kept")
            stage.stage_appdir(binary, dest, icon=png)
            self.assertEqual(png.read_bytes(), b"\x89PNG-kept")
            self.assertEqual((dest / ".DirIcon").read_bytes(), b"\x89PNG-kept")
            self.assertFalse(svg.exists())

    def test_missing_binary_and_bad_icon_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dest = root / "AppDir"
            with self.assertRaises(stage.StageError):
                stage.stage_appdir(root / "missing", dest)
            self.assertFalse(dest.exists())
            binary = root / "freefall-linux"
            binary.write_bytes(b"bin")
            bad = root / "mark.jpg"
            bad.write_bytes(b"nope")
            with self.assertRaises(stage.StageError):
                stage.stage_appdir(binary, dest, icon=bad)
            self.assertFalse(dest.exists())
            result = subprocess.run(
                [sys.executable, str(HERE / "stage_appdir.py"), str(root / "missing"), "-o", str(dest)],
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("missing", result.stderr)
            self.assertFalse(dest.exists())
            self.assertEqual(list(root.rglob("*.AppImage")), [])


if __name__ == "__main__":
    unittest.main()
