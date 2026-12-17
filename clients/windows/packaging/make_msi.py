"""Build an MSI that installs freefall-windows and the brain.

The brain is an import root under the install folder, so starting Freefall
does not need a ``freefall`` command or an already installed freefall package.
The client and ``freefall-brain`` are prepended to the user PATH.
``freefall-brain`` runs the copy inside this install. The installer also
creates a Freefall shortcut on the Start menu and on the desktop, aimed at
``freefall-windows.exe``.

Installed under the per-user Local AppData folder (``Freefall\\``):

    freefall-windows.exe
    freefall-brain.cmd
    freefall-brain.py
    brain\\                 freefall and the pinned runtime dependencies
    python\\                embeddable CPython 3.12 (python.exe)

Payload, in this order:

* ``--brain DIR`` or ``packaging/payload`` when that directory contains
  ``freefall/__init__.py`` (a vendored import root, used as-is).
* otherwise ``src/freefall``, plus runtime distributions copied out of
  ``.venv`` (or ``--site-packages``), plus wheels from ``--wheel`` or
  ``packaging/wheels``. Wheels are extracted on top of that tree.
* An embeddable CPython 3.12, staged as ``python/``. ``freefall-brain`` runs
  that interpreter. ``--python DIR`` or ``packaging/python`` is used when it
  already contains ``python.exe`` beside ``python3xx.zip``. Otherwise a
  ``python-3.12*-embed-amd64.zip`` under the repo or the user profile is
  extracted. If none is there, the official Windows amd64 embeddable zip for
  CPython 3.12.10 is downloaded from python.org once.

Requires Python 3.11 or 3.12 on Windows for msilib. Staging the file list
does not need a cabinet.

    python clients/windows/packaging/make_msi.py path\\to\\freefall-windows.exe
"""

from __future__ import annotations

import argparse
import csv
import gc
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import urllib.request
import zipfile
import zlib
from pathlib import Path

PRODUCT_CODE = "{A7E0B6C2-5F41-4C0E-9B3A-6D8E1F2A4C70}"
PRODUCT_VERSION = "0.1.0"
# Stable so an upgrade replaces the same shortcut component.
SHORTCUT_COMPONENT = "{8F3C2A61-4B90-4D17-9E55-1C6A0B7D2E48}"
# Extension modules in the repo's Windows venv are CPython 3.12.
DEFAULT_PYTHON = "3.12"
# Official Windows embeddable package used when no local 3.12 zip is present.
# Pinned to the CPython patch of this repo's Windows venv; not a newer release.
EMBED_PYTHON_FULL = "3.12.10"

_VERSION_VARS = {"python_version", "python_full_version"}
_REQ_RE = re.compile(
    r"^(?P<name>[A-Za-z0-9][A-Za-z0-9_.-]*)"
    r"(?:\s*\[(?P<extras>[^\]]*)\])?"
    r"(?:\s*(?P<spec>.*?))?$"
)
_ABI_RE = re.compile(r"(?:cpython-|[^A-Za-z0-9]cp|(?:pythoncom|pywintypes))(\d{2,3})(?:[^0-9]|$)")
_BAD_MSI_NAME = re.compile(r'[\?|><:/*"]')


class BuildError(Exception):
    """The installer inputs are missing or the staged brain cannot start."""


def repo_root() -> Path:
    return Path(__file__).resolve().parents[3]


def packaging_dir() -> Path:
    return Path(__file__).resolve().parent


def norm_name(name: str) -> str:
    return re.sub(r"[-_.]+", "-", name).lower()


def marker_env(*, extra: str, python_version: str, python_full_version: str) -> dict[str, str]:
    """Marker values for the Windows MSI, not for the machine running the build."""
    return {
        "extra": extra,
        "python_version": python_version,
        "python_full_version": python_full_version,
        "sys_platform": "win32",
        "os_name": "nt",
        "platform_system": "Windows",
        "platform_machine": "AMD64",
        "platform_python_implementation": "CPython",
        "implementation_name": "cpython",
    }


def marker_applies(
    marker: str,
    *,
    extra: str = "",
    python_version: str = DEFAULT_PYTHON,
    python_full_version: str = "3.12.0",
) -> bool:
    if not marker or not marker.strip():
        return True
    env = marker_env(extra=extra, python_version=python_version, python_full_version=python_full_version)
    return _Marker(marker, env).parse()


def requirement_selected(marker: str | None, extras: set[str], **versions: str) -> bool:
    """True when a Requires-Dist line applies for this Windows install.

    ``extras`` is the set requested of the distribution whose dependencies
    are being read (empty for the base install).
    """
    if not marker:
        return True
    contexts = [""] + sorted(extras)
    return any(marker_applies(marker, extra=item, **versions) for item in contexts)


class _Marker:
    def __init__(self, text: str, env: dict[str, str]) -> None:
        self.text = text
        self.n = len(text)
        self.i = 0
        self.env = env

    def parse(self) -> bool:
        value = self._parse_or()
        self._skip()
        if self.i != self.n:
            raise ValueError(f"unparsed marker at {self.text[self.i:]!r}")
        return value

    def _skip(self) -> None:
        while self.i < self.n and self.text[self.i].isspace():
            self.i += 1

    def _boundary(self, index: int) -> bool:
        if index >= self.n:
            return True
        char = self.text[index]
        return not (char.isalnum() or char == "_")

    def _consume_word(self, word: str) -> bool:
        self._skip()
        end = self.i + len(word)
        if self.text.startswith(word, self.i) and self._boundary(end):
            self.i = end
            return True
        return False

    def _parse_or(self) -> bool:
        value = self._parse_and()
        while self._consume_word("or"):
            rhs = self._parse_and()
            value = value or rhs
        return value

    def _parse_and(self) -> bool:
        value = self._parse_not()
        while self._consume_word("and"):
            rhs = self._parse_not()
            value = value and rhs
        return value

    def _parse_not(self) -> bool:
        if self._consume_word("not"):
            return not self._parse_not()
        return self._parse_atom()

    def _parse_atom(self) -> bool:
        self._skip()
        if self.i < self.n and self.text[self.i] == "(":
            self.i += 1
            value = self._parse_or()
            self._skip()
            if self.i >= self.n or self.text[self.i] != ")":
                raise ValueError("missing ')' in marker")
            self.i += 1
            return value
        return self._parse_comparison()

    def _parse_comparison(self) -> bool:
        left = self._parse_value()
        op = self._parse_op()
        right = self._parse_value()
        return _compare(left, op, right, self.env)

    def _parse_value(self) -> tuple[str, str]:
        self._skip()
        if self.i >= self.n:
            raise ValueError("missing marker value")
        quote = self.text[self.i]
        if quote in {"'", '"'}:
            end = self.text.find(quote, self.i + 1)
            if end < 0:
                raise ValueError("unterminated string in marker")
            value = self.text[self.i + 1 : end]
            self.i = end + 1
            return ("lit", value)
        match = re.match(r"[A-Za-z_][A-Za-z0-9_]*", self.text[self.i :])
        if not match:
            raise ValueError(f"bad marker token at {self.text[self.i:]!r}")
        self.i += match.end()
        return ("var", match.group(0))

    def _parse_op(self) -> str:
        self._skip()
        for op in ("==", "!=", "<=", ">=", "~=", "<", ">"):
            if self.text.startswith(op, self.i):
                self.i += len(op)
                return op
        if self._consume_word("not"):
            if not self._consume_word("in"):
                raise ValueError("expected 'in' after 'not'")
            return "not in"
        if self._consume_word("in"):
            return "in"
        raise ValueError(f"expected operator at {self.text[self.i:]!r}")


