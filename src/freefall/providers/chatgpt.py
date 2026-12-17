"""ChatGPT plan provider: plans through the user's own Codex CLI.

`chatgpt:` runs the Codex CLI the user already installed and signed in with
(`codex login`), in app-server mode over stdio (JSON-RPC, one JSON object per
line). People with a ChatGPT plan can then run Freefall without an API key.

What Freefall does and does not do here:

- It finds `codex` (on Windows, `codex.exe` first) in the usual install
  folders, including `%USERPROFILE%\\AppData\\Local\\OpenAI\\Codex\\bin\\<build>`,
  then absolute PATH folders (never empty, relative or current-folder entries),
  or takes an absolute `codex_bin` / FREEFALL_CODEX_BIN. The file and its folder must be owned by
  root or the user and not writable by others. On Windows there is no uid and
  stat mode bits are not an ACL, so the named file, its folder, every symlink
  or junction on that path, and the resolved target must be owned by the
  current user (owner SID). It never installs or downloads it, and every
  Codex command runs with that one path, a trimmed environment (no API keys)
  and the home or an empty folder as working folder.
- It never reads, copies or forwards the user's Codex credentials. It only
  runs the CLI, which signs in by itself; sign-in state comes from the
  protocol's `account/read` (account type and plan, no token) or from
  `codex login status`, whose output is classified and never printed.
- Codex runs locked down: the shell, apps, plugins, browser, computer use,
  image tools, sub-agents and web search are off, every configured MCP server
  is disabled for this process (the list must be read in full, and the running
  app-server must then report no MCP server on, or the provider stops), the sandbox is read-only, approvals are never
  granted, threads are ephemeral (not saved) and the working directory is an
  empty folder. The model gets exactly one tool, `freefall_commands`, which
  hands Freefall command lines back.
- Lines from that tool are yielded as plain text, so they go through the same
  LineParser, safety gate and mode (dry-run, background, drive) as every other
  provider. If Codex starts any other tool, the turn is interrupted and the
  step fails closed.

Each `stream()` call is one ephemeral thread with one turn: the brain sends a
fresh system prompt and context every turn, so no history is kept in Codex.
One app-server process is shared per event loop and binary.
"""
from __future__ import annotations

import asyncio
import atexit
import json
import os
import re
import subprocess
import sys
from collections import deque
from glob import glob
from pathlib import Path
from typing import Any, AsyncIterator, Callable, Sequence

from .. import __version__
from .base import Frame, Message, ProviderError, StreamTiming, ToolSpec

TOOL_NAME = "freefall_commands"
MAX_LINES_PER_CALL = 24
MAX_LINE_CHARS = 2000

TOOL_DESCRIPTION = (
    "Hand Freefall the next command lines to run on the user's Mac. Each string is one command in the "
    "Freefall grammar from your instructions (for example: press cmd+t, click 412 230, type \"hello\", "
    "done \"summary\"). Freefall checks every line with its safety gate before anything happens."
)
TOOL_SPEC: dict[str, Any] = {
    "type": "function",
    "name": TOOL_NAME,
    "description": TOOL_DESCRIPTION,
    "inputSchema": {
        "type": "object",
        "properties": {
            "lines": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "maxItems": MAX_LINES_PER_CALL,
                "description": "Command lines, in order, one command per string.",
            }
        },
        "required": ["lines"],
        "additionalProperties": False,
    },
}

TOOL_PREAMBLE = (
    "You are running inside Freefall through the Codex CLI. You have exactly one tool, "
    f"{TOOL_NAME}. Deliver this turn's command lines by calling {TOOL_NAME} once with all of them, "
    "then end your turn. Do not write the commands as chat text and do not use any other tool.\n\n"
)

# Codex features turned off for the Freefall process, when this Codex version
# has them (an unknown `--disable` name makes Codex refuse to start).
DISABLE_FEATURES = (
    "shell_tool", "unified_exec", "apps", "plugins", "browser_use", "browser_use_external", "computer_use",
    "in_app_browser", "image_generation", "view_image", "multi_agent", "multi_agent_v2", "memories", "hooks",
    "goals", "sleep_tool", "tool_suggest", "web_search_request", "web_search_cached", "standalone_web_search",
    "skill_mcp_dependency_install", "request_permissions_tool",
)
# Fail closed: refuse to run a Codex that cannot turn these off.
REQUIRED_DISABLED = ("shell_tool",)
# Thread items a Freefall turn may contain. Anything else means Codex used a
# tool it should not have: the turn is interrupted and the step fails.
ALLOWED_ITEMS = {"userMessage", "agentMessage", "reasoning", "plan", "dynamicToolCall", "contextCompaction"}
_BARE_KEY = re.compile(r"^[A-Za-z0-9_-]+$")
_V1_APPROVALS = {"execCommandApproval", "applyPatchApproval"}
_V2_APPROVALS = {"item/commandExecution/requestApproval", "item/fileChange/requestApproval"}

SIGN_IN_HINT = "Run `codex login` in Terminal and choose Sign in with ChatGPT."
INSTALL_HINT = ("Freefall could not find a trusted Codex CLI. Install it yourself (see developers.openai.com/codex), "
                "run `codex login`, or set codex_bin / FREEFALL_CODEX_BIN to its absolute path.")
