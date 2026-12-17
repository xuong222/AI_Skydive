"""Stage a Freefall Linux AppDir. This does not build an AppImage.

The Linux client binary is ``freefall-linux`` (``clients/linux``). On a Linux
host, build it first, then stage, then pack:

    cargo build --locked --release --manifest-path clients/Cargo.toml -p freefall-linux
    python3 packaging/appimage/stage_appdir.py clients/target/release/freefall-linux -o AppDir
    ARCH=x86_64 appimagetool AppDir Freefall-x86_64.AppImage

``appimagetool`` is not run here and is not downloaded. The last command is
what a Linux host still has to run. ``ARCH=aarch64`` and
``Freefall-aarch64.AppImage`` are the same command for an aarch64 binary.

The icon is ``--icon``, then ``packaging/appimage/freefall-linux.png`` or
``.svg``, then ``favicon.svg`` at the repo root. ``docs/favicon.svg`` is the
same icon kept for the docs site, and is used only when the root file is
missing. If none of those exist, a placeholder SVG is written. ``.DirIcon``
is a PNG, as the AppDir spec requires: a copy of the icon when that icon is
a PNG, otherwise a solid placeholder.
"""

from __future__ import annotations

import argparse
import os
import shlex
import shutil
import struct
import sys
import zlib
from pathlib import Path

BINARY_NAME = "freefall-linux"
APPIMAGE_NAME = "Freefall-x86_64.AppImage"
DIR_ICON_SIZE = 128
DIR_ICON_RGB = (0xE8, 0x53, 0x2B)

PLACEHOLDER_SVG = """\
<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256">
  <!-- Freefall icon placeholder -->
  <rect width="256" height="256" fill="#e8532b"/>
</svg>
"""


class StageError(Exception):
    """The binary or icon passed to the stager cannot be packed into an AppDir."""


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def packaging_dir() -> Path:
    return Path(__file__).resolve().parent


def unix_bytes(data: bytes) -> bytes:
    """Shell and desktop files must be LF, even when git checks them out as CRLF."""
    return data.replace(b"\r\n", b"\n").replace(b"\r", b"\n")


def icon_candidates(root: Path) -> list[Path]:
    packaged = root / "packaging" / "appimage"
    return [
        packaged / "freefall-linux.png",
        packaged / "freefall-linux.svg",
        root / "favicon.svg",
        root / "docs" / "favicon.svg",
    ]


def find_icon(root: Path) -> Path | None:
    for path in icon_candidates(root):
        if path.is_file():
            return path
    return None


def icon_suffix(path: Path) -> str:
    suffix = path.suffix.lower()
    if suffix not in {".png", ".svg"}:
        raise StageError(f"{path} is not a PNG or SVG icon")
    return suffix


def solid_png(width: int, height: int, rgb: tuple[int, int, int]) -> bytes:
    """A solid RGB PNG. Stdlib only, so staging does not need Pillow."""

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    if width < 1 or height < 1:
        raise StageError("icon dimensions must be positive")
    row = b"\x00" + bytes(rgb) * width
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(row * height, 9)) + chunk(b"IEND", b"")


def mark_executable(path: Path) -> None:
    path.chmod(path.stat().st_mode | 0o755)


def relative_files(root: Path) -> list[str]:
    found: list[str] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(name for name in dirnames if name != "__pycache__")
        for name in filenames:
            found.append((Path(dirpath) / name).relative_to(root).as_posix())
    return sorted(found)


def linux_pack_command(appdir: Path) -> str:
    """The command a Linux host runs to turn this AppDir into an AppImage."""
    return f"ARCH=x86_64 appimagetool {shlex.quote(str(appdir.resolve()))} {APPIMAGE_NAME}"


def _write_unix(path: Path, data: bytes) -> None:
    path.write_bytes(unix_bytes(data))


def _stage_icon(dest: Path, icon: Path | None) -> None:
    if icon is None:
        suffix = ".svg"
        payload = unix_bytes(PLACEHOLDER_SVG.encode("utf-8"))
        dir_icon = solid_png(DIR_ICON_SIZE, DIR_ICON_SIZE, DIR_ICON_RGB)
    else:
        suffix = icon_suffix(icon)
        # The source may already be dest/freefall-linux.png or .svg. Read it
        # before replacing that path so a re-stage does not delete the icon.
        payload = icon.read_bytes()
        if suffix == ".png":
            dir_icon = payload
        else:
            dir_icon = solid_png(DIR_ICON_SIZE, DIR_ICON_SIZE, DIR_ICON_RGB)
    other = "freefall-linux.png" if suffix == ".svg" else "freefall-linux.svg"
    stale = dest / other
    if stale.is_file():
        stale.unlink()
    (dest / f"freefall-linux{suffix}").write_bytes(payload)
    (dest / ".DirIcon").write_bytes(dir_icon)


def stage_appdir(
    binary: Path,
    dest: Path,
    *,
    icon: Path | None = None,
    repo: Path | None = None,
) -> list[str]:
    """Copy ``binary`` into an AppDir at ``dest`` and return the relative file list.

    ``icon`` wins when it is passed. Otherwise an icon is taken from ``repo``
    (the Freefall checkout, by default). A placeholder is written when the
    repo has no icon.
    """
    if not binary.is_file():
        raise StageError(f"missing {binary}")
    if dest.exists() and not dest.is_dir():
        raise StageError(f"{dest} is not a directory")
    chosen = icon if icon is not None else find_icon(repo if repo is not None else repo_root())
    if chosen is not None:
        if not chosen.is_file():
            raise StageError(f"missing {chosen}")
        icon_suffix(chosen)
    staged_bin = dest / "usr" / "bin" / BINARY_NAME
    if staged_bin.exists() and binary.resolve() == staged_bin.resolve():
        raise StageError("binary is already the staged path")

    (dest / "usr" / "bin").mkdir(parents=True, exist_ok=True)
    shutil.copyfile(binary, staged_bin)
    mark_executable(staged_bin)
    _write_unix(dest / "AppRun", (packaging_dir() / "AppRun").read_bytes())
    mark_executable(dest / "AppRun")
    _write_unix(dest / "freefall-linux.desktop", (packaging_dir() / "freefall-linux.desktop").read_bytes())
    _stage_icon(dest, chosen)
    return relative_files(dest)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Stage a Freefall Linux AppDir. Does not build an AppImage.")
    parser.add_argument("binary", help="path to the freefall-linux binary to copy into usr/bin")
    parser.add_argument("-o", "--output", default="AppDir", help="AppDir directory to write (default: AppDir)")
    parser.add_argument("--icon", help="PNG or SVG icon. Default: a repo icon, or a placeholder")
    args = parser.parse_args(argv)
    binary = Path(args.binary)
    dest = Path(args.output)
    try:
        files = stage_appdir(binary, dest, icon=Path(args.icon) if args.icon else None)
    except StageError as exc:
        print(str(exc), file=sys.stderr)
        return 2
    print(f"staged {len(files)} files in {dest.resolve()}")
    for rel in files:
        print(rel)
    print("This stages an AppDir only. It does not build an AppImage.")
    print(linux_pack_command(dest))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