def _resolve_marker_value(kind: str, value: str, env: dict[str, str]) -> str:
    if kind == "lit":
        return value
    try:
        return env[value]
    except KeyError:
        raise ValueError(f"unknown marker variable {value}") from None


def _version_key(value: str) -> tuple[int, ...]:
    text = value.split("+", 1)[0].split("-", 1)[0]
    parts: list[int] = []
    for piece in text.split("."):
        if piece == "*":
            break
        digits = ""
        for char in piece:
            if char.isdigit():
                digits += char
            else:
                break
        if not digits:
            break
        parts.append(int(digits))
    return tuple(parts) if parts else (0,)


def _cmp_version(left: str, right: str) -> int:
    aa, bb = _version_key(left), _version_key(right)
    width = max(len(aa), len(bb))
    aa = aa + (0,) * (width - len(aa))
    bb = bb + (0,) * (width - len(bb))
    return (aa > bb) - (aa < bb)


def _compatible(have: str, want: str) -> bool:
    if _cmp_version(have, want) < 0:
        return False
    parts = [part for part in want.split(".") if part and part != "*"]
    if len(parts) < 2:
        raise ValueError(f"bad compatible-release marker {want!r}")
    prefix = parts[:-1]
    return have.split(".")[: len(prefix)] == prefix


def _compare(left: tuple[str, str], op: str, right: tuple[str, str], env: dict[str, str]) -> bool:
    version = (left[0] == "var" and left[1] in _VERSION_VARS) or (right[0] == "var" and right[1] in _VERSION_VARS)
    lval = _resolve_marker_value(*left, env)
    rval = _resolve_marker_value(*right, env)
    if op == "in":
        return lval in rval
    if op == "not in":
        return lval not in rval
    if version:
        if op == "~=":
            return _compatible(lval, rval)
        order = _cmp_version(lval, rval)
        return {
            "==": order == 0,
            "!=": order != 0,
            "<": order < 0,
            "<=": order <= 0,
            ">": order > 0,
            ">=": order >= 0,
        }[op]
    if op == "==":
        return lval == rval
    if op == "!=":
        return lval != rval
    raise ValueError(f"cannot apply {op} to {lval!r} and {rval!r}")


def parse_requirement(line: str) -> tuple[str, set[str], str | None]:
    text = line.strip()
    marker: str | None = None
    if ";" in text:
        text, marker_text = text.split(";", 1)
        marker = marker_text.strip() or None
        text = text.strip()
    match = _REQ_RE.match(text)
    if not match:
        raise ValueError(f"bad requirement {line!r}")
    extras: set[str] = set()
    if match.group("extras"):
        extras = {part.strip() for part in match.group("extras").split(",") if part.strip()}
    return match.group("name"), extras, marker


def read_metadata(path: Path) -> tuple[str, list[str]]:
    name = ""
    requires: list[str] = []
    for raw in path.read_text(encoding="utf-8-sig", errors="replace").splitlines():
        if not raw.strip():
            break
        header, sep, value = raw.partition(":")
        if not sep:
            continue
        key = header.strip().lower()
        if key == "name":
            name = value.strip()
        elif key == "requires-dist":
            requires.append(value.strip())
    if not name:
        raise BuildError(f"{path} has no Name")
    return name, requires


def index_dists(site_packages: Path) -> dict[str, dict]:
    found: dict[str, dict] = {}
    if not site_packages.is_dir():
        return found
    for dist in site_packages.glob("*.dist-info"):
        metadata = dist / "METADATA"
        if not metadata.is_file():
            continue
        name, requires = read_metadata(metadata)
        found[norm_name(name)] = {"name": name, "dir": dist, "reqs": requires}
    return found


def pyproject_dependencies(root: Path) -> list[str]:
    path = root / "pyproject.toml"
    if not path.is_file():
        raise BuildError(f"missing {path}")
    data = tomllib.loads(path.read_text(encoding="utf-8"))
    deps = data.get("project", {}).get("dependencies", [])
    if not isinstance(deps, list) or not deps:
        raise BuildError(f"{path} has no project.dependencies")
    return [str(item) for item in deps]


def venv_python_version(site_packages: Path) -> tuple[str, str]:
    """Return ``(python_version, python_full_version)`` from ``pyvenv.cfg``."""
    cfg = site_packages.parent.parent / "pyvenv.cfg"
    full = f"{DEFAULT_PYTHON}.0"
    if cfg.is_file():
        for line in cfg.read_text(encoding="utf-8").splitlines():
            if line.lower().startswith("version"):
                full = line.split("=", 1)[1].strip().split()[0]
                break
    parts = full.split(".")
    short = ".".join(parts[:2]) if len(parts) >= 2 else full
    return short, full


def dependency_closure(
    site_packages: Path,
    *,
    project_root: Path | None = None,
    python_version: str = DEFAULT_PYTHON,
    python_full_version: str = "3.12.0",
) -> set[str]:
    """Normalized runtime distribution names to copy, excluding freefall itself.

    Dev, voice, and non-Windows requirements are left out. The walk follows
    extras that a selected requirement actually asks for (``pyjwt[crypto]``).
    """
    dists = index_dists(site_packages)
    versions = {"python_version": python_version, "python_full_version": python_full_version}
    freefall = dists.get(norm_name("freefall"))
    if freefall is not None:
        root_reqs = freefall["reqs"]
    elif project_root is not None:
        root_reqs = pyproject_dependencies(project_root)
    else:
        raise BuildError(f"no freefall metadata in {site_packages} and no pyproject.toml")

    selected: dict[str, set[str]] = {}
    seen: set[tuple[str, frozenset[str]]] = set()
    missing: list[str] = []

    def walk(name: str, extras: set[str]) -> None:
        state = (name, frozenset(extras))
        if state in seen:
            return
        seen.add(state)
        info = dists.get(name)
        if info is None:
            missing.append(name)
            return
        selected.setdefault(name, set()).update(extras)
        for line in info["reqs"]:
            try:
                req_name, req_extras, marker = parse_requirement(line)
                take = requirement_selected(marker, extras, **versions)
            except ValueError as exc:
                raise BuildError(f"cannot read dependency {line!r}: {exc}") from exc
            if take:
                walk(norm_name(req_name), set(req_extras))

    for line in root_reqs:
        try:
            req_name, req_extras, marker = parse_requirement(line)
            take = requirement_selected(marker, set(), **versions)
        except ValueError as exc:
            raise BuildError(f"cannot read dependency {line!r}: {exc}") from exc
        if take:
            walk(norm_name(req_name), set(req_extras))

    if missing:
        names = ", ".join(sorted(set(missing)))
        raise BuildError(f"brain dependencies are not in {site_packages}: {names}")
    return set(selected)