NOT_OWNED_HINT = (
    "Freefall will not run this Codex CLI because your user account does not own the file or its folder. "
    "Install Codex yourself (see developers.openai.com/codex), or set codex_bin / FREEFALL_CODEX_BIN "
    "to an absolute path you own."
)
_OWNERSHIP_UNAVAILABLE = (
    "Freefall could not find a trusted Codex CLI because file ownership checks "
    "are unavailable on this platform. Choose another provider."
)


# ------------------------------------------------------------------ finding the CLI
# Groups whose members can already act as root (macOS): a folder they may write
# to is as trusted as a root-owned one. Homebrew's /opt/homebrew/bin is admin-writable.
_TRUSTED_GIDS = {0, 80}  # wheel, admin
_SYSTEM_PATH = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]


def _cli_names() -> tuple[str, ...]:
    """File names to try in one folder. Windows installs `codex.exe`; a bare
    `codex` is still accepted so an explicit layout without the suffix works."""
    if sys.platform == "win32":
        return ("codex.exe", "codex")
    return ("codex",)


def _windows_codex_dirs(home: Path) -> list[str]:
    """Windows Codex app builds, newest first, then the bin folder and npm's folder.

    The desktop install puts `codex.exe` in
    `%USERPROFILE%\\AppData\\Local\\OpenAI\\Codex\\bin\\<build>\\`. A `.cmd`
    shim in the npm folder is not launched from here: CreateProcess cannot
    run a batch file, and this code does not go through `shell=True`.
    """
    if sys.platform != "win32":
        return []
    out: list[str] = []
    base = home / "AppData" / "Local" / "OpenAI" / "Codex" / "bin"

    def mtime(path: Path) -> float:
        try:
            return path.stat().st_mtime
        except OSError:
            return 0.0

    try:
        versions = [p for p in base.iterdir() if p.is_dir()]
    except OSError:
        versions = []
    versions.sort(key=mtime, reverse=True)
    out.extend(str(p) for p in versions)
    out.append(str(base))
    out.append(str(home / "AppData" / "Roaming" / "npm"))
    return out


def _candidate_dirs(home: Path) -> list[str]:
    """Where `codex` usually lives. Searched before PATH, so an earlier PATH
    folder cannot shadow a normal install."""
    dirs = [str(home / ".local/bin"), "/opt/homebrew/bin", "/usr/local/bin", str(home / ".npm-global/bin"),
            str(home / ".bun/bin"), str(home / ".volta/bin"), str(home / ".cargo/bin")]
    dirs += sorted(glob(str(home / ".nvm/versions/node/*/bin")), reverse=True)
    dirs += _windows_codex_dirs(home)
    return dirs


def ownership_issue() -> str | None:
    """A message when this platform cannot tell who owns a file, else None.

    POSIX has a uid. Windows compares the owner SID with the current user.
    Anything else stays refused: a path we cannot check is not trusted.
    """
    if sys.platform == "win32" or hasattr(os, "getuid"):
        return None
    return _OWNERSHIP_UNAVAILABLE


def owner_is_trusted(owner: int | str | None, current: int | str | None) -> bool:
    """Whether `owner` may supply the Codex CLI for the process identity `current`.

    POSIX uids: root (0) or this process. Windows SID strings: an exact match
    with the current user. A missing identity, or a uid mixed with a SID, is
    refused. Mode bits are a separate POSIX check in `_safe_owner`.
    """
    if isinstance(owner, bool) or isinstance(current, bool):
        return False  # bool is an int subclass, and it is not a uid
    if isinstance(owner, int) and isinstance(current, int):
        return owner in (0, current)
    if isinstance(owner, str) and isinstance(current, str):
        return bool(owner) and owner == current
    return False


def _security_apis():
    """advapi32/kernel32 with the calls that read an owner SID. Loaded once.

    ctypes only: no shell, and nothing here runs until a Windows check asks.
    """
    ready = getattr(_security_apis, "ready", None)
    if ready:
        return ready
    import ctypes
    from ctypes import wintypes

    adv = ctypes.WinDLL("advapi32", use_last_error=True)
    kern = ctypes.WinDLL("kernel32", use_last_error=True)
    adv.GetNamedSecurityInfoW.argtypes = [
        wintypes.LPCWSTR, ctypes.c_int, wintypes.DWORD,
        ctypes.POINTER(ctypes.c_void_p), ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(ctypes.c_void_p), ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(ctypes.c_void_p),
    ]
    adv.GetNamedSecurityInfoW.restype = wintypes.DWORD
    adv.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
    adv.ConvertSidToStringSidW.restype = wintypes.BOOL
    adv.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
    adv.OpenProcessToken.restype = wintypes.BOOL
    adv.GetTokenInformation.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD),
    ]
    adv.GetTokenInformation.restype = wintypes.BOOL
    kern.LocalFree.argtypes = [ctypes.c_void_p]
    kern.LocalFree.restype = ctypes.c_void_p
    kern.CloseHandle.argtypes = [wintypes.HANDLE]
    kern.CloseHandle.restype = wintypes.BOOL
    kern.GetCurrentProcess.restype = wintypes.HANDLE

    class _SidAndAttributes(ctypes.Structure):
        _fields_ = [("Sid", ctypes.c_void_p), ("Attributes", wintypes.DWORD)]

    class _TokenUser(ctypes.Structure):
        _fields_ = [("User", _SidAndAttributes)]

    def sid_string(sid) -> str | None:
        raw = ctypes.c_void_p()
        if not sid or not adv.ConvertSidToStringSidW(sid, ctypes.byref(raw)) or not raw.value:
            return None
        try:
            return ctypes.wstring_at(raw.value)
        finally:
            kern.LocalFree(raw)

    ready = (adv, kern, _TokenUser, sid_string)
    _security_apis.ready = ready
    return ready


