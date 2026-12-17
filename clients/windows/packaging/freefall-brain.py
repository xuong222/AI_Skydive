"""Start the Freefall brain shipped next to this file.

``brain/`` is an import root that already contains the freefall package and
the dependencies the MSI copied in. A system install of the package is not
required. The Windows package ships an embeddable interpreter, and the ``.cmd``
launcher runs that ``python.exe``. freefall is imported from brain even when
PYTHONPATH points at another copy.
"""

from __future__ import annotations

import os
import site
import sys


def brain_root() -> str:
    here = os.path.dirname(os.path.abspath(__file__))
    return os.path.join(here, "brain")


def use_bundled_brain() -> str:
    """Put the installed import root ahead of PYTHONPATH and site-packages.

    Another copy of freefall on PYTHONPATH must not win. The directory is
    inserted before site.addsitedir so path hooks under brain import this
    copy, and those entries stay in front.
    """
    root = os.path.abspath(brain_root())
    root_key = os.path.normcase(root)
    prefix = root_key + os.sep

    def is_bundled(entry: str) -> bool:
        if not entry:
            return False
        key = os.path.normcase(os.path.abspath(entry))
        return key == root_key or key.startswith(prefix)

    sys.path[:] = [root] + [entry for entry in sys.path if not is_bundled(entry)]
    site.addsitedir(root)
    bundled: list[str] = []
    rest: list[str] = []
    for entry in sys.path:
        if is_bundled(entry):
            bundled.append(entry)
        else:
            rest.append(entry)
    if not bundled:
        bundled.append(root)
    sys.path[:] = bundled + rest
    return root


def main() -> int:
    root = use_bundled_brain()
    if not os.path.isfile(os.path.join(root, "freefall", "__init__.py")):
        print("freefall brain is missing from this install", file=sys.stderr)
        return 2
    from freefall.cli import main as freefall_main

    return int(freefall_main() or 0)


if __name__ == "__main__":
    raise SystemExit(main())