def _safe_rel(rel: str) -> bool:
    parts = tuple(part for part in rel.replace("\\", "/").split("/") if part not in {"", "."})
    if not parts or ".." in parts:
        return False
    if parts[0].endswith(":") or rel.startswith(("/", "\\")):
        return False
    return True


def _skip_shipped_file(rel: str) -> bool:
    posix = rel.replace("\\", "/")
    name = posix.rsplit("/", 1)[-1]
    if name.endswith((".pyc", ".pyo", ".chm")):
        return True
    if "/__pycache__/" in f"/{posix}" or name == "__pycache__":
        return True
    if name == "direct_url.json" or name.startswith("__editable__.") and name.endswith(".pth"):
        return True
    return False


def _record_paths(dist_info: Path) -> list[str] | None:
    record = dist_info / "RECORD"
    if not record.is_file():
        return None
    paths: list[str] = []
    text = record.read_text(encoding="utf-8-sig", errors="replace")
    for row in csv.reader(text.splitlines()):
        if not row or not row[0].strip():
            continue
        paths.append(row[0].strip())
    return paths


def _fallback_paths(site_packages: Path, dist_info: Path) -> list[str]:
    paths: list[str] = []
    for file in dist_info.rglob("*"):
        if file.is_file():
            paths.append(file.relative_to(site_packages).as_posix())
    top = dist_info / "top_level.txt"
    if not top.is_file():
        return paths
    for line in top.read_text(encoding="utf-8", errors="replace").splitlines():
        name = line.strip()
        if not name:
            continue
        for candidate in (site_packages / name, site_packages / f"{name}.py"):
            if candidate.is_dir():
                for file in candidate.rglob("*"):
                    if file.is_file():
                        paths.append(file.relative_to(site_packages).as_posix())
            elif candidate.is_file():
                paths.append(candidate.relative_to(site_packages).as_posix())
    return paths


def _copy_recorded(site_packages: Path, dist_info: Path, dest: Path) -> None:
    listed = _record_paths(dist_info)
    paths = listed if listed is not None else _fallback_paths(site_packages, dist_info)
    missing: list[str] = []
    for rel in paths:
        posix = rel.replace("\\", "/")
        if posix.endswith("/") or not _safe_rel(posix) or _skip_shipped_file(posix):
            continue
        src = site_packages.joinpath(*posix.split("/"))
        if not src.is_file():
            missing.append(posix)
            continue
        target = dest.joinpath(*posix.split("/"))
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, target)
    if missing:
        sample = ", ".join(missing[:8])
        raise BuildError(f"installed files missing under {site_packages}: {sample}")


def copy_tree(src: Path, dest: Path) -> None:
    if src.resolve() == dest.resolve():
        return
    if not src.is_dir():
        raise BuildError(f"missing {src}")
    for dirpath, dirnames, filenames in os.walk(src):
        dirnames[:] = [name for name in dirnames if name not in {"__pycache__", ".git"}]
        target_dir = dest / Path(dirpath).relative_to(src)
        target_dir.mkdir(parents=True, exist_ok=True)
        for name in filenames:
            if name.endswith((".pyc", ".pyo")):
                continue
            shutil.copy2(Path(dirpath) / name, target_dir / name)


def extract_wheel(wheel: Path, dest: Path) -> None:
    if not wheel.is_file():
        raise BuildError(f"missing wheel {wheel}")
    with zipfile.ZipFile(wheel) as archive:
        for info in archive.infolist():
            name = info.filename.replace("\\", "/")
            if name.endswith("/") or not _safe_rel(name) or _skip_shipped_file(name):
                continue
            target = dest.joinpath(*[part for part in name.split("/") if part not in {"", "."}])
            target.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(info, "r") as src, target.open("wb") as out:
                shutil.copyfileobj(src, out)


def assemble_brain(
    dest: Path,
    *,
    package_dir: Path | None = None,
    site_packages: Path | None = None,
    wheels: list[Path] | None = None,
    payload: Path | None = None,
    project_root: Path | None = None,
    python_version: str = DEFAULT_PYTHON,
    python_full_version: str = "3.12.0",
) -> None:
    """Fill ``dest`` with an import root that contains the freefall package.

    A payload directory is copied unchanged. Otherwise the repo package is
    copied, installed runtime distributions are copied from ``site_packages``,
    and any local wheels are extracted last so they win over the copies.
    """
    dest.mkdir(parents=True, exist_ok=True)
    if payload is not None:
        if not (payload / "freefall" / "__init__.py").is_file():
            raise BuildError(f"{payload} has no freefall package")
        copy_tree(payload, dest)
        return

    wheel_list = list(wheels or [])
    if package_dir is None and not wheel_list:
        raise BuildError("no freefall package to ship")
    if site_packages is None and not wheel_list:
        raise BuildError(
            "no brain dependencies: pass --brain, add wheels under "
            "clients/windows/packaging/wheels, or install the project into .venv"
        )
    if package_dir is not None:
        if not (package_dir / "__init__.py").is_file():
            raise BuildError(f"{package_dir} is not the freefall package")
        copy_tree(package_dir, dest / "freefall")
    if site_packages is not None:
        names = dependency_closure(
            site_packages,
            project_root=project_root,
            python_version=python_version,
            python_full_version=python_full_version,
        )
        dists = index_dists(site_packages)
        for name in sorted(names):
            _copy_recorded(site_packages, dists[name]["dir"], dest)
    for wheel in wheel_list:
        extract_wheel(wheel, dest)
    if not (dest / "freefall" / "__init__.py").is_file():
        raise BuildError("the staged brain has no freefall/__init__.py")


def cpython_tag(tree: Path) -> str | None:
    """ABI of copied extension modules, such as ``3.12``, or None if there are none."""
    tags: set[str] = set()
    for path in tree.rglob("*"):
        if path.suffix.lower() not in {".pyd", ".dll"}:
            continue
        match = _ABI_RE.search(path.name)
        if not match:
            continue
        digits = match.group(1)
        if len(digits) == 3:
            tags.add(f"{digits[0]}.{digits[1:]}")
        elif len(digits) == 2:
            tags.add(f"{digits[0]}.{digits[1]}")
    if not tags:
        return None
    if len(tags) > 1:
        raise BuildError(f"extension modules were built for more than one Python: {', '.join(sorted(tags))}")
    return next(iter(tags))