def _owner_sid(path: Path) -> str | None:
    """Owner SID of the final object at `path`, or None when Windows cannot report it.

    A symlink or junction at the end of the path is not followed: the SID is
    the link's, not the target's. Links earlier in the path are traversed to
    reach that object, so callers check those links too. A missing file or an
    unreadable security descriptor is None, which the trust check refuses.
    """
    try:
        adv, kern, _token_user, sid_string = _security_apis()
        import ctypes
        owner = ctypes.c_void_p()
        descriptor = ctypes.c_void_p()
        # SE_FILE_OBJECT = 1, OWNER_SECURITY_INFORMATION = 1.
        status = adv.GetNamedSecurityInfoW(
            os.fspath(path), 1, 1, ctypes.byref(owner), None, None, None, ctypes.byref(descriptor),
        )
        if status != 0 or not owner.value:
            if descriptor.value:
                kern.LocalFree(descriptor)
            return None
        try:
            return sid_string(owner)
        finally:
            kern.LocalFree(descriptor)
    except OSError:
        return None


def _current_sid() -> str | None:
    """SID of the user this process is running as, or None."""
    try:
        adv, kern, token_user, sid_string = _security_apis()
        import ctypes
        from ctypes import wintypes
        token = wintypes.HANDLE()
        # TOKEN_QUERY = 0x0008, TokenUser = 1.
        if not adv.OpenProcessToken(kern.GetCurrentProcess(), 0x0008, ctypes.byref(token)):
            return None
        try:
            needed = wintypes.DWORD(0)
            adv.GetTokenInformation(token, 1, None, 0, ctypes.byref(needed))
            if not needed.value:
                return None
            buf = ctypes.create_string_buffer(needed.value)
            if not adv.GetTokenInformation(token, 1, buf, needed.value, ctypes.byref(needed)):
                return None
            user = ctypes.cast(buf, ctypes.POINTER(token_user)).contents
            return sid_string(user.User.Sid)
        finally:
            kern.CloseHandle(token)
    except OSError:
        return None


# FILE_ATTRIBUTE_REPARSE_POINT. A symlink or junction has its own owner, which
# is not the owner of the directory it points at.
_FILE_ATTRIBUTE_REPARSE_POINT = 0x400


def _reparse_points(path: Path) -> list[Path]:
    """Symlinks and junctions at `path` or on a parent of `path`.

    An ancestor that cannot be classified is included so the owner check fails
    closed instead of skipping a link.
    """
    found: list[Path] = []
    for item in (path, *path.parents):
        try:
            flags = getattr(os.lstat(item), "st_file_attributes", 0) or 0
        except OSError:
            found.append(item)
            continue
        if flags & _FILE_ATTRIBUTE_REPARSE_POINT:
            found.append(item)
    return found


def _windows_owned(path: Path) -> bool:
    """True when this user owns `path` and the place a link there resolves to.

    `GetNamedSecurityInfo` reports the link, not the target. Trusting the link
    alone would accept a junction this user owns that points at a folder they
    do not. Trusting only the target would accept a link someone else owns.
    """
    current = _current_sid()
    if not owner_is_trusted(_owner_sid(path), current):
        return False
    for link in _reparse_points(path):
        if link != path and not owner_is_trusted(_owner_sid(link), current):
            return False
    try:
        real = path.resolve(strict=True)
    except (OSError, RuntimeError):
        return False
    if real != path and not owner_is_trusted(_owner_sid(real), current):
        return False
    return True


def _safe_owner(path: Path) -> bool:
    """Owned by root or this user, not writable by others (or by a group that is not wheel/admin).

    Windows `stat` reports uid 0 and mode 0666 for an ordinary file, so those
    bits are not an ownership check. There the owner SID of this object, of
    every symlink or junction above it, and of the resolved target must be the
    current user's SID. POSIX keeps the uid and mode-bit rule unchanged.
    """
    if ownership_issue():
        return False
    if sys.platform == "win32":
        return _windows_owned(path)
    try:
        st = path.stat()
    except OSError:
        return False
    if not owner_is_trusted(st.st_uid, os.getuid()) or st.st_mode & 0o002:
        return False
    return not (st.st_mode & 0o020) or st.st_gid in _TRUSTED_GIDS


def _ownership_targets(p: Path, real: Path) -> set[Path]:
    """Objects that must be trusted before `p` may be run.

    POSIX checks the folder, the resolved file, and the resolved folder.
    Windows also checks `p` itself. Resolving a symlink would hide the link,
    and that link has an owner of its own.
    """
    targets = {p.parent, real, real.parent}
    if sys.platform == "win32":
        targets.add(p)
    return targets


def trusted_executable(path: str | Path) -> str | None:
    """`path` itself (absolute, unresolved) when it is an executable file that
    nobody but root, admins or this user can replace: the file, its folder,
    and the file and folder a symlink points to. On Windows the named path is
    checked too, because a symlink's owner is not the target's, and "this
    user" is the process's owner SID. Else None."""
    p = Path(path)
    if not p.is_absolute():
        return None
    try:
        real = p.resolve(strict=True)
    except (OSError, RuntimeError):
        return None
    if not real.is_file() or not os.access(real, os.X_OK):
        return None
    if all(_safe_owner(x) for x in _ownership_targets(p, real)):
        return str(p)
    return None


