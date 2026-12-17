"""Layout checks for the Freefall MSI. They do not need WiX.

The cabinet build runs only when stdlib msilib imports (Python 3.11 or 3.12
on Windows). A full brain import runs when this repo's .venv is present.
"""

from __future__ import annotations

import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
import warnings
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


def load_make_msi():
    spec = importlib.util.spec_from_file_location("freefall_make_msi", HERE / "make_msi.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


msi = load_make_msi()


def write_dist(site: Path, name: str, version: str, requires: list[str], files: dict[str, str]) -> None:
    dist_name = f"{name.replace('-', '_')}-{version}.dist-info"
    # Folder spelling does not have to match the Name field; METADATA does.
    dist = site / f"{name}-{version}.dist-info"
    dist.mkdir(parents=True)
    lines = [f"Name: {name}", f"Version: {version}"]
    lines.extend(f"Requires-Dist: {item}" for item in requires)
    lines.extend(["", "body"])
    (dist / "METADATA").write_text("\n".join(lines) + "\n", encoding="utf-8")
    record_paths = [f"{dist.name}/METADATA", f"{dist.name}/RECORD", *files]
    (dist / "RECORD").write_text("".join(f"{path},\n" for path in record_paths), encoding="utf-8")
    for rel, text in files.items():
        target = site / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
    del dist_name


class MarkerTests(unittest.TestCase):
    def test_windows_runtime_markers(self) -> None:
        yes = [
            "",
            'sys_platform == "win32"',
            "sys_platform == 'win32' and python_version < '3.14'",
            "platform_python_implementation != 'PyPy'",
            'implementation_name != "PyPy"',
            "sys_platform != 'emscripten'",
            "python_version > '3.9'",
            "(platform_system == 'Windows')",
        ]
        no = [
            'sys_platform == "darwin"',
            'extra == "dev"',
            "python_version >= '3.14'",
            "python_full_version < '3.11'",
            "python_full_version >= '3.15'",
            "(sys_platform != 'win32' and (sys_platform != 'cygwin' and "
            "platform_python_implementation != 'PyPy')) and extra == 'standard'",
        ]
        for marker in yes:
            self.assertTrue(msi.marker_applies(marker, python_full_version="3.12.10"), marker)
        for marker in no:
            self.assertFalse(msi.marker_applies(marker, python_full_version="3.12.10"), marker)

    def test_extra_requested_by_parent(self) -> None:
        marker = 'extra == "crypto"'
        self.assertFalse(msi.requirement_selected(marker, set()))
        self.assertTrue(msi.requirement_selected(marker, {"crypto"}))

    def test_requirement_names(self) -> None:
        self.assertEqual(msi.parse_requirement("httpcore==1.*"), ("httpcore", set(), None))
        name, extras, marker = msi.parse_requirement("pyjwt[crypto]>=2.10.1")
        self.assertEqual((name, extras, marker), ("pyjwt", {"crypto"}, None))
        name, extras, marker = msi.parse_requirement("pywin32>=310; sys_platform == 'win32' and python_version < '3.14'")
        self.assertEqual(name, "pywin32")
        self.assertEqual(extras, set())
        self.assertIn("win32", marker or "")


class LayoutTests(unittest.TestCase):
    def test_default_dir_keeps_the_long_name(self) -> None:
        used: set[str] = set()
        self.assertEqual(msi.default_dir("freefall", used), "FREEFALL|freefall")
        long = "annotated_types-0.8.0.dist-info"
        value = msi.default_dir(long, used)
        self.assertTrue(value.endswith("|" + long), value)
        self.assertLessEqual(len(value.split("|", 1)[0].split(".", 1)[0]), 8)

    def _site(self, root: Path) -> Path:
        site = root / "site"
        site.mkdir()
        write_dist(
            site,
            "freefall",
            "0.1.0",
            [
                "plain==1",
                'maconly==1; sys_platform == "darwin"',
                'tool==1; extra == "dev"',
                "win==1; sys_platform == 'win32'",
                "pyjwt[crypto]==2",
            ],
            {"__editable__.freefall-0.1.0.pth": "D:/not/portable\n"},
        )
        write_dist(site, "plain", "1", ["nested==1"], {"plain/__init__.py": "x = 1\n", "plain/note.txt": "kept\n"})
        write_dist(site, "nested", "1", [], {"nested/__init__.py": ""})
        write_dist(site, "win", "1", [], {"win/__init__.py": ""})
        write_dist(site, "maconly", "1", [], {"maconly/__init__.py": ""})
        write_dist(site, "tool", "1", [], {"tool/__init__.py": ""})
        write_dist(site, "pyjwt", "2", ['cryptography==1; extra == "crypto"'], {"jwt/__init__.py": ""})
        write_dist(site, "cryptography", "1", [], {"cryptography/__init__.py": ""})
        # A RECORD path that would escape the install tree if it were trusted.
        record = site / "plain-1.dist-info" / "RECORD"
        record.write_text(
            record.read_text(encoding="utf-8") + "../secret.txt,\nplain/__pycache__/x.pyc,\n",
            encoding="utf-8",
        )
        (root / "secret.txt").write_text("nope", encoding="utf-8")
        return site

    def test_closure_skips_other_platforms_and_dev_extras(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            site = self._site(Path(tmp))
            names = msi.dependency_closure(site)
        self.assertEqual(names, {"plain", "nested", "win", "pyjwt", "cryptography"})

    def test_assemble_copies_source_and_runtime_deps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            site = self._site(root)
            package = root / "src" / "freefall"
            package.mkdir(parents=True)
            (package / "__init__.py").write_text('__version__ = "0.1.0"\n', encoding="utf-8")
            (package / "shipped_marker.py").write_text("marker = True\n", encoding="utf-8")
            cache = package / "__pycache__"
            cache.mkdir()
            (cache / "x.pyc").write_bytes(b"nope")
            dest = root / "brain"
            msi.assemble_brain(dest, package_dir=package, site_packages=site)
            files = set(msi.relative_files(dest))
            self.assertIn("freefall/__init__.py", files)
            self.assertIn("freefall/shipped_marker.py", files)
            self.assertIn("plain/note.txt", files)
            self.assertIn("win/__init__.py", files)
            self.assertIn("cryptography/__init__.py", files)
            self.assertNotIn("maconly/__init__.py", files)
            self.assertNotIn("tool/__init__.py", files)
            self.assertFalse(any(path.endswith(".pyc") or path.endswith(".pth") for path in files))
            self.assertFalse((root / "brain" / "secret.txt").exists())
            self.assertEqual((root / "secret.txt").read_text(encoding="utf-8"), "nope")

    def test_wheel_overrides_copied_source(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            package = root / "freefall"
            package.mkdir()
            (package / "__init__.py").write_text("source = True\n", encoding="utf-8")
            wheel = root / "freefall-0.1.0-py3-none-any.whl"
            with zipfile.ZipFile(wheel, "w") as archive:
                archive.writestr("freefall/__init__.py", "source = False\n")
                archive.writestr("wheeldep/__init__.py", "x = 1\n")
                archive.writestr("../escape.py", "nope\n")
            dest = root / "brain"
            msi.assemble_brain(dest, package_dir=package, wheels=[wheel])
            text = (dest / "freefall" / "__init__.py").read_text(encoding="utf-8")
            self.assertEqual(text, "source = False\n")
            self.assertTrue((dest / "wheeldep" / "__init__.py").is_file())
            self.assertFalse((root / "escape.py").exists())
            self.assertFalse((dest / "escape.py").exists())

    def test_payload_is_copied_whole(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            payload = root / "payload"
            (payload / "freefall").mkdir(parents=True)
            (payload / "freefall" / "__init__.py").write_text("payload = True\n", encoding="utf-8")
            (payload / "only_payload.txt").write_text("yes\n", encoding="utf-8")
            site = root / "site"
            site.mkdir()
            write_dist(site, "plain", "1", [], {"plain/__init__.py": ""})
            dest = root / "brain"
            msi.assemble_brain(dest, payload=payload, site_packages=site, package_dir=root / "unused")
            files = set(msi.relative_files(dest))
            self.assertIn("only_payload.txt", files)
            self.assertNotIn("plain/__init__.py", files)
            self.assertIn("payload = True", (dest / "freefall" / "__init__.py").read_text(encoding="utf-8"))

    def test_stage_prefers_embedded_python_and_bundled_launcher(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            brain = root / "brain"
            (brain / "freefall").mkdir(parents=True)
            (brain / "freefall" / "__init__.py").write_text("", encoding="utf-8")
            (brain / "freefall" / "shipped_marker.py").write_text("", encoding="utf-8")
            exe = root / "client.exe"
            exe.write_bytes(b"MZ")
            embed = root / "embed"
            embed.mkdir()
            (embed / "python.exe").write_bytes(b"py")
            (embed / "python312.zip").write_bytes(b"zip")
            (embed / "python312._pth").write_text("python312.zip\n.\n#import site\n", encoding="utf-8")
            (embed / "python312.pdb").write_bytes(b"skip")
            stage = root / "stage"
            files = msi.stage_layout(stage, exe, brain, embedded_python=embed, python_version="3.12")
            cmd = (stage / "freefall-brain.cmd").read_text(encoding="utf-8")
            self.assertNotIn("where freefall", cmd)
            self.assertNotIn("-m freefall", cmd)
            self.assertIn("py -3.12", cmd)
            self.assertIn(r"%HERE%python\python.exe", cmd)
            self.assertIn("freefall-brain.py", cmd)
            self.assertIn("PYTHONNOUSERSITE", cmd)
            pth = (stage / "python" / "python312._pth").read_text(encoding="utf-8")
            self.assertIn("../brain", pth)
            self.assertIn("python312.zip", pth)
            self.assertFalse((stage / "python" / "python312.pdb").exists())
            self.assertIn("freefall-windows.exe", files)
            self.assertIn("brain/freefall/shipped_marker.py", files)
            self.assertIn("python/python.exe", files)
            source_cmd = (HERE / "freefall-brain.cmd").read_text(encoding="utf-8")
            self.assertNotIn("where freefall", source_cmd)
            self.assertNotIn("-m freefall", source_cmd)

    def test_full_python_install_is_not_treated_as_embeddable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            embed = root / "embed"
            embed.mkdir()
            (embed / "python.exe").write_bytes(b"py")
            with self.assertRaises(msi.BuildError):
                msi.copy_embedded_python(embed, root / "out")


    def _write_embed_zip(self, path: Path, *, exe: bytes | Path | None = None) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(path, "w") as archive:
            if isinstance(exe, Path):
                archive.write(exe, "python.exe")
            else:
                archive.writestr("python.exe", b"MZ" if exe is None else exe)
            archive.writestr("python312.zip", b"stdlib")
            archive.writestr("python312._pth", "python312.zip\n.\n#import site\n")

    def test_embeddable_zip_selection(self) -> None:
        self.assertEqual(msi.embed_zip_rank(Path("python-3.12.10-embed-amd64.zip")), (3, 12, 10))
        self.assertEqual(msi.embed_zip_rank(Path("python-3.12-embed-amd64.zip")), (3, 12, -1))
        self.assertIsNone(msi.embed_zip_rank(Path("python-3.13.1-embed-amd64.zip")))
        self.assertIsNone(msi.embed_zip_rank(Path("python-3.12.10-embed-win32.zip")))
        self.assertIsNone(msi.embed_zip_rank(Path("python-3.11.9-embed-amd64.zip")))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            first = root / "repo"
            second = root / "downloads"
            first.mkdir()
            second.mkdir()
            (first / "python-3.12.9-embed-amd64.zip").write_bytes(b"not a zip")
            chosen = first / "python-3.12.5-embed-amd64.zip"
            self._write_embed_zip(chosen)
            self._write_embed_zip(first / "python-3.12.4-embed-amd64.zip")
            only_exe = first / "python-3.12.6-embed-amd64.zip"
            with zipfile.ZipFile(only_exe, "w") as archive:
                archive.writestr("python.exe", b"MZ")
            nested = first / "python-3.12.8-embed-amd64.zip"
            with zipfile.ZipFile(nested, "w") as archive:
                archive.writestr("dist/python.exe", b"MZ")
                archive.writestr("dist/python312.zip", b"stdlib")
            self._write_embed_zip(second / "python-3.12.10-embed-amd64.zip")
            found = msi.find_local_embeddable_zip([first, second])
            self.assertIsNotNone(found)
            assert found is not None
            self.assertEqual(found.resolve(), chosen.resolve())
            self.assertFalse(msi.embeddable_zip_ok(nested))
            self.assertFalse(msi.embeddable_zip_ok(only_exe))
            self.assertFalse(msi.embeddable_zip_ok(first / "python-3.12.9-embed-amd64.zip"))

    def test_official_embeddable_zip_downloads_once(self) -> None:
        payload = io.BytesIO()
        with zipfile.ZipFile(payload, "w") as archive:
            archive.writestr("python.exe", b"MZ")
            archive.writestr("python312.zip", b"stdlib")
            archive.writestr("python312._pth", "python312.zip\n.\n")
        body = payload.getvalue()
        calls = {"n": 0}

        def urlopen(request, timeout=0):
            calls["n"] += 1
            self.assertEqual(
                request.full_url,
                "https://www.python.org/ftp/python/3.12.10/python-3.12.10-embed-amd64.zip",
            )
            self.assertIn("python.org", request.full_url)
            return io.BytesIO(body)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cache = root / "cache"
            first = msi.download_embeddable_zip(cache, urlopen=urlopen)
            second = msi.download_embeddable_zip(cache, urlopen=urlopen)
            self.assertEqual(calls["n"], 1)
            self.assertEqual(first, second)
            self.assertEqual(first.name, "python-3.12.10-embed-amd64.zip")
            self.assertTrue(msi.embeddable_zip_ok(first))
            self.assertEqual(msi.EMBED_PYTHON_FULL, "3.12.10")

            def bad_open(request, timeout=0):
                buf = io.BytesIO()
                with zipfile.ZipFile(buf, "w") as archive:
                    archive.writestr("readme.txt", "nope\n")
                return io.BytesIO(buf.getvalue())

            bad_cache = root / "bad"
            with self.assertRaises(msi.BuildError):
                msi.download_embeddable_zip(bad_cache, urlopen=bad_open)
            self.assertFalse(list(bad_cache.glob("*.zip")))
            self.assertFalse(list(bad_cache.glob("*.partial")))

            embed_dir = root / "given"
            embed_dir.mkdir()
            (embed_dir / "python.exe").write_bytes(b"MZ")

            def boom(request, timeout=0):
                raise AssertionError("downloaded")

            resolved, origin = msi.resolve_embedded_python(
                root / "work",
                explicit=str(embed_dir),
                urlopen=boom,
                search_dirs=[],
            )
            self.assertEqual(resolved.resolve(), embed_dir.resolve())
            self.assertEqual(origin.resolve(), embed_dir.resolve())
            folder = root / "local"
            folder.mkdir()
            zip_path = folder / "python-3.12.2-embed-amd64.zip"
            self._write_embed_zip(zip_path)
            resolved, origin = msi.resolve_embedded_python(
                root / "work2",
                search_dirs=[folder],
                download=True,
                urlopen=boom,
                bundled_dir=root / "missing-python",
            )
            self.assertEqual(origin.resolve(), zip_path.resolve())
            self.assertTrue((resolved / "python.exe").is_file())
            self.assertTrue(any(resolved.glob("python3*.zip")))

    def _corrupt_deflated_embed_zip(self) -> bytes:
        payload = io.BytesIO()
        with zipfile.ZipFile(payload, "w", compression=zipfile.ZIP_DEFLATED) as archive:
            archive.writestr("python.exe", b"MZ" + b"A" * 5000)
            archive.writestr("python312.zip", b"stdlib" * 200)
        raw = bytearray(payload.getvalue())
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            info = archive.getinfo("python.exe")
            data_off = info.header_offset + 30 + len(info.filename) + len(info.extra)
        raw[data_off + 2] ^= 0xFF
        return bytes(raw)

    def test_damaged_embed_zip_is_not_reused(self) -> None:
        damaged = self._corrupt_deflated_embed_zip()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bad_dir = root / "bad"
            good_dir = root / "good"
            bad_dir.mkdir()
            good_dir.mkdir()
            bad_zip = bad_dir / "python-3.12.10-embed-amd64.zip"
            bad_zip.write_bytes(damaged)
            self.assertFalse(msi.embeddable_zip_ok(bad_zip))
            self.assertFalse(msi._embeddable_zip_contents_ok(bad_zip))
            good_zip = good_dir / "python-3.12.2-embed-amd64.zip"
            self._write_embed_zip(good_zip)
            found = msi.find_local_embeddable_zip([bad_dir, good_dir])
            self.assertIsNotNone(found)
            assert found is not None
            self.assertEqual(found.resolve(), good_zip.resolve())

            cache = root / "cache"
            (cache / "python-3.12.10-embed-amd64.zip").parent.mkdir()
            (cache / "python-3.12.10-embed-amd64.zip").write_bytes(damaged)
            body = io.BytesIO()
            with zipfile.ZipFile(body, "w") as archive:
                archive.writestr("python.exe", b"MZ")
                archive.writestr("python312.zip", b"stdlib")
            replacement = body.getvalue()
            calls = {"n": 0}

            def urlopen(request, timeout=0):
                calls["n"] += 1
                return io.BytesIO(replacement)

            saved = msi.download_embeddable_zip(cache, urlopen=urlopen)
            self.assertEqual(calls["n"], 1)
            self.assertTrue(msi.embeddable_zip_ok(saved))
            self.assertNotEqual(saved.read_bytes(), damaged)

    def test_download_rejects_unexpected_redirect(self) -> None:
        payload = io.BytesIO()
        with zipfile.ZipFile(payload, "w") as archive:
            archive.writestr("python.exe", b"MZ-evil")
            archive.writestr("python312.zip", b"stdlib")
        body = payload.getvalue()
        seen: list[str] = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                return

            def do_GET(self):
                seen.append(self.path)
                if self.path.startswith("/redir"):
                    self.send_response(302)
                    target = f"http://127.0.0.1:{self.server.server_address[1]}/evil.zip"
                    self.send_header("Location", target)
                    self.end_headers()
                    return
                if self.path.startswith("/ok"):
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_response(404)
                self.end_headers()

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        original = msi.embeddable_zip_url
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                msi.embeddable_zip_url = lambda version=None: f"http://127.0.0.1:{port}/redir"
                redirect_cache = root / "redirected"
                with self.assertRaises(msi.BuildError) as caught:
                    msi.download_embeddable_zip(redirect_cache)
                self.assertIn("unexpected redirect", str(caught.exception))
                self.assertIn("/evil.zip", str(caught.exception))
                self.assertFalse(list(redirect_cache.glob("*.zip")))
                self.assertFalse(list(redirect_cache.glob("*.partial")))
                self.assertTrue(any(path.startswith("/redir") for path in seen))
                self.assertFalse(any(path.startswith("/evil") for path in seen))

                msi.embeddable_zip_url = lambda version=None: f"http://127.0.0.1:{port}/ok"
                direct = msi.download_embeddable_zip(root / "direct")
                self.assertTrue(msi.embeddable_zip_ok(direct))
                self.assertEqual(direct.read_bytes(), body)
        finally:
            msi.embeddable_zip_url = original
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

    def test_launcher_imports_brain_ahead_of_pythonpath(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            stage = root / "Freefall"
            (stage / "brain" / "freefall").mkdir(parents=True)
            (stage / "brain" / "freefall" / "__init__.py").write_text('MARKER = "brain"\n', encoding="utf-8")
            other = root / "other"
            (other / "freefall").mkdir(parents=True)
            (other / "freefall" / "__init__.py").write_text('MARKER = "other"\n', encoding="utf-8")
            shutil.copyfile(HERE / "freefall-brain.py", stage / "freefall-brain.py")
            script = (
                "import importlib.util\n"
                "import sys\n"
                "spec = importlib.util.spec_from_file_location('freefall_launcher', sys.argv[1])\n"
                "mod = importlib.util.module_from_spec(spec)\n"
                "spec.loader.exec_module(mod)\n"
                "mod.use_bundled_brain()\n"
                "import freefall\n"
                "print(freefall.MARKER)\n"
                "print(freefall.__file__)\n"
            )
            env = os.environ.copy()
            env["PYTHONPATH"] = str(other)
            env["PYTHONNOUSERSITE"] = "1"
            proc = subprocess.run(
                [sys.executable, "-c", script, str(stage / "freefall-brain.py")],
                cwd=other,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            marker, location = proc.stdout.splitlines()[:2]
            self.assertEqual(marker, "brain")
            self.assertIn(os.path.normcase(str(stage / "brain")), os.path.normcase(location))

    def test_staged_embeddable_python_is_selected_instead_of_py(self) -> None:
        venv_python = Path(sys.executable)
        cfg = venv_python.resolve().parents[1] / "pyvenv.cfg"
        self.assertTrue(cfg.is_file(), "relocating the venv interpreter needs pyvenv.cfg")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            downloads = root / "Downloads"
            downloads.mkdir()
            zip_path = downloads / "python-3.12.10-embed-amd64.zip"
            with zipfile.ZipFile(zip_path, "w") as archive:
                archive.write(venv_python, "python.exe")
                archive.write(cfg, "pyvenv.cfg")
                archive.writestr("python312.zip", b"stdlib")
                archive.writestr("python312._pth", "python312.zip\n.\n#import site\n")
            embedded, origin = msi.resolve_embedded_python(
                root / "work",
                search_dirs=[downloads],
                download=False,
                bundled_dir=root / "no-bundled-python",
            )
            self.assertEqual(origin.resolve(), zip_path.resolve())
            brain = root / "brain"
            (brain / "freefall").mkdir(parents=True)
            (brain / "freefall" / "__init__.py").write_text('MARKER = "brain"\n', encoding="utf-8")
            exe = root / "client.exe"
            exe.write_bytes(b"MZ")
            stage = root / "stage"
            files = msi.stage_layout(stage, exe, brain, embedded_python=embedded, python_version="3.12")
            self.assertIn("python/python.exe", files)
            self.assertTrue(any(name.startswith("python/python3") and name.endswith(".zip") for name in files))
            self.assertFalse(any("__pycache__" in name or name.endswith(".pyc") for name in files))
            pth = (stage / "python" / "python312._pth").read_text(encoding="utf-8")
            self.assertIn("../brain", pth)
            self.assertIn("python312.zip", pth)
            other = root / "other"
            (other / "freefall").mkdir(parents=True)
            (other / "freefall" / "__init__.py").write_text('MARKER = "other"\n', encoding="utf-8")
            script = (
                "import importlib.util\n"
                "import sys\n"
                "spec = importlib.util.spec_from_file_location('freefall_launcher', sys.argv[1])\n"
                "mod = importlib.util.module_from_spec(spec)\n"
                "spec.loader.exec_module(mod)\n"
                "mod.use_bundled_brain()\n"
                "import freefall\n"
                "print(freefall.MARKER)\n"
                "print(freefall.__file__)\n"
            )
            env = os.environ.copy()
            env["PYTHONPATH"] = str(other)
            env["PYTHONNOUSERSITE"] = "1"
            imported = subprocess.run(
                [str(stage / "python" / "python.exe"), "-c", script, str(stage / "freefall-brain.py")],
                cwd=other,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(imported.returncode, 0, imported.stderr)
            marker, location = imported.stdout.splitlines()[:2]
            self.assertEqual(marker, "brain")
            self.assertIn(os.path.normcase(str(stage / "brain")), os.path.normcase(location))
            trap = root / "trap"
            trap.mkdir()
            trap_note = root / "used-py.txt"
            (trap / "py.cmd").write_text(
                "@echo off\r\necho USED_PY 1>&2\r\necho USED_PY>\"%FREEFALL_PY_TRAP%\"\r\nexit /b 9\r\n",
                encoding="ascii",
            )
            chosen = root / "chosen.txt"
            probe = (
                "import os\n"
                "import pathlib\n"
                "import sys\n"
                "pathlib.Path(sys.argv[1]).write_text(\n"
                "    sys.executable + \"\\n\" + os.environ.get(\"PYTHONPATH\", \"\"),\n"
                "    encoding=\"utf-8\",\n"
                ")\n"
            )
            (stage / "freefall-brain.py").write_text(probe, encoding="utf-8")
            env["PATH"] = str(trap) + os.pathsep + env.get("PATH", "")
            env["FREEFALL_PY_TRAP"] = str(trap_note)
            proc = subprocess.run(
                ["cmd.exe", "/d", "/c", str(stage / "freefall-brain.cmd"), str(chosen)],
                cwd=stage,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertNotIn("USED_PY", proc.stderr)
            self.assertFalse(trap_note.exists())
            exe_line, path_line = chosen.read_text(encoding="utf-8").splitlines()[:2]
            self.assertEqual(Path(exe_line).resolve(), (stage / "python" / "python.exe").resolve())
            parts = [part for part in path_line.split(";") if part]
            self.assertEqual(os.path.normcase(parts[0]), os.path.normcase(str(stage / "brain")))
            self.assertIn(os.path.normcase(str(other)), [os.path.normcase(part) for part in parts])
            cmd = (stage / "freefall-brain.cmd").read_text(encoding="utf-8")
            self.assertIn("py -3.12", cmd)
            self.assertIn(r"%HERE%python\python.exe", cmd)

    def test_build_installer_stages_resolved_python(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            payload = root / "payload"
            (payload / "freefall").mkdir(parents=True)
            (payload / "freefall" / "__init__.py").write_text("", encoding="utf-8")
            exe = root / "client.exe"
            exe.write_bytes(b"MZ")
            embed = root / "embed"
            embed.mkdir()
            (embed / "python.exe").write_bytes(b"MZ")
            (embed / "python312.zip").write_bytes(b"zip")
            (embed / "python312._pth").write_text("python312.zip\n.\n", encoding="utf-8")
            calls: dict = {}

            def fake_resolve(work_dir, **kwargs):
                calls["kwargs"] = kwargs
                calls["work"] = work_dir
                return embed, embed

            def fake_build(stage, output):
                calls["files"] = set(msi.relative_files(stage))
                calls["cmd"] = (stage / "freefall-brain.cmd").read_text(encoding="utf-8")
                calls["exe"] = (stage / "python" / "python.exe").is_file()
                calls["zips"] = [path.name for path in (stage / "python").glob("python3*.zip")]
                return output

            orig_resolve = msi.resolve_embedded_python
            orig_build = msi.build_msi
            msi.resolve_embedded_python = fake_resolve
            msi.build_msi = fake_build
            try:
                msi.build_installer(exe, root / "Freefall.msi", brain=str(payload), smoke=False)
            finally:
                msi.resolve_embedded_python = orig_resolve
                msi.build_msi = orig_build
            self.assertIsNone(calls["kwargs"]["explicit"])
            self.assertEqual(calls["kwargs"]["python_version"], "3.12")
            self.assertTrue(calls["exe"])
            self.assertTrue(calls["zips"])
            self.assertIn("python/python.exe", calls["files"])
            self.assertTrue(
                any(name.startswith("python/python3") and name.endswith(".zip") for name in calls["files"])
            )
            self.assertIn("freefall-brain.cmd", calls["files"])
            self.assertIn("%HERE%brain", calls["cmd"])
            self.assertLess(calls["cmd"].index("python.exe"), calls["cmd"].index("py -3.12"))


class MsiTests(unittest.TestCase):
    def test_msi_lists_every_staged_file(self) -> None:
        warnings.filterwarnings("ignore", message="'msilib' is deprecated.*")
        try:
            import msilib  # noqa: F401
        except ImportError:
            self.skipTest("msilib is not installed")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            brain = root / "brain"
            (brain / "freefall").mkdir(parents=True)
            (brain / "freefall" / "__init__.py").write_text("", encoding="utf-8")
            (brain / "freefall" / "shipped_marker.py").write_text("marker = True\n", encoding="utf-8")
            exe = root / "client.exe"
            exe.write_bytes(b"MZ")
            stage = root / "stage"
            staged = msi.stage_layout(stage, exe, brain)
            output = root / "Freefall.msi"
            msi.build_msi(stage, output)
            rows = msi.msi_rows(output, "SELECT FileName FROM File")
            names = sorted(row[0].split("|")[-1] for row in rows)
            self.assertEqual(names, sorted(Path(path).name for path in staged))
            dirs = [row[0] for row in msi.msi_rows(output, "SELECT DefaultDir FROM Directory")]
            self.assertTrue(any(item == "brain" or item.endswith("|brain") for item in dirs), dirs)
            env = msi.msi_rows(output, "SELECT Name, Value, Component_ FROM Environment")
            self.assertEqual(env, [("Path", "[Freefall];[~]", "Client")])
            shortcuts = sorted(
                msi.msi_rows(
                    output,
                    "SELECT Shortcut, Directory_, Name, Component_, Target, Icon_, WkDir FROM Shortcut",
                )
            )
            icon = "FreefallIcon" if (ROOT / "freefall.ico").is_file() else None
            link = "FREEFA~1.LNK|Freefall.lnk"
            target = "[#freefall_windows.exe]"
            self.assertEqual(
                shortcuts,
                [
                    ("Desktop", "DesktopFolder", link, "Client", target, icon, "Freefall"),
                    ("StartMenu", "ProgramMenuFolder", link, "Client", target, icon, "Freefall"),
                ],
            )


class RealBrainTests(unittest.TestCase):
    def test_repo_venv_markers_and_import(self) -> None:
        site = ROOT / ".venv" / "Lib" / "site-packages"
        package = ROOT / "src" / "freefall" / "__init__.py"
        if not site.is_dir() or not package.is_file():
            self.skipTest("repo .venv or src/freefall is not present")
        short, full = msi.venv_python_version(site)
        dists = msi.index_dists(site)
        for info in dists.values():
            for line in info["reqs"]:
                _name, _extras, marker = msi.parse_requirement(line)
                if marker:
                    msi.marker_applies(marker, python_version=short, python_full_version=full)
        names = msi.dependency_closure(site, project_root=ROOT, python_version=short, python_full_version=full)
        self.assertIn("pywin32", names)
        self.assertIn("websockets", names)
        self.assertIn("pillow", names)
        self.assertNotIn("pytest", names)
        self.assertNotIn("pygments", names)
        self.assertNotIn("pyobjc-core", names)
        self.assertNotIn("sounddevice", names)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dest = root / "brain"
            msi.assemble_brain(
                dest,
                package_dir=ROOT / "src" / "freefall",
                site_packages=site,
                project_root=ROOT,
                python_version=short,
                python_full_version=full,
            )
            exe = root / "client.exe"
            exe.write_bytes(b"MZ")
            stage = root / "stage"
            msi.stage_layout(stage, exe, dest, python_version=short)
            launcher = shutil.which("py")
            if not launcher:
                self.skipTest("py launcher is not on PATH")
            probe = subprocess.run(
                [launcher, f"-{short}", "-c", "import sys; print(sys.executable)"],
                check=False,
                capture_output=True,
                text=True,
            )
            if probe.returncode != 0:
                self.skipTest(f"Python {short} is not installed")
            msi.smoke_brain(stage, probe.stdout.strip())


if __name__ == "__main__":
    unittest.main()