def default_dir(name: str, used: set[str]) -> str:
    """MSI DefaultDir value that keeps ``name`` as the installed directory name."""
    if _BAD_MSI_NAME.search(name) or len(name) > 200:
        raise BuildError(f"cannot install a directory named {name!r}")
    upper = name.upper()
    stem, dot, ext = upper.rpartition(".")
    if dot != ".":
        stem, ext = upper, ""
    stem = re.sub(r"[^A-Z0-9_]", "", stem) or "DIR"
    ext = re.sub(r"[^A-Z0-9_]", "", ext)[:3]

    def form(serial: int | None) -> str:
        if serial is None:
            base = stem[:8]
        else:
            suffix = f"~{serial}"
            base = stem[: 8 - len(suffix)] + suffix
        return f"{base}.{ext}" if ext else base

    short = form(None)
    simple = len(stem) <= 8 and "." not in stem and short not in used
    if not simple:
        serial = 1
        while True:
            short = form(serial)
            if short not in used and len(short.split(".", 1)[0]) <= 8:
                break
            serial += 1
            if serial > 9999:
                raise BuildError(f"too many directories like {name}")
    used.add(short)
    if short == name:
        return short
    return f"{short}|{name}"


def relative_files(root: Path) -> list[str]:
    found: list[str] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [name for name in dirnames if name != "__pycache__"]
        for name in filenames:
            if name.endswith((".pyc", ".pyo")):
                continue
            found.append((Path(dirpath) / name).relative_to(root).as_posix())
    return sorted(found)


def _launcher_text(python_version: str) -> str:
    text = (packaging_dir() / "freefall-brain.cmd").read_text(encoding="utf-8")
    text = text.replace("py -3.12", f"py -{python_version}")
    return text.replace("\r\n", "\n").replace("\n", "\r\n")


def copy_embedded_python(src: Path, dest: Path) -> None:
    """Copy an embeddable CPython and point its ``._pth`` at ``../brain``.

    A full CPython install is not relocatable. The embeddable zip distribution
    is the one that has ``python.exe`` next to ``python3xx.zip``.
    ``resolve_embedded_python`` extracts or downloads that zip before this copy.
    """
    if not (src / "python.exe").is_file():
        raise BuildError(f"no python.exe in {src}")
    if not any(src.glob("python3*.zip")):
        raise BuildError(
            f"{src} is not an embeddable Python (missing python3xx.zip). "
            "Pass --python with an embeddable distribution, or place "
            "python-3.12*-embed-amd64.zip where the build can find it."
        )
    dest.mkdir(parents=True, exist_ok=True)
    for item in src.iterdir():
        if item.is_file() and item.suffix.lower() not in {".pdb", ".chm", ".pyc", ".pyo"}:
            shutil.copy2(item, dest / item.name)
    pth_files = list(dest.glob("python*._pth"))
    if not pth_files:
        raise BuildError(f"{src} has no python*._pth file")
    for pth in pth_files:
        lines = pth.read_text(encoding="utf-8").splitlines()
        if "../brain" not in lines and r"..\brain" not in lines:
            lines.append("../brain")
        pth.write_text("\n".join(lines) + "\n", encoding="utf-8")


def _pe_sections(data: bytes) -> tuple[list[tuple[int, int, int]], int, int] | None:
    """Section map and the data-directory offset, or None when ``data`` is not a PE."""
    if len(data) < 0x40 or data[:2] != b"MZ":
        return None
    e_lfanew = int.from_bytes(data[0x3C:0x40], "little")
    if e_lfanew <= 0 or e_lfanew + 24 > len(data) or data[e_lfanew : e_lfanew + 4] != b"PE\0\0":
        return None
    coff = e_lfanew + 4
    num_sections = int.from_bytes(data[coff + 2 : coff + 4], "little")
    size_opt = int.from_bytes(data[coff + 16 : coff + 18], "little")
    opt = coff + 20
    if size_opt < 96 or opt + size_opt > len(data):
        return None
    magic = int.from_bytes(data[opt : opt + 2], "little")
    if magic == 0x20B:
        dd = opt + 112
        num_dd_at = opt + 108
    elif magic == 0x10B:
        dd = opt + 96
        num_dd_at = opt + 92
    else:
        return None
    if num_dd_at + 4 > len(data) or dd > len(data):
        return None
    num_dd = int.from_bytes(data[num_dd_at : num_dd_at + 4], "little")
    sec_off = opt + size_opt
    sections: list[tuple[int, int, int]] = []
    for index in range(num_sections):
        start = sec_off + index * 40
        if start + 40 > len(data):
            return None
        virtual_size = int.from_bytes(data[start + 8 : start + 12], "little")
        virtual_addr = int.from_bytes(data[start + 12 : start + 16], "little")
        raw_size = int.from_bytes(data[start + 16 : start + 20], "little")
        raw_ptr = int.from_bytes(data[start + 20 : start + 24], "little")
        span = max(virtual_size, raw_size)
        if span:
            sections.append((virtual_addr, span, raw_ptr))
    return sections, dd, num_dd


def _pe_rva_to_offset(data: bytes, rva: int, sections: list[tuple[int, int, int]]) -> int | None:
    for virtual_addr, span, raw_ptr in sections:
        if virtual_addr <= rva < virtual_addr + span:
            offset = raw_ptr + (rva - virtual_addr)
            if 0 <= offset < len(data):
                return offset
            return None
    return None


def _pe_cstr(data: bytes, rva: int, sections: list[tuple[int, int, int]]) -> str | None:
    offset = _pe_rva_to_offset(data, rva, sections)
    if offset is None:
        return None
    end = data.find(b"\x00", offset, min(len(data), offset + 260))
    if end < 0:
        return None
    try:
        text = data[offset:end].decode("ascii")
    except UnicodeDecodeError:
        return None
    # Import tables store a file name. A path would not load on another machine.
    return text.replace("\\", "/").rsplit("/", 1)[-1]


def pe_import_dlls(path: Path) -> list[str]:
    """DLL names from the import and delay-import tables.

    A file that is not a PE returns an empty list. Callers that stage a
    stand-in executable (the layout tests) rely on that.
    """
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise BuildError(f"cannot read {path}: {exc}") from exc
    parsed = _pe_sections(data)
    if parsed is None:
        return []
    sections, dd, num_dd = parsed

    def directory_rva(index: int) -> int:
        if index >= num_dd:
            return 0
        start = dd + index * 8
        if start + 4 > len(data):
            return 0
        return int.from_bytes(data[start : start + 4], "little")

    names: list[str] = []
    seen: set[str] = set()

    def add(name: str | None) -> None:
        if not name or not name.lower().endswith(".dll"):
            return
        key = name.lower()
        if key in seen:
            return
        seen.add(key)
        names.append(name)

    import_rva = directory_rva(1)
    if import_rva:
        offset = _pe_rva_to_offset(data, import_rva, sections)
        if offset is not None:
            while offset + 20 <= len(data):
                descriptor = data[offset : offset + 20]
                if descriptor == b"\x00" * 20:
                    break
                add(_pe_cstr(data, int.from_bytes(descriptor[12:16], "little"), sections))
                offset += 20

    delay_rva = directory_rva(13)
    if delay_rva:
        offset = _pe_rva_to_offset(data, delay_rva, sections)
        if offset is not None:
            while offset + 32 <= len(data):
                descriptor = data[offset : offset + 32]
                if descriptor == b"\x00" * 32:
                    break
                add(_pe_cstr(data, int.from_bytes(descriptor[4:8], "little"), sections))
                offset += 32
    return names