def _explicit_codex(config: Any, env: dict[str, str]) -> str:
    return (getattr(config, "codex_bin", "") or env.get("FREEFALL_CODEX_BIN") or "").strip()


def not_owned_message(config: Any = None, env: dict[str, str] | None = None) -> str | None:
    """Actionable refusal when an explicit Codex path exists but this user does not own it.

    None when the platform cannot check, the path is missing or relative, the
    path is trusted, or it failed a POSIX mode-bit check (that case keeps the
    install hint). Windows has no mode bits that mean "others can write".
    """
    if sys.platform != "win32" or ownership_issue():
        return None
    env = os.environ if env is None else env
    explicit = _explicit_codex(config, env)
    if not explicit:
        return None
    path = os.path.expanduser(explicit)
    if not os.path.isabs(path):
        return None
    p = Path(path)
    try:
        real = p.resolve(strict=True)
    except (OSError, RuntimeError):
        return None
    if not real.is_file() or trusted_executable(p):
        return None
    if any(not _safe_owner(item) for item in _ownership_targets(p, real)):
        return NOT_OWNED_HINT
    return None


def _path_dirs(env: dict[str, str]) -> list[str]:
    """PATH folders that may be searched: absolute only, never empty, relative or the current folder."""
    try:
        cwd = os.path.realpath(os.getcwd())
    except OSError:
        cwd = None
    out = []
    for entry in env.get("PATH", "").split(os.pathsep):
        if not entry or not os.path.isabs(entry) or os.path.realpath(entry) == cwd:
            continue
        out.append(entry)
    return out


def find_codex(config: Any = None, env: dict[str, str] | None = None, home: Path | None = None) -> str | None:
    """Absolute path to the user's Codex CLI, or None. Looks only; never installs.

    An explicit `codex_bin` / FREEFALL_CODEX_BIN must be an absolute path to
    a trusted executable, and nothing else is tried. Otherwise the usual install
    folders come first, then absolute PATH folders (empty, relative and
    current-folder entries are skipped). Every candidate must pass
    `trusted_executable`. On Windows that is the owner-SID check, and it does
    not need `os.getuid`. Callers keep the returned path and use it for every
    Codex command they run."""
    if ownership_issue():
        return None
    env = os.environ if env is None else env
    explicit = _explicit_codex(config, env)
    if explicit:
        p = os.path.expanduser(explicit)
        return trusted_executable(p) if os.path.isabs(p) else None
    seen: set[str] = set()
    for folder in [*_candidate_dirs(home or Path.home()), *_path_dirs(env)]:
        if folder in seen or not _safe_owner(Path(folder)):
            continue
        seen.add(folder)
        for name in _cli_names():
            found = trusted_executable(os.path.join(folder, name))
            if found:
                return found
    return None


# Environment the Codex CLI gets: what it needs to run and reach the network,
# never the brain's API keys (OPENAI_API_KEY and friends) or anything else.
_ENV_KEEP = {"HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "TERM", "CODEX_HOME", "SSL_CERT_FILE",
             "SSL_CERT_DIR", "HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "ALL_PROXY", "https_proxy", "http_proxy",
             "no_proxy", "all_proxy", "__CF_USER_TEXT_ENCODING"}


def child_env(codex: str, env: dict[str, str] | None = None, home: Path | None = None) -> dict[str, str]:
    """A trimmed environment for Codex. PATH holds only trusted folders: where
    `codex` was found, where it really lives (an npm install runs
    `#!/usr/bin/env node`), the usual install folders and the system ones."""
    env = os.environ if env is None else env
    out = {k: v for k, v in env.items() if k in _ENV_KEEP or k.startswith("LC_")}
    folders = [os.path.dirname(codex), os.path.dirname(os.path.realpath(codex)),
               *_candidate_dirs(home or Path.home()), *_SYSTEM_PATH]
    path: list[str] = []
    for f in folders:
        if f not in path and os.path.isdir(f) and _safe_owner(Path(f)):
            path.append(f)
    out["PATH"] = os.pathsep.join(path)
    return out


def _popen_kwargs() -> dict[str, int]:
    """Hide the console window when the parent is not a console app.

    Stdio is piped or discarded, so the child does not need its own console.
    `shell=True` is never used: arguments stay a list.
    """
    if sys.platform != "win32":
        return {}
    return {"creationflags": subprocess.CREATE_NO_WINDOW}


def _run(argv: list[str], timeout: float = 15) -> subprocess.CompletedProcess | None:
    """Run a Codex CLI command: trimmed environment, home folder as the working
    folder (no project config from wherever the brain was started).

    Codex writes UTF-8. On a Chinese Windows locale, `text=True` decodes with
    GBK and a non-GBK byte makes the reader thread drop the whole stdout, so
    `mcp list --json` looks empty and the launch fails closed."""
    try:
        return subprocess.run(
            argv, capture_output=True, text=True, encoding="utf-8", errors="strict",
            timeout=timeout, stdin=subprocess.DEVNULL, env=child_env(argv[0]), cwd=str(Path.home()),
            **_popen_kwargs(),
        )
    except (OSError, subprocess.SubprocessError, UnicodeError):
        return None