def _is_windows_dll(name: str) -> bool:
    """True when Windows itself provides ``name`` (System32 / API set)."""
    low = name.lower()
    if low.startswith(("api-ms-win-", "api-ms-onecore", "ext-ms-")):
        return True
    root = os.environ.get("SystemRoot") or os.environ.get("WINDIR") or r"C:\Windows"
    windows = Path(root)
    return any((windows / folder / name).is_file() for folder in ("System32", "SysWOW64"))


def bundled_runtime_dlls(exe: Path) -> list[Path]:
    """Non-Windows DLLs ``exe`` needs beside it, including their own dependencies.

    The GNU toolchain records ``libgcc_s_seh-1.dll`` and ``libwinpthread-1.dll``
    as imports. They are not part of Windows. A copy that leaves them only on
    this machine's PATH does not start anywhere else.
    """
    search: list[Path] = [exe.parent]
    for folder in os.environ.get("PATH", "").split(os.pathsep):
        if folder:
            search.append(Path(folder))
    chosen: list[Path] = []
    seen: set[str] = set()
    queue: list[Path] = [exe]
    while queue:
        binary = queue.pop(0)
        for name in pe_import_dlls(binary):
            key = name.lower()
            if key in seen:
                continue
            seen.add(key)
            if _is_windows_dll(name):
                continue
            found: Path | None = None
            looked: set[str] = set()
            for directory in search:
                try:
                    folder_key = os.path.normcase(str(directory))
                except OSError:
                    continue
                if folder_key in looked:
                    continue
                looked.add(folder_key)
                candidate = directory / name
                if candidate.is_file():
                    found = candidate
                    break
            if found is None:
                raise BuildError(
                    f"{binary.name} imports {name}, which Windows does not provide "
                    "and which was not found beside the executable or on PATH. "
                    "Put the toolchain that linked this exe on PATH and build again."
                )
            chosen.append(found)
            search.insert(0, found.parent)
            queue.append(found)
    return chosen


def stage_layout(
    stage: Path,
    exe: Path,
    brain: Path,
    *,
    embedded_python: Path | None = None,
    python_version: str = DEFAULT_PYTHON,
) -> list[str]:
    """Copy the install image into ``stage`` and return its relative file list.

    Runtime DLLs the executable imports, and that Windows does not ship, are
    placed next to ``freefall-windows.exe``.
    """
    if not exe.is_file():
        raise BuildError(f"missing {exe}")
    if not (brain / "freefall" / "__init__.py").is_file():
        raise BuildError(f"{brain} has no freefall package")
    stage.mkdir(parents=True, exist_ok=True)
    shutil.copy2(exe, stage / "freefall-windows.exe")
    for dll in bundled_runtime_dlls(exe):
        shutil.copy2(dll, stage / dll.name)
    (stage / "freefall-brain.cmd").write_bytes(_launcher_text(python_version).encode("utf-8"))
    shutil.copy2(packaging_dir() / "freefall-brain.py", stage / "freefall-brain.py")
    copy_tree(brain, stage / "brain")
    if embedded_python is not None:
        copy_embedded_python(embedded_python, stage / "python")
    return relative_files(stage)


def add_install_tree(db, cab, root, feature) -> None:
    """Add every file under the staged Freefall directory to the MSI."""
    import msilib

    counters = {"dir": 0, "comp": 0}

    def next_dir() -> str:
        counters["dir"] += 1
        return f"Dir{counters['dir']:04d}"

    def next_component() -> str:
        counters["comp"] += 1
        return f"Cmp{counters['comp']:04d}"

    def walk(directory, *, top: bool) -> None:
        entries = sorted(os.listdir(directory.absolute))
        files: list[str] = []
        subdirs: list[str] = []
        for name in entries:
            path = os.path.join(directory.absolute, name)
            if os.path.isdir(path):
                if name != "__pycache__":
                    subdirs.append(name)
            elif not name.endswith((".pyc", ".pyo")):
                files.append(name)
        if files:
            if top:
                directory.start_component("Client", feature, 0, keyfile="freefall-windows.exe")
            else:
                directory.start_component(next_component(), feature, 0)
            for name in files:
                if _BAD_MSI_NAME.search(name):
                    raise BuildError(f"cannot put {name} in an MSI")
                directory.add_file(name)
        used: set[str] = set()
        for name in subdirs:
            child = msilib.Directory(db, cab, directory, name, next_dir(), default_dir(name, used))
            walk(child, top=False)

    walk(root, top=True)


def launch_icon() -> Path | None:
    """Icon shown on the Start menu and desktop shortcuts."""
    icon = repo_root() / "freefall.ico"
    if icon.is_file():
        return icon
    return None


def add_launch_shortcuts(db, feature) -> None:
    """Start menu and desktop shortcuts that open the installed client.

    The shortcut target is the installed ``freefall-windows.exe`` (file key
    from ``start_component(..., keyfile="freefall-windows.exe")``). A registry
    value is the component key path, because the ``.lnk`` files are created
    by Windows Installer and are not files in the cabinet.
    """
    import msilib

    msilib.add_data(
        db,
        "Directory",
        [
            ("ProgramMenuFolder", "TARGETDIR", "."),
            ("DesktopFolder", "TARGETDIR", "."),
        ],
    )
    msilib._directories.add("ProgramMenuFolder")
    msilib._directories.add("DesktopFolder")
    flags = 4  # registry value is the key path
    if msilib.AMD64:
        flags |= 256
    msilib.add_data(
        db,
        "Component",
        [("Shortcuts", SHORTCUT_COMPONENT, "ProgramMenuFolder", flags, None, "ShortcutReg")],
    )
    msilib.add_data(db, "FeatureComponents", [(feature.id, "Shortcuts")])
    # Root 2 is HKCU, matching the per-user LocalAppData install.
    msilib.add_data(
        db,
        "Registry",
        [("ShortcutReg", 2, r"Software\Freefall", "installed", "#1", "Shortcuts")],
    )
    icon_id = None
    icon = launch_icon()
    if icon is not None:
        icon_id = "FreefallIcon"
        msilib.add_data(db, "Icon", [(icon_id, msilib.Binary(str(icon)))])
    link_name = "FREEFA~1.LNK|Freefall.lnk"
    target = "[#freefall-windows.exe]"
    msilib.add_data(
        db,
        "Shortcut",
        [
            (
                "StartMenu",
                "ProgramMenuFolder",
                link_name,
                "Shortcuts",
                target,
                None,
                "Freefall",
                None,
                icon_id,
                0,
                1,
                "Freefall",
            ),
            (
                "Desktop",
                "DesktopFolder",
                link_name,
                "Shortcuts",
                target,
                None,
                "Freefall",
                None,
                icon_id,
                0,
                1,
                "Freefall",
            ),
        ],
    )