def login_status(codex: str, run: Callable[..., Any] = _run) -> str:
    """"chatgpt", "api-key", "signed-out" or "unknown". Runs `codex login status`
    and classifies its words; the output itself is never returned or printed."""
    r = run([codex, "login", "status"])
    if r is None:
        return "unknown"
    text = f"{r.stdout or ''}\n{r.stderr or ''}".lower()
    if r.returncode != 0 or "not logged in" in text:
        return "signed-out"
    if "chatgpt" in text:
        return "chatgpt"
    if "api key" in text:
        return "api-key"
    return "unknown"


def available_features(codex: str, run: Callable[..., Any] = _run) -> set[str]:
    r = run([codex, "features", "list"])
    if r is None or r.returncode != 0:
        return set()
    return {line.split()[0] for line in r.stdout.splitlines() if line.strip()}


MCP_LIST_FAILED = "could not list Codex MCP servers, so Freefall cannot turn them off"


def mcp_server_names(codex: str, run: Callable[..., Any] = _run, flags: Sequence[str] = ()) -> list[str] | None:
    """Names of every MCP server in the user's Codex config (only the names are
    kept), or None when the list cannot be read completely. `flags` are the
    app-server's `--disable` flags: with plugins off, plugin servers are gone,
    and an override for a server Codex does not have makes it refuse to start."""
    r = run([codex, *flags, "mcp", "list", "--json"])
    if r is None or r.returncode != 0:
        return None
    try:
        data = json.loads(r.stdout)
    except (TypeError, ValueError):
        return None
    if not isinstance(data, list):
        return None
    names = []
    for s in data:
        if not isinstance(s, dict) or not isinstance(s.get("name"), str) or not s["name"]:
            return None  # an entry we cannot name is a server we cannot turn off
        names.append(s["name"])
    return names


def launch_argv(codex: str, run: Callable[..., Any] = _run) -> list[str]:
    """The locked-down `codex app-server` command line. Raises ProviderError when
    this Codex cannot be locked down (fail closed)."""
    features = available_features(codex, run)
    missing = [f for f in REQUIRED_DISABLED if f not in features]
    if missing:
        raise ProviderError(f"this Codex CLI cannot turn off {', '.join(missing)}, so Freefall will not run it. "
                            "Update Codex (`codex --version`) and try again.")
    flags = [x for f in DISABLE_FEATURES if f in features for x in ("--disable", f)]
    names = mcp_server_names(codex, run, flags)
    if names is None:
        raise ProviderError(MCP_LIST_FAILED)
    argv = [codex, "app-server", *flags, "-c", 'web_search="disabled"']
    for name in names:  # every server, also those already off: the override is what we can prove
        if not _BARE_KEY.match(name):
            raise ProviderError(f"cannot turn off the Codex MCP server {name!r} for Freefall; rename or disable "
                                "it in ~/.codex/config.toml")
        argv += ["-c", f"mcp_servers.{name}.enabled=false"]
    return argv


def disabled_mcp_servers(argv: Sequence[str]) -> set[str]:
    """The MCP server names `launch_argv` turned off."""
    return {a[len("mcp_servers."):-len(".enabled=false")] for a in argv
            if a.startswith("mcp_servers.") and a.endswith(".enabled=false")}


async def verify_no_mcp(client: "CodexClient", disabled: set[str]) -> None:
    """Ask the running app-server which MCP servers it has. Every one must be a
    server Freefall turned off, with no tools. Anything else, or no answer,
    stops the provider before any thread starts (fail closed)."""
    cursor = None
    for _ in range(50):
        params: dict[str, Any] = {"detail": "toolsAndAuthOnly"}
        if cursor:
            params["cursor"] = cursor
        try:
            page = await client.request("mcpServerStatus/list", params, timeout=30)
        except ProviderError as exc:
            raise ProviderError(f"could not confirm that Codex MCP servers are off ({exc}), so Freefall will not "
                                "use this Codex") from exc
        data = page.get("data") if isinstance(page, dict) else None
        if not isinstance(data, list):
            raise ProviderError("could not confirm that Codex MCP servers are off (unexpected answer)")
        for server in data:
            name = server.get("name") if isinstance(server, dict) else None
            if name not in disabled or server.get("tools"):
                raise ProviderError(f"the Codex MCP server {name!r} is still on, so Freefall will not use this Codex. "
                                    "Disable it in ~/.codex/config.toml")
        cursor = page.get("nextCursor")
        if not cursor:
            return
    raise ProviderError("could not confirm that Codex MCP servers are off (too many pages)")


# ---------------------------------------------------------------------- transport
class Transport:
    """One JSON-RPC peer: newline-delimited JSON objects."""

    async def send(self, msg: dict) -> None:
        raise NotImplementedError

    async def recv(self) -> dict | None:
        """Next message, or None when the peer is gone."""
        raise NotImplementedError

    async def close(self) -> None:
        raise NotImplementedError

    def stderr_tail(self) -> str:
        return ""


_LIVE_PIDS: set[int] = set()


@atexit.register
def _kill_leftovers() -> None:
    for pid in list(_LIVE_PIDS):
        try:
            os.kill(pid, 15)
        except OSError:
            pass


class ProcessTransport(Transport):
    """Runs the Codex CLI as a child process and speaks JSON-RPC on its stdio."""

    def __init__(self, argv: list[str], cwd: str | None = None, env: dict[str, str] | None = None):
        self.argv, self.cwd = argv, cwd
        self.env = child_env(argv[0]) if env is None else env
        self.proc: asyncio.subprocess.Process | None = None
        self._err: deque[str] = deque(maxlen=20)
        self._err_task: asyncio.Task | None = None

    async def start(self) -> None:
        try:
            self.proc = await asyncio.create_subprocess_exec(
                *self.argv, cwd=self.cwd, env=self.env, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE, limit=32 * 1024 * 1024, **_popen_kwargs(),
            )
        except (OSError, NotImplementedError) as exc:
            raise ProviderError(f"could not start the Codex CLI ({getattr(exc, 'strerror', None) or exc})") from exc
        _LIVE_PIDS.add(self.proc.pid)
        self._err_task = asyncio.create_task(self._drain_stderr())

    async def _drain_stderr(self) -> None:
        assert self.proc and self.proc.stderr
        while line := await self.proc.stderr.readline():
            self._err.append(line.decode("utf-8", "replace").rstrip())

    def stderr_tail(self) -> str:
        return " | ".join(list(self._err)[-3:])[-400:]

    async def send(self, msg: dict) -> None:
        if not self.proc or not self.proc.stdin or self.proc.stdin.is_closing():
            raise ProviderError("the Codex CLI is not running")
        self.proc.stdin.write((json.dumps(msg, separators=(",", ":")) + "\n").encode())
        try:
            await self.proc.stdin.drain()
        except (BrokenPipeError, ConnectionResetError) as exc:
            raise ProviderError("the Codex CLI closed its input") from exc

    async def recv(self) -> dict | None:
        assert self.proc and self.proc.stdout
        while True:
            try:
                line = await self.proc.stdout.readline()
            except (ValueError, asyncio.LimitOverrunError):
                continue  # an oversized line: skip it rather than stall
            if not line:
                return None
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if isinstance(msg, dict):
                return msg

    async def close(self) -> None:
        p = self.proc
        if p is None:
            return
        try:
            if p.returncode is None:
                try:
                    if p.stdin and not p.stdin.is_closing():
                        p.stdin.close()
                except OSError:
                    pass
                try:
                    await asyncio.wait_for(p.wait(), 2)
                except (asyncio.TimeoutError, ProcessLookupError, OSError):
                    pass
        finally:
            # Cancellation during the wait used to skip kill() and leave Codex running.
            try:
                if p.returncode is None:
                    try:
                        p.kill()
                    except ProcessLookupError:
                        pass
                    try:
                        await p.wait()
                    except (ProcessLookupError, OSError):
                        pass
            finally:
                _LIVE_PIDS.discard(p.pid)
                if self._err_task:
                    self._err_task.cancel()
                    self._err_task = None


# ------------------------------------------------------------------ JSON-RPC client
class CodexClient:
    """JSON-RPC client for `codex app-server`. Routes server requests and
    notifications to the thread they belong to."""

    def __init__(self, transport: Transport):
        self.t = transport
        self._next = 0
        self._pending: dict[Any, asyncio.Future] = {}
        self._threads: dict[str, asyncio.Queue] = {}
        self._reader: asyncio.Task | None = None
        self.closed = False
        self.account: dict | None = None
        self.loop = asyncio.get_running_loop()

    async def start(self) -> None:
        self._reader = asyncio.create_task(self._read_loop())
        await self.request("initialize", {
            "clientInfo": {"name": "freefall", "title": "Freefall", "version": __version__},
            "capabilities": {"experimentalApi": True},  # needed for dynamicTools
        }, timeout=30)
        await self.t.send({"method": "initialized"})
        acct = await self.request("account/read", {}, timeout=30)
        self.account = acct.get("account") if isinstance(acct, dict) else None

    async def _read_loop(self) -> None:
        try:
            while (msg := await self.t.recv()) is not None:
                if "method" in msg:
                    tid = (msg.get("params") or {}).get("threadId") if isinstance(msg.get("params"), dict) else None
                    q = self._threads.get(tid) if tid else None
                    if q is not None:
                        q.put_nowait(msg)
                    elif "id" in msg:  # a server request for no thread we run: refuse it
                        await self._refuse(msg)
                elif "id" in msg:
                    fut = self._pending.pop(msg["id"], None)
                    if fut and not fut.done():
                        fut.set_result(msg)
        except ProviderError:
            pass
        finally:
            self.closed = True
            gone = ProviderError("the Codex CLI stopped" + (f": {self.t.stderr_tail()}" if self.t.stderr_tail() else ""))
            for fut in self._pending.values():
                if not fut.done():
                    fut.set_exception(gone)
            self._pending.clear()
            for q in self._threads.values():
                q.put_nowait(None)

    async def _refuse(self, msg: dict) -> None:
        await self.reply(msg, error={"code": -32601, "message": "not supported by Freefall"})

    async def request(self, method: str, params: dict, timeout: float = 60) -> Any:
        if self.closed:
            raise ProviderError("the Codex CLI is not running")
        self._next += 1
        rid = self._next
        fut = asyncio.get_running_loop().create_future()
        self._pending[rid] = fut
        await self.t.send({"method": method, "id": rid, "params": params})
        try:
            msg = await asyncio.wait_for(fut, timeout)
        except asyncio.TimeoutError as exc:
            self._pending.pop(rid, None)
            raise ProviderError(f"the Codex CLI did not answer {method} in {timeout:.0f} s") from exc
        if "error" in msg:
            err = msg["error"] if isinstance(msg["error"], dict) else {}
            raise ProviderError(f"Codex {method} failed: {str(err.get('message') or 'error')[:200]}")
        return msg.get("result")

    async def reply(self, request: dict, result: Any = None, error: dict | None = None) -> None:
        body: dict[str, Any] = {"id": request["id"]}
        body.update({"error": error} if error is not None else {"result": result})
        try:
            await self.t.send(body)
        except ProviderError:
            pass

    def subscribe(self, thread_id: str) -> asyncio.Queue:
        q: asyncio.Queue = asyncio.Queue()
        self._threads[thread_id] = q
        if self.closed:
            q.put_nowait(None)
        return q

    def unsubscribe(self, thread_id: str) -> None:
        self._threads.pop(thread_id, None)

    async def close(self) -> None:
        self.closed = True
        await self.t.close()
        if self._reader:
            self._reader.cancel()