def build_msi(stage: Path, output: Path) -> None:
    try:
        import warnings

        warnings.filterwarnings("ignore", message="'msilib' is deprecated.*")
        import msilib
        from msilib import schema, sequence
    except ImportError as exc:
        raise BuildError("msilib is part of Python 3.11 and 3.12 on Windows") from exc

    # Directory logical names are remembered for the whole process.
    msilib._directories.clear()
    output.parent.mkdir(parents=True, exist_ok=True)
    db = msilib.init_database(
        str(output), schema, "Freefall", PRODUCT_CODE, PRODUCT_VERSION, "Freefall"
    )
    msilib.add_tables(db, sequence)
    cab = msilib.CAB("freefall")
    target = msilib.Directory(db, cab, None, str(stage), "TARGETDIR", "SourceDir")
    local = msilib.Directory(db, cab, target, ".", "LocalAppDataFolder", ".")
    app = msilib.Directory(db, cab, local, ".", "Freefall", "Freefall")
    feature = msilib.Feature(db, "App", "Freefall", "Freefall for Windows", 1, directory="Freefall")
    feature.set_current()
    add_install_tree(db, cab, app, feature)
    add_launch_shortcuts(db, feature)
    # No leading "-" so uninstall does not delete the whole Path value.
    msilib.add_data(db, "Environment", [("PathEnv", "Path", "[Freefall];[~]", "Client")])
    cab.commit(db)
    db.Commit()
    # msilib keeps the cabinet file open until every Directory is collected.
    del target, local, app, feature, cab, db
    gc.collect()


def msi_rows(msi: Path, sql: str) -> list[tuple[str, ...]]:
    import warnings

    warnings.filterwarnings("ignore", message="'msilib' is deprecated.*")
    import msilib

    db = msilib.OpenDatabase(str(msi), msilib.MSIDBOPEN_READONLY)
    view = db.OpenView(sql)
    view.Execute(None)
    rows: list[tuple[str, ...]] = []
    while True:
        record = view.Fetch()
        if not record:
            break
        count = record.GetFieldCount()
        rows.append(tuple(record.GetString(index) for index in range(1, count + 1)))
    view.Close()
    del view, record, db
    gc.collect()
    return rows


def find_payload(explicit: str | None) -> Path | None:
    if explicit:
        return Path(explicit)
    bundled = packaging_dir() / "payload"
    if (bundled / "freefall" / "__init__.py").is_file():
        return bundled
    return None


def find_wheels(explicit: str | None) -> list[Path]:
    if explicit:
        wheel = Path(explicit)
        if not wheel.is_file():
            raise BuildError(f"missing wheel {wheel}")
        siblings = sorted(path for path in wheel.parent.glob("*.whl") if path.is_file())
        if wheel.resolve() not in {path.resolve() for path in siblings}:
            siblings.append(wheel)
        return siblings
    wheel_dir = packaging_dir() / "wheels"
    if wheel_dir.is_dir():
        return sorted(path for path in wheel_dir.glob("*.whl") if path.is_file())
    return []


_EMBED_ZIP_RE = re.compile(r"^python-3\.12(?:\.(\d+))?-embed-amd64\.zip$", re.IGNORECASE)
_EMBED_ZIP_MAX_BYTES = 64 * 1024 * 1024
_ZIP_WALK_SKIP = {
    ".git",
    ".hg",
    ".tox",
    ".venv",
    "__pycache__",
    "node_modules",
    "site-packages",
    "target",
}


def embeddable_zip_name(version: str = EMBED_PYTHON_FULL) -> str:
    return f"python-{version}-embed-amd64.zip"


def embeddable_zip_url(version: str = EMBED_PYTHON_FULL) -> str:
    name = embeddable_zip_name(version)
    return f"https://www.python.org/ftp/python/{version}/{name}"


def embed_zip_rank(path: Path) -> tuple[int, int, int] | None:
    """Sort key for a CPython 3.12 Windows amd64 embeddable zip, or None."""
    match = _EMBED_ZIP_RE.fullmatch(path.name)
    if not match:
        return None
    patch = match.group(1)
    return (3, 12, int(patch) if patch is not None else -1)


def _zip_top_level_names(path: Path) -> set[str] | None:
    try:
        with zipfile.ZipFile(path) as archive:
            if archive.testzip() is not None:
                return None
            names: set[str] = set()
            for info in archive.infolist():
                raw = info.filename.replace("\\", "/")
                if not raw or raw.endswith("/"):
                    continue
                parts = [part for part in raw.split("/") if part not in {"", "."}]
                if len(parts) != 1 or parts[0] == "..":
                    continue
                names.add(parts[0].lower())
    except (
        zipfile.BadZipFile,
        zipfile.LargeZipFile,
        OSError,
        EOFError,
        zlib.error,
        RuntimeError,
        NotImplementedError,
    ):
        # A short or bit-flipped download can still parse as a zip and then
        # fail while inflating. That file is not reusable; it is not valid.
        return None
    return names


def _embeddable_zip_contents_ok(path: Path) -> bool:
    names = _zip_top_level_names(path)
    if not names:
        return False
    if "python.exe" not in names:
        return False
    return any(name.startswith("python3") and name.endswith(".zip") for name in names)


def embeddable_zip_ok(path: Path) -> bool:
    """True when ``path`` is a 3.12 amd64 embeddable zip with the interpreter in it."""
    if not path.is_file() or embed_zip_rank(path) is None:
        return False
    return _embeddable_zip_contents_ok(path)


def _zip_files(directory: Path, *, depth: int) -> list[Path]:
    if depth < 0 or not directory.is_dir():
        return []
    found: list[Path] = []
    try:
        entries = list(directory.iterdir())
    except OSError:
        return found
    subdirs: list[Path] = []
    for entry in entries:
        try:
            is_file = entry.is_file()
            is_dir = entry.is_dir()
        except OSError:
            continue
        if is_file and entry.suffix.lower() == ".zip":
            found.append(entry)
        elif is_dir and entry.name not in _ZIP_WALK_SKIP and depth > 0:
            subdirs.append(entry)
    for sub in subdirs:
        found.extend(_zip_files(sub, depth=depth - 1))
    return found


def _unique_dirs(dirs: list[Path]) -> list[Path]:
    unique: list[Path] = []
    seen: set[str] = set()
    for directory in dirs:
        key = os.path.normcase(str(directory))
        if key in seen:
            continue
        seen.add(key)
        unique.append(directory)
    return unique


def default_embed_cache_dir() -> Path:
    """Where a downloaded embeddable zip is kept so the next build reuses it."""
    local = os.environ.get("LOCALAPPDATA")
    if local:
        return Path(local) / "freefall-packaging"
    return Path.home() / ".cache" / "freefall"


def default_embed_search_dirs() -> list[Path]:
    """Repo and user-profile locations checked before downloading CPython.

    A zip next to this script or elsewhere in the repo wins over one in the
    profile, so a vendored interpreter is not replaced by a newer download.
    Each directory and its immediate children are scanned. ``.venv`` and
    ``target`` are not.
    """
    dirs = [
        packaging_dir(),
        repo_root(),
        default_embed_cache_dir(),
        Path.home() / "Downloads",
        Path.home() / "Desktop",
        Path.home() / ".cache" / "freefall",
    ]
    local = os.environ.get("LOCALAPPDATA")
    if local:
        base = Path(local)
        dirs.extend(
            [
                base / "Freefall" / "cache",
                base / "Freefall",
                base / "Programs" / "Python",
            ]
        )
    return _unique_dirs(dirs)