# One app-server per command line, on the event loop that started it.
_CLIENTS: dict[tuple[str, ...], CodexClient] = {}
_LOCKS: dict[tuple[str, ...], tuple[asyncio.AbstractEventLoop, asyncio.Lock]] = {}


async def shared_client(argv: list[str], cwd: str | None,
                        transport_factory: Callable[[list[str], str | None], Transport] | None = None) -> CodexClient:
    loop = asyncio.get_running_loop()
    key = tuple(argv)
    if key not in _LOCKS or _LOCKS[key][0] is not loop:
        _LOCKS[key] = (loop, asyncio.Lock())
    async with _LOCKS[key][1]:
        client = _CLIENTS.get(key)
        if client is not None and not client.closed and client.loop is loop:
            return client
        if transport_factory is not None:
            transport = transport_factory(argv, cwd)
        else:
            transport = ProcessTransport(argv, cwd)
        if hasattr(transport, "start"):
            await transport.start()
        client = CodexClient(transport)
        try:
            await client.start()
            await verify_no_mcp(client, disabled_mcp_servers(argv))
        except BaseException:
            await client.close()
            raise
        _CLIENTS[key] = client
        return client


async def close_all() -> None:
    """Stop every app-server this process started (tests, shutdown)."""
    for key, client in list(_CLIENTS.items()):
        _CLIENTS.pop(key, None)
        await client.close()
    _LOCKS.clear()


# ------------------------------------------------------------------------ provider
def split_lines(raw: Any) -> list[str]:
    """Tool arguments -> clean command lines (strings only, no blank lines, capped)."""
    items = raw.get("lines") if isinstance(raw, dict) else raw
    if isinstance(items, str):
        items = [items]
    if not isinstance(items, list):
        return []
    out: list[str] = []
    for item in items[:MAX_LINES_PER_CALL]:
        if not isinstance(item, str):
            continue
        for line in item.replace("\r", "\n").split("\n"):
            line = line.strip()
            if line:
                out.append(line[:MAX_LINE_CHARS])
    return out[:MAX_LINES_PER_CALL]


def build_input(messages: Sequence[Message], images: Sequence[Frame]) -> tuple[str, list[dict]]:
    """(instructions, turn input). Images go inline as data URLs, never to disk."""
    system = "\n\n".join(m.content for m in messages if m.role == "system" and m.content)
    convo = [m for m in messages if m.role != "system" and m.content]
    if len(convo) == 1:
        text = convo[0].content
    else:
        text = "\n\n".join(f"[{m.role}]\n{m.content}" for m in convo)
    items: list[dict] = [{"type": "image", "url": f.data_url()} for f in images]
    items.append({"type": "text", "text": text or "Look at the screen and choose the next commands.",
                  "text_elements": []})
    return TOOL_PREAMBLE + system, items