def _best_zip_in(directory: Path) -> Path | None:
    ranked: list[tuple[tuple[int, int, int], Path]] = []
    seen: set[str] = set()
    for path in _zip_files(directory, depth=1):
        try:
            key = os.path.normcase(str(path.resolve()))
        except OSError:
            continue
        if key in seen:
            continue
        seen.add(key)
        rank = embed_zip_rank(path)
        if rank is None:
            continue
        ranked.append((rank, path))
    for _rank, path in sorted(ranked, key=lambda item: item[0], reverse=True):
        if embeddable_zip_ok(path):
            return path
    return None


def find_local_embeddable_zip(search_dirs: list[Path] | None = None) -> Path | None:
    """Return a local ``python-3.12*-embed-amd64.zip``, or None.

    Directories are checked in order. The first one with a valid zip wins,
    and the highest 3.12 patch in that directory is used. A newer zip later
    on the search path does not replace it.
    """
    roots = default_embed_search_dirs() if search_dirs is None else search_dirs
    seen_dirs: set[str] = set()
    for directory in roots:
        key = os.path.normcase(str(directory))
        if key in seen_dirs:
            continue
        seen_dirs.add(key)
        found = _best_zip_in(directory)
        if found is not None:
            return found
    return None


class _NoEmbedRedirect(urllib.request.HTTPRedirectHandler):
    """Do not follow a redirect while fetching the official embeddable zip."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        fp.close()
        raise BuildError(f"unexpected redirect from {req.full_url} to {newurl}")


def _open_embeddable_url(request: urllib.request.Request, timeout: float = 120):
    """Open the embeddable-zip URL and refuse any other final location."""
    opener = urllib.request.build_opener(_NoEmbedRedirect)
    response = opener.open(request, timeout=timeout)
    final = response.geturl()
    if final != request.full_url:
        response.close()
        raise BuildError(f"unexpected redirect from {request.full_url} to {final}")
    status = getattr(response, "status", None)
    if status is None:
        status = getattr(response, "code", 200)
    if status != 200:
        response.close()
        raise BuildError(f"could not download {request.full_url}: HTTP {status}")
    return response


def _copy_limited(src, dest, limit: int) -> None:
    remaining = limit
    while remaining > 0:
        chunk = src.read(min(1024 * 1024, remaining))
        if not chunk:
            return
        if len(chunk) > remaining:
            chunk = chunk[:remaining]
        dest.write(chunk)
        remaining -= len(chunk)
    if src.read(1):
        raise BuildError(f"embeddable Python download exceeded {limit} bytes")


def download_embeddable_zip(cache_dir: Path, *, version: str = EMBED_PYTHON_FULL, urlopen=None) -> Path:
    """Download the official embeddable zip once into ``cache_dir``.

    A file already there is reused when it still contains ``python.exe`` and
    ``python3*.zip``. A damaged zip is discarded and fetched again. Redirects
    are not followed. The patch is ``version`` (3.12.10 unless a test asks
    otherwise); this does not fetch a newer CPython.
    """
    cache_dir.mkdir(parents=True, exist_ok=True)
    filename = embeddable_zip_name(version)
    target = cache_dir / filename
    if target.is_file() and _embeddable_zip_contents_ok(target):
        return target
    if target.is_file():
        target.unlink()
    url = embeddable_zip_url(version)
    partial = cache_dir / f"{filename}.partial"
    opener = _open_embeddable_url if urlopen is None else urlopen
    request = urllib.request.Request(url, headers={"User-Agent": "freefall-msi-build"})
    try:
        with opener(request, timeout=120) as response, partial.open("wb") as out:
            _copy_limited(response, out, _EMBED_ZIP_MAX_BYTES)
        if not _embeddable_zip_contents_ok(partial):
            raise BuildError(
                f"{url} is not an embeddable CPython distribution "
                "(expected python.exe and python3*.zip at the top of the zip)"
            )
        os.replace(partial, target)
    except BuildError:
        partial.unlink(missing_ok=True)
        raise
    except Exception as exc:
        partial.unlink(missing_ok=True)
        raise BuildError(f"could not download {url}: {exc}") from exc
    return target


def extract_embeddable_zip(zip_path: Path, dest: Path) -> None:
    """Extract an embeddable distribution into ``dest`` (flat official layout)."""
    if not _embeddable_zip_contents_ok(zip_path):
        raise BuildError(
            f"{zip_path} is not an embeddable CPython zip "
            "(expected python.exe and python3*.zip at the top level)"
        )
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    with zipfile.ZipFile(zip_path) as archive:
        for info in archive.infolist():
            name = info.filename.replace("\\", "/")
            if name.endswith("/") or not _safe_rel(name):
                continue
            if _skip_shipped_file(name):
                continue
            parts = [part for part in name.split("/") if part not in {"", "."}]
            target = dest.joinpath(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(info, "r") as src, target.open("wb") as out:
                shutil.copyfileobj(src, out)
    if not (dest / "python.exe").is_file() or not any(dest.glob("python3*.zip")):
        raise BuildError(f"{zip_path} did not extract python.exe and python3*.zip")


def find_embedded_python(explicit: str | None = None, bundled_dir: Path | None = None) -> Path | None:
    """Return an already extracted embeddable interpreter, if one was provided.

    ``explicit`` is ``--python``. When it is omitted, ``packaging/python`` is
    used if that directory contains ``python.exe``. ``bundled_dir`` overrides
    that default location so tests can ignore a Python dropped beside the script.
    """
    if explicit:
        return Path(explicit)
    directory = packaging_dir() / "python" if bundled_dir is None else bundled_dir
    if (directory / "python.exe").is_file():
        return directory
    return None


def resolve_embedded_python(
    work_dir: Path,
    *,
    explicit: str | None = None,
    bundled_dir: Path | None = None,
    search_dirs: list[Path] | None = None,
    cache_dir: Path | None = None,
    download: bool = True,
    python_version: str = DEFAULT_PYTHON,
    urlopen=None,
) -> tuple[Path, Path]:
    """Return ``(directory, origin)`` for the interpreter to stage.

    ``origin`` is the directory or zip the build used. A normal build prefers
    ``--python`` or ``packaging/python``, then a local 3.12 embeddable zip,
    then one download of the official Windows amd64 package.
    """
    directory = find_embedded_python(explicit, bundled_dir)
    if directory is not None:
        return directory, directory
    if python_version != DEFAULT_PYTHON:
        raise BuildError(
            f"no embeddable Python {python_version} found. Pass --python. "
            f"This build only downloads the official CPython {EMBED_PYTHON_FULL} "
            "Windows embeddable package."
        )
    zip_path = find_local_embeddable_zip(search_dirs)
    if zip_path is None:
        if not download:
            raise BuildError(
                "no embeddable CPython 3.12 zip found under the repo or the user profile"
            )
        cache = default_embed_cache_dir() if cache_dir is None else cache_dir
        zip_path = download_embeddable_zip(cache, urlopen=urlopen)
    extracted = work_dir / "python"
    extract_embeddable_zip(zip_path, extracted)
    return extracted, zip_path


def find_site_packages(explicit: str | None, *, use_venv: bool) -> Path | None:
    if explicit:
        return Path(explicit)
    if not use_venv:
        return None
    candidate = repo_root() / ".venv" / "Lib" / "site-packages"
    if candidate.is_dir():
        return candidate
    return None


def python_for_smoke(stage: Path, python_version: str) -> str | None:
    embedded = stage / "python" / "python.exe"
    if embedded.is_file():
        return str(embedded)
    launcher = shutil.which("py")
    if launcher:
        probe = subprocess.run(
            [launcher, f"-{python_version}", "-c", "import sys; print(sys.executable)"],
            check=False,
            capture_output=True,
            text=True,
        )
        if probe.returncode == 0 and probe.stdout.strip():
            return probe.stdout.strip()
    if sys.version_info[:2] == tuple(int(part) for part in python_version.split(".")[:2]):
        return sys.executable
    return None


def _remove_bytecode(root: Path) -> None:
    """Drop ``__pycache__`` left by the smoke import so the folder matches the MSI."""
    for path in sorted(root.rglob("__pycache__"), key=lambda item: len(item.parts), reverse=True):
        if path.is_dir():
            shutil.rmtree(path, ignore_errors=True)
    for pattern in ("*.pyc", "*.pyo"):
        for path in root.rglob(pattern):
            path.unlink(missing_ok=True)


def smoke_brain(stage: Path, python: str) -> None:
    """Start the staged launcher and import the server from that tree."""
    env = os.environ.copy()
    env["PYTHONNOUSERSITE"] = "1"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["PYTHONPATH"] = ""
    version = subprocess.run(
        [python, str(stage / "freefall-brain.py"), "--version"],
        check=False,
        capture_output=True,
        text=True,
        env=env,
    )
    if version.returncode != 0 or "freefall" not in version.stdout:
        detail = (version.stderr or version.stdout or "").strip()
        raise BuildError(f"bundled brain failed to start:\n{detail}")
    if "Error processing line" in version.stderr:
        raise BuildError(f"bundled brain .pth failed:\n{version.stderr.strip()}")
    script = (
        "import importlib.util, sys\n"
        "spec = importlib.util.spec_from_file_location('freefall_launcher', sys.argv[1])\n"
        "mod = importlib.util.module_from_spec(spec)\n"
        "spec.loader.exec_module(mod)\n"
        "mod.use_bundled_brain()\n"
        "import freefall, freefall.server\n"
        "print(freefall.__file__)\n"
    )
    imported = subprocess.run(
        [python, "-c", script, str(stage / "freefall-brain.py")],
        check=False,
        capture_output=True,
        text=True,
        env=env,
    )
    if imported.returncode != 0 or "Error processing line" in imported.stderr:
        detail = (imported.stderr or imported.stdout or "").strip()
        raise BuildError(f"bundled brain failed to import:\n{detail}")
    location = imported.stdout.strip().splitlines()[-1]
    brain = str(stage / "brain")
    if os.path.normcase(location).find(os.path.normcase(brain)) == -1:
        raise BuildError(f"import resolved outside the install tree: {location}")


def build_installer(
    exe: Path,
    output: Path,
    *,
    brain: str | None = None,
    wheel: str | None = None,
    python: str | None = None,
    site_packages: str | None = None,
    smoke: bool = True,
    stage_dir: Path | None = None,
) -> Path:
    payload = find_payload(brain)
    wheels = [] if payload is not None else find_wheels(wheel)
    site = None if payload is not None else find_site_packages(site_packages, use_venv=True)
    root = repo_root()
    package_dir = root / "src" / "freefall"
    python_version, python_full = (DEFAULT_PYTHON, f"{DEFAULT_PYTHON}.0")
    if site is not None:
        python_version, python_full = venv_python_version(site)

    # A requested folder is the portable copy and stays after the MSI is written.
    # The temporary one exists only while the cabinet is built.
    own_stage = stage_dir is None
    if stage_dir is None:
        stage = Path(tempfile.mkdtemp(prefix="freefall-msi-"))
    else:
        stage = stage_dir
        if stage.exists():
            shutil.rmtree(stage)
        stage.mkdir(parents=True)
    embed_work: Path | None = None
    try:
        embed_work = Path(tempfile.mkdtemp(prefix="freefall-embed-"))
        brain_dir = stage / "brain"
        assemble_brain(
            brain_dir,
            package_dir=None if payload is not None else package_dir,
            site_packages=site,
            wheels=wheels,
            payload=payload,
            project_root=root,
            python_version=python_version,
            python_full_version=python_full,
        )
        tag = cpython_tag(brain_dir)
        if tag is not None and tag != python_version:
            if site is None:
                python_version = tag
            else:
                raise BuildError(
                    f"copied extension modules need Python {tag}, "
                    f"but dependencies were selected for Python {python_version}"
                )
        embedded, origin = resolve_embedded_python(
            embed_work,
            explicit=python,
            python_version=python_version,
        )
        print(f"embeddable python from {origin}", flush=True)
        files = stage_layout(
            stage,
            exe,
            brain_dir,
            embedded_python=embedded,
            python_version=python_version,
        )
        if smoke:
            interpreter = python_for_smoke(stage, python_version)
            if interpreter is None:
                raise BuildError(
                    f"no Python {python_version} to verify the staged brain. "
                    "Install it or pass an embeddable interpreter with --python."
                )
            smoke_brain(stage, interpreter)
        _remove_bytecode(stage)
        print(f"staged {len(files)} files", flush=True)
        out = output.resolve()
        build_msi(stage, out)
        return out
    finally:
        if own_stage:
            shutil.rmtree(stage, ignore_errors=True)
        if embed_work is not None:
            shutil.rmtree(embed_work, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build the Freefall Windows MSI")
    parser.add_argument("exe", help="freefall-windows.exe to put in the package")
    parser.add_argument("-o", "--output", default="Freefall.msi")
    parser.add_argument("--brain", help="import root that already contains freefall/")
    parser.add_argument("--wheel", help="freefall wheel; other wheels in that directory are included")
    parser.add_argument(
        "--python",
        help=(
            "embeddable CPython directory (python.exe and python3xx.zip); "
            "default is a local 3.12 zip or one download from python.org"
        ),
    )
    parser.add_argument("--site-packages", help="site-packages to copy runtime dependencies from")
    parser.add_argument("--no-smoke", action="store_true", help="skip importing the staged brain")
    parser.add_argument(
        "--stage",
        help="keep this directory as a portable copy of the install (not removed after the MSI is built)",
    )
    args = parser.parse_args(argv)
    exe = Path(args.exe)
    if not exe.is_file():
        print(f"missing {exe}", file=sys.stderr)
        return 2
    try:
        output = build_installer(
            exe,
            Path(args.output),
            brain=args.brain,
            wheel=args.wheel,
            python=args.python,
            site_packages=args.site_packages,
            smoke=not args.no_smoke,
            stage_dir=Path(args.stage) if args.stage else None,
        )
    except BuildError as exc:
        print(str(exc), file=sys.stderr)
        return 2
    print(output)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