class ChatGPTProvider:
    """Plans with the user's ChatGPT plan through their own Codex CLI."""

    supports_images = True
    supports_audio_in = False
    coordinate_space = "pixels"

    def __init__(self, model: str = "", *, codex_bin: str | None = None, workdir: str | None = None,
                 effort: str = "low", argv: list[str] | None = None,
                 transport_factory: Callable[[list[str], str | None], Transport] | None = None,
                 turn_timeout_s: float = 90.0, refusal: str | None = None):
        self.model = "" if model in ("", "default") else model
        self.name = f"chatgpt:{self.model or 'default'}"
        self.codex_bin = codex_bin
        self.workdir = workdir
        self.effort = effort
        self._argv = argv
        self._factory = transport_factory
        self.turn_timeout_s = turn_timeout_s
        self.refusal = refusal
        self.timing = StreamTiming()

    def _launch(self) -> list[str]:
        if self._argv is None:
            if not self.codex_bin:
                raise ProviderError(self.refusal or ownership_issue() or INSTALL_HINT)
            self._argv = launch_argv(self.codex_bin)
        return self._argv

    async def _client(self) -> CodexClient:
        argv = await asyncio.to_thread(self._launch) if self._argv is None else self._argv
        if self.workdir:
            Path(self.workdir).mkdir(mode=0o700, parents=True, exist_ok=True)
        client = await shared_client(argv, self.workdir, self._factory)
        if not client.account:
            raise ProviderError(f"the Codex CLI is not signed in. {SIGN_IN_HINT}")
        return client

    def _thread_params(self, instructions: str) -> dict:
        p: dict[str, Any] = {
            "baseInstructions": instructions,
            "sandbox": "read-only",
            "approvalPolicy": "never",
            "ephemeral": True,
            "dynamicTools": [TOOL_SPEC],
            "config": {"web_search": "disabled"},
            "serviceName": "freefall",
        }
        if self.workdir:
            p["cwd"] = self.workdir
        if self.model:
            p["model"] = self.model
        return p

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        self.timing = StreamTiming()
        client = await self._client()
        instructions, items = build_input(messages, images)
        started = await client.request("thread/start", self._thread_params(instructions))
        thread_id = str(((started or {}).get("thread") or {}).get("id") or "")
        if not thread_id:
            raise ProviderError("Codex thread/start returned no thread id")
        queue = client.subscribe(thread_id)
        turn_id = ""
        finished = False
        sent_lines = 0
        text: list[str] = []
        try:
            turn_params: dict[str, Any] = {"threadId": thread_id, "input": items}
            if self.effort:
                turn_params["effort"] = self.effort
            turn = await client.request("turn/start", turn_params)
            turn_id = str(((turn or {}).get("turn") or {}).get("id") or "")
            self.timing.mark_headers()
            # A deadline per read, not asyncio.timeout(): that would span the
            # yields below and could cancel the brain's own task.
            deadline = asyncio.get_running_loop().time() + self.turn_timeout_s
            while True:
                left = deadline - asyncio.get_running_loop().time()
                if left <= 0:
                    raise TimeoutError
                msg = await asyncio.wait_for(queue.get(), left)
                if msg is None:
                    raise ProviderError("the Codex CLI stopped mid-turn"
                                        + (f": {client.t.stderr_tail()}" if client.t.stderr_tail() else ""))
                method = msg.get("method")
                params = msg.get("params") or {}
                if "id" in msg:  # a request from Codex
                    if method == "item/tool/call" and params.get("tool") == TOOL_NAME and not params.get("namespace"):
                        lines = split_lines(params.get("arguments"))
                        await client.reply(msg, {"success": True, "contentItems": [{
                            "type": "inputText",
                            "text": f"Freefall received {len(lines)} line(s). Each one goes through its safety "
                                    "gate; you will see the result in the next screenshot. End your turn now.",
                        }]})
                        for line in lines:
                            self.timing.mark_token()
                            sent_lines += 1
                            yield line + "\n"
                        continue
                    await self._deny(client, msg)
                    raise ProviderError(f"Codex asked for {method or 'a tool'}, which Freefall does not allow; "
                                        "the step was stopped")
                if method == "item/started":
                    kind = (params.get("item") or {}).get("type")
                    tool = (params.get("item") or {}).get("tool")
                    if kind not in ALLOWED_ITEMS or (kind == "dynamicToolCall" and tool != TOOL_NAME):
                        raise ProviderError(f"Codex started a {kind} step, which Freefall does not allow; "
                                            "the step was stopped")
                elif method == "item/agentMessage/delta":
                    text.append(str(params.get("delta") or ""))
                elif method == "thread/tokenUsage/updated":
                    last = ((params.get("tokenUsage") or {}).get("last") or {})
                    self.timing.input_tokens = last.get("inputTokens", self.timing.input_tokens)
                    self.timing.output_tokens = last.get("outputTokens", self.timing.output_tokens)
                elif method == "error" and not params.get("willRetry"):
                    err = params.get("error") or {}
                    raise ProviderError(f"Codex error: {str(err.get('message') or 'unknown')[:200]}")
                elif method == "turn/completed":
                    finished = True
                    t = params.get("turn") or {}
                    if t.get("status") == "failed":
                        err = t.get("error") or {}
                        raise ProviderError(f"Codex turn failed: {str(err.get('message') or 'unknown')[:200]}")
                    break
            if not sent_lines and "".join(text).strip():
                # The model wrote its lines as chat text: the parser and the
                # safety gate decide what they are, as for any text provider.
                self.timing.mark_token()
                yield "".join(text).strip() + "\n"
        except TimeoutError as exc:
            raise ProviderError(f"the Codex turn took longer than {self.turn_timeout_s:.0f} s") from exc
        finally:
            client.unsubscribe(thread_id)
            if turn_id and not finished and not client.closed:
                # Stopped (Esc twice, a new utterance, an error): stop Codex too.
                # Fire and forget, so cancellation is never held up.
                try:
                    task = asyncio.ensure_future(client.request(
                        "turn/interrupt", {"threadId": thread_id, "turnId": turn_id}, timeout=5))
                    task.add_done_callback(lambda t: t.cancelled() or t.exception())
                except RuntimeError:
                    pass  # the event loop is already shutting down
            self.timing.mark_done()

    @staticmethod
    async def _deny(client: CodexClient, msg: dict) -> None:
        method = msg.get("method")
        if method in _V2_APPROVALS:
            await client.reply(msg, {"decision": "cancel"})
        elif method in _V1_APPROVALS:
            await client.reply(msg, {"decision": "abort"})
        else:
            await client.reply(msg, error={"code": -32601, "message": "not supported by Freefall"})


def create(model: str, config: Any) -> ChatGPTProvider:
    data_dir = Path(getattr(config, "data_dir", "") or Path.home() / ".freefall").expanduser()
    codex = find_codex(config)
    refusal = None if codex else (ownership_issue() or not_owned_message(config) or INSTALL_HINT)
    return ChatGPTProvider(
        model,
        codex_bin=codex,
        workdir=str(data_dir / "chatgpt-workdir"),
        effort=getattr(config, "codex_effort", "low"),
        refusal=refusal,
    )
