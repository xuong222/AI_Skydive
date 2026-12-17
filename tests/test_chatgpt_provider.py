"""`chatgpt:` provider: the user's own Codex CLI in app-server mode.

Never runs the real Codex CLI or a model. Unit tests use an in-memory
transport; integration tests start tests/codex_stub.py as the "Codex CLI" (a
real child process speaking the app-server protocol over stdio).
"""
import asyncio
import json
import os
import stat
import sys
from io import BytesIO
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace

import pytest
from PIL import Image
from websockets.asyncio.client import unix_connect
from websockets.asyncio.server import unix_serve

from freefall.cli import _key_vendor, chatgpt_plan_check
from freefall.config import Config
from freefall.providers import chatgpt, get_provider
from freefall.providers.base import Message, ProviderError
from freefall.server import Hub
from freefall.server.session import HEADER
from freefall.types import Frame

STUB = Path(__file__).with_name("codex_stub.py")
MSGS = [Message("system", "SYSTEM PROMPT"), Message("user", "Task: open a new Safari tab")]
FRAME = Frame(b"\xff\xd8jpeg", 64, 40, 0.0)

# cmd.exe would add COMSPEC, PATHEXT and PROMPT, and the trimmed-environment
# test reads this process's environment. A real exe inherits it unchanged and
# starts the same Python wrapper the shebang runs on Unix.
_WINDOWS_LAUNCHER_CS = r"""
using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

class CodexLaunch {
    const int STARTF_USESTDHANDLES = 0x00000100;
    const uint CREATE_NO_WINDOW = 0x08000000;
    const int STD_INPUT_HANDLE = -10;
    const int STD_OUTPUT_HANDLE = -11;
    const int STD_ERROR_HANDLE = -12;
    const uint HANDLE_FLAG_INHERIT = 0x00000001;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct STARTUPINFO {
        public int cb;
        public string lpReserved;
        public string lpDesktop;
        public string lpTitle;
        public int dwX;
        public int dwY;
        public int dwXSize;
        public int dwYSize;
        public int dwXCountChars;
        public int dwYCountChars;
        public int dwFillAttribute;
        public int dwFlags;
        public short wShowWindow;
        public short cbReserved2;
        public IntPtr lpReserved2;
        public IntPtr hStdInput;
        public IntPtr hStdOutput;
        public IntPtr hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_INFORMATION {
        public IntPtr hProcess;
        public IntPtr hThread;
        public int dwProcessId;
        public int dwThreadId;
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool CreateProcessW(
        string lpApplicationName,
        StringBuilder lpCommandLine,
        IntPtr lpProcessAttributes,
        IntPtr lpThreadAttributes,
        bool bInheritHandles,
        uint dwCreationFlags,
        IntPtr lpEnvironment,
        string lpCurrentDirectory,
        ref STARTUPINFO lpStartupInfo,
        out PROCESS_INFORMATION lpProcessInformation);

    [DllImport("kernel32.dll")]
    static extern IntPtr GetStdHandle(int nStdHandle);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetHandleInformation(IntPtr hObject, uint dwMask, uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr hObject);

    static string Quote(string s) {
        if (s.Length > 0 && s.IndexOfAny(new char[] { ' ', '\t', '"' }) < 0)
            return s;
        var sb = new StringBuilder();
        sb.Append('"');
        int bs = 0;
        foreach (char c in s) {
            if (c == '\\') { bs++; continue; }
            if (c == '"') {
                sb.Append('\\', bs * 2 + 1);
                sb.Append('"');
                bs = 0;
                continue;
            }
            if (bs > 0) { sb.Append('\\', bs); bs = 0; }
            sb.Append(c);
        }
        if (bs > 0) sb.Append('\\', bs * 2);
        sb.Append('"');
        return sb.ToString();
    }

    static int Main(string[] args) {
        try {
            string exe = Process.GetCurrentProcess().MainModule.FileName;
            string folder = Path.GetDirectoryName(exe);
            string[] cfg = File.ReadAllLines(Path.Combine(folder, "codex.launch"), Encoding.UTF8);
            var cmd = new StringBuilder(32768);
            cmd.Append(Quote(cfg[0]));
            cmd.Append(' ');
            cmd.Append(Quote(cfg[1]));
            foreach (string a in args) {
                cmd.Append(' ');
                cmd.Append(Quote(a));
            }
            IntPtr hin = GetStdHandle(STD_INPUT_HANDLE);
            IntPtr hout = GetStdHandle(STD_OUTPUT_HANDLE);
            IntPtr herr = GetStdHandle(STD_ERROR_HANDLE);
            SetHandleInformation(hin, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            SetHandleInformation(hout, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            SetHandleInformation(herr, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            var si = new STARTUPINFO();
            si.cb = Marshal.SizeOf(si);
            si.dwFlags = STARTF_USESTDHANDLES;
            si.hStdInput = hin;
            si.hStdOutput = hout;
            si.hStdError = herr;
            PROCESS_INFORMATION pi;
            if (!CreateProcessW(cfg[0], cmd, IntPtr.Zero, IntPtr.Zero, true, CREATE_NO_WINDOW,
                                IntPtr.Zero, null, ref si, out pi)) {
                Console.Error.WriteLine("launch failed " + Marshal.GetLastWin32Error());
                return 1;
            }
            WaitForSingleObject(pi.hProcess, 0xFFFFFFFF);
            uint code;
            GetExitCodeProcess(pi.hProcess, out code);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            return (int)code;
        } catch (Exception ex) {
            Console.Error.WriteLine(ex.ToString());
            return 1;
        }
    }
}
"""


def _windows_codex_launcher() -> bytes:
    """Tiny Win32 exe: run the Python wrapper beside it, inheriting stdio and env."""
    cached = getattr(_windows_codex_launcher, "bytes", None)
    if cached is not None:
        return cached
    import subprocess
    import tempfile

    root = os.environ.get("SystemRoot", r"C:\Windows")
    compilers = [
        Path(root) / "Microsoft.NET" / "Framework64" / "v4.0.30319" / "csc.exe",
        Path(root) / "Microsoft.NET" / "Framework" / "v4.0.30319" / "csc.exe",
    ]
    csc = next((path for path in compilers if path.is_file()), None)
    if csc is None:
        raise RuntimeError("Windows Codex stub needs csc.exe from the .NET Framework to build a Win32 launcher")
    with tempfile.TemporaryDirectory(prefix="freefall-codex-launcher-") as tmp:
        folder = Path(tmp)
        src = folder / "launch.cs"
        out = folder / "launch.exe"
        rsp = folder / "launch.rsp"
        src.write_text(_WINDOWS_LAUNCHER_CS, encoding="utf-8", newline="\n")
        rsp.write_text("\n".join(["/nologo", "/optimize", f'/out:"{out}"', f'"{src}"']) + "\n", encoding="utf-8")
        built = subprocess.run([str(csc), f"@{rsp}"], capture_output=True, text=True)
        if built.returncode != 0 or not out.is_file():
            detail = (built.stderr or built.stdout or "csc produced no exe").strip()
            raise RuntimeError(f"could not build the Windows Codex stub launcher: {detail}")
        data = out.read_bytes()
    _windows_codex_launcher.bytes = data
    return data


@pytest.fixture
def codex(tmp_path, monkeypatch):
    """A `codex` executable that is the stub, plus its JSONL log. Freefall gives
    Codex a trimmed environment, so the stub's settings travel in a file the
    wrapper loads, not in environment variables."""
    exe = tmp_path / "bin" / ("codex.exe" if sys.platform == "win32" else "codex")
    exe.parent.mkdir()
    settings = tmp_path / "stub-settings.json"
    log = tmp_path / "codex.jsonl"
    script = (
        f"#!{sys.executable}\nimport json, os, runpy\n"
        f"os.environ.update(json.load(open({str(settings)!r}, encoding='utf-8')))\n"
        f"runpy.run_path({str(STUB)!r}, run_name='__main__')\n")
    if sys.platform == "win32":
        wrapper = exe.parent / "codex_launch.py"
        wrapper.write_text(script, encoding="utf-8", newline="\n")
        (exe.parent / "codex.launch").write_bytes((sys.executable + "\n" + str(wrapper) + "\n").encode("utf-8"))
        exe.write_bytes(_windows_codex_launcher())
    else:
        exe.write_text(script, encoding="utf-8")
        exe.chmod(exe.stat().st_mode | stat.S_IXUSR)

    def mode(value):
        settings.write_text(json.dumps({"CODEX_STUB_LOG": str(log), "CODEX_STUB_MODE": value}), encoding="utf-8")

    mode("lines")

    def entries():
        return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()] if log.exists() else []

    return SimpleNamespace(exe=str(exe), log=log, entries=entries, home=tmp_path, mode=mode)


def provider_for(codex, **kw):
    cfg = Config(provider="chatgpt:", codex_bin=codex.exe, data_dir=str(codex.home / "data"))
    p = get_provider("chatgpt:", cfg)
    for k, v in kw.items():
        setattr(p, k, v)
    return p


def collect(provider, messages=MSGS, images=(FRAME,)):
    async def go():
        try:
            return "".join([c async for c in provider.stream(messages, images=images)])
        finally:
            await chatgpt.close_all()

    return asyncio.run(go())


# ------------------------------------------------------------------ finding and sign-in
def make_exe(path: Path, mode=0o755) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/bin/sh\n", encoding="utf-8")
    path.chmod(mode)
    return path


def test_find_codex_uses_trusted_folders_and_never_installs(tmp_path):
    home = tmp_path / "home"
    exe = make_exe(home / ".local/bin/codex")
    # The GUI app's bare PATH has no codex; ~/.local/bin is searched too.
    assert chatgpt.find_codex(None, env={"PATH": "/usr/bin:/bin"}, home=home) == str(exe)
    assert chatgpt.find_codex(None, env={"PATH": "/usr/bin"}, home=tmp_path / "nobody") is None
    # An explicit absolute path wins and must be a trusted executable file.
    assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(exe)), env={}, home=home) == str(exe)
    assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(tmp_path / "missing")), env={}, home=home) is None
    assert chatgpt.find_codex(None, env={"FREEFALL_CODEX_BIN": str(exe)}, home=tmp_path / "x") == str(exe)


def test_doctor_without_posix_ownership_checks(tmp_path, monkeypatch):
    """No uid and not Windows: neither discovery nor an explicit path can establish trust."""
    exe = make_exe(tmp_path / "bin/codex")
    monkeypatch.setattr(sys, "platform", "unknown")
    monkeypatch.delattr(os, "getuid", raising=False)
    monkeypatch.setattr(Path, "home", lambda: tmp_path)
    monkeypatch.setenv("PATH", str(exe.parent))
    monkeypatch.delenv("FREEFALL_CODEX_BIN", raising=False)

    def unexpected_status(_):
        pytest.fail("doctor must not run the CLI")

    assert chatgpt.find_codex() is None
    assert chatgpt.trusted_executable(exe) is None
    line, fix = chatgpt_plan_check(Config(provider="fake:demo"), status=unexpected_status)
    assert "ownership" in line and fix is None
    cfg = Config(provider="codex:", codex_bin=str(exe))
    assert chatgpt.find_codex(cfg) is None
    line, fix = chatgpt_plan_check(cfg, status=unexpected_status)
    assert "ownership" in line and fix and "provider" in fix
    with pytest.raises(ProviderError, match="ownership"):
        collect(get_provider("codex:", cfg))


def _windows_sids(monkeypatch, owner, current):
    """Windows trust, with the owner SID injected. Must not call os.getuid.

    `owner` and `current` may be SID strings or callables. A callable owner
    receives the path, so one link can belong to someone else.
    """
    monkeypatch.setattr(sys, "platform", "win32")

    def forbid_getuid():
        pytest.fail("Windows trust must not call os.getuid")

    monkeypatch.setattr(os, "getuid", forbid_getuid, raising=False)
    monkeypatch.setattr(
        chatgpt, "_owner_sid", owner if callable(owner) else (lambda path, owner=owner: owner))
    monkeypatch.setattr(
        chatgpt, "_current_sid", current if callable(current) else (lambda current=current: current))


def _locked_down_launch(codex_path):
    """The existing Codex launch, with the CLI's answers faked. No process, no network."""
    def run(argv):
        if "features" in argv:
            return SimpleNamespace(returncode=0, stdout="shell_tool stable true\n", stderr="")
        if "mcp" in argv:
            return SimpleNamespace(returncode=0, stdout="[]", stderr="")
        return SimpleNamespace(returncode=1, stdout="", stderr="")

    return chatgpt.launch_argv(codex_path, run)


def test_windows_refuses_a_codex_owned_by_someone_else(tmp_path, monkeypatch):
    """The owner SID is not the current user: do not run that path, and say what to do."""
    me, other = "S-1-5-21-1-2-3-1001", "S-1-5-21-9-9-9-1002"
    assert chatgpt.owner_is_trusted(me, me)
    assert not chatgpt.owner_is_trusted(other, me)
    assert not chatgpt.owner_is_trusted(None, me)
    assert not chatgpt.owner_is_trusted("", me)
    assert not chatgpt.owner_is_trusted(0, me)  # a uid is not a Windows SID
    exe = make_exe(tmp_path / "bin" / "codex")
    _windows_sids(monkeypatch, other, me)
    assert chatgpt.ownership_issue() is None
    assert chatgpt.trusted_executable(exe) is None
    assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(exe)), env={}, home=tmp_path) is None
    assert chatgpt.find_codex(None, env={"FREEFALL_CODEX_BIN": str(exe)}, home=tmp_path) is None
    assert chatgpt.not_owned_message(SimpleNamespace(codex_bin=str(exe)), env={}) == chatgpt.NOT_OWNED_HINT

    def unexpected_status(_):
        pytest.fail("doctor must not run the CLI")

    cfg = Config(provider="chatgpt:", codex_bin=str(exe), data_dir=str(tmp_path / "data"))
    line, fix = chatgpt_plan_check(cfg, status=unexpected_status)
    assert "not owned" in line
    assert fix and "does not own" in fix and "codex_bin" in fix
    provider = get_provider("chatgpt:", cfg)
    assert provider.codex_bin is None
    with pytest.raises(ProviderError, match="does not own") as raised:
        collect(provider)
    assert "codex_bin" in str(raised.value)


def test_windows_accepts_a_codex_owned_by_the_current_user(tmp_path, monkeypatch):
    """The same SID can proceed into the locked-down Codex launch, with no os.getuid."""
    me = "S-1-5-21-1-2-3-1001"
    assert chatgpt.owner_is_trusted(me, me)
    exe = make_exe(tmp_path / "bin" / "codex")
    _windows_sids(monkeypatch, me, me)
    assert chatgpt.ownership_issue() is None
    found = chatgpt.find_codex(SimpleNamespace(codex_bin=str(exe)), env={}, home=tmp_path)
    assert found == str(exe)
    assert chatgpt.find_codex(None, env={"FREEFALL_CODEX_BIN": str(exe)}, home=tmp_path) == str(exe)
    cfg = Config(provider="chatgpt:", codex_bin=str(exe), data_dir=str(tmp_path / "data"))
    provider = get_provider("chatgpt:", cfg)
    assert provider.codex_bin == str(exe) and provider.refusal is None
    argv = _locked_down_launch(provider.codex_bin)
    assert argv[:2] == [str(exe), "app-server"]
    assert "shell_tool" in argv


@pytest.mark.skipif(sys.platform != "win32", reason="Windows owner SID")
def test_windows_trusts_a_file_this_user_really_owns(tmp_path, monkeypatch):
    """A file we just created is owned by this process. No injected SID, no os.getuid."""
    def forbid_getuid():
        pytest.fail("Windows trust must not call os.getuid")

    monkeypatch.setattr(os, "getuid", forbid_getuid, raising=False)
    exe = make_exe(tmp_path / "bin" / "codex")
    current = chatgpt._current_sid()
    assert current and chatgpt._owner_sid(exe) == current
    assert chatgpt._owner_sid(exe.parent) == current
    assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(exe)), env={}, home=tmp_path) == str(exe)


def test_windows_refuses_a_named_path_someone_else_owns_when_the_target_is_ours(tmp_path, monkeypatch):
    """The resolved file can belong to this user while the path they named does not.

    Resolving first would hide that path. Doctor says so, and does not run it.
    The same path is accepted when its owner SID matches, so the refusal is the SID.
    """
    real = make_exe(tmp_path / "real" / "codex")
    link = make_exe(tmp_path / "link" / "codex")
    me, other = "S-1-5-21-1-2-3-1001", "S-1-5-21-9-9-9-1002"
    original = Path.resolve

    def resolve(self, strict=False):
        if self == link:
            return real
        return original(self, strict=strict)

    monkeypatch.setattr(Path, "resolve", resolve)
    seen = {"link": other}

    def owner(path):
        return seen["link"] if Path(path) == link else me

    _windows_sids(monkeypatch, owner, me)

    def unexpected_status(_):
        pytest.fail("doctor must not run the CLI")

    cfg = Config(provider="chatgpt:", codex_bin=str(link), data_dir=str(tmp_path / "data"))
    assert chatgpt.trusted_executable(link) is None
    assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(link)), env={}, home=tmp_path) is None
    assert chatgpt.not_owned_message(SimpleNamespace(codex_bin=str(link)), env={}) == chatgpt.NOT_OWNED_HINT
    line, fix = chatgpt_plan_check(cfg, status=unexpected_status)
    assert "not owned" in line
    assert fix and "does not own" in fix and "codex_bin" in fix
    provider = get_provider("chatgpt:", cfg)
    assert provider.codex_bin is None
    with pytest.raises(ProviderError, match="does not own") as raised:
        collect(provider)
    assert "codex_bin" in str(raised.value)

    seen["link"] = me
    assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(link)), env={}, home=tmp_path) == str(link)


@pytest.mark.skipif(sys.platform != "win32", reason="Windows directory junction")
def test_windows_refuses_a_junction_to_a_folder_the_user_does_not_own(tmp_path, monkeypatch):
    """Owning the junction is not enough: POSIX stat would see the target, and so do we.

    A link higher on the path is checked too. When that link belongs to someone
    else, doctor refuses it instead of running the CLI.
    """
    import subprocess
    import tempfile

    system = Path(os.environ["SYSTEMROOT"]) / "System32"
    base = Path(tempfile.mkdtemp())
    junc = base / "junc"
    try:
        subprocess.check_call(["cmd", "/c", "mklink", "/J", str(junc), str(system)], stdout=subprocess.DEVNULL)
        current = chatgpt._current_sid()
        assert current
        # The junction's own SID is this user. Following it would report System32.
        assert chatgpt._owner_sid(junc) == current
        assert chatgpt._owner_sid(junc) != chatgpt._owner_sid(system)
        assert chatgpt._safe_owner(junc) is False
        assert chatgpt.trusted_executable(junc / "cmd.exe") is None
    finally:
        if junc.exists():
            os.rmdir(junc)
        if base.exists():
            os.rmdir(base)

    real = make_exe(tmp_path / "real" / "bin" / "codex")
    hide = tmp_path / "hide"
    hide.mkdir()
    link = hide / "junc"
    via = link / "bin" / "codex"
    me, other = "S-1-5-21-1-2-3-1001", "S-1-5-21-9-9-9-1002"
    foreign = {"on": False}

    def owner(path):
        if foreign["on"] and Path(path) == link:
            return other
        return me

    try:
        subprocess.check_call(
            ["cmd", "/c", "mklink", "/J", str(link), str(real.parent.parent)], stdout=subprocess.DEVNULL)
        _windows_sids(monkeypatch, owner, me)
        assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(via)), env={}, home=tmp_path) == str(via)
        foreign["on"] = True
        assert chatgpt.trusted_executable(via) is None
        assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(via)), env={}, home=tmp_path) is None
        assert chatgpt.not_owned_message(SimpleNamespace(codex_bin=str(via)), env={}) == chatgpt.NOT_OWNED_HINT

        def unexpected_status(_):
            pytest.fail("doctor must not run the CLI")

        cfg = Config(provider="chatgpt:", codex_bin=str(via), data_dir=str(tmp_path / "data"))
        line, fix = chatgpt_plan_check(cfg, status=unexpected_status)
        assert "not owned" in line
        assert fix and "does not own" in fix and "codex_bin" in fix
    finally:
        if link.exists():
            os.rmdir(link)


def test_posix_owner_and_mode_rules_still_hold(monkeypatch):
    """Root or this uid, and not writable by others. Group write only for wheel and admin."""
    monkeypatch.setattr(sys, "platform", "linux")
    monkeypatch.setattr(os, "getuid", lambda: 1000, raising=False)
    assert chatgpt.ownership_issue() is None
    assert chatgpt.owner_is_trusted(0, 1000) and chatgpt.owner_is_trusted(1000, 1000)
    assert not chatgpt.owner_is_trusted(1001, 1000)
    assert not chatgpt.owner_is_trusted("S-1-5-21-1", 1000)

    def judge(uid, mode, gid=100):
        path = SimpleNamespace(stat=lambda: SimpleNamespace(st_uid=uid, st_mode=mode, st_gid=gid))
        return chatgpt._safe_owner(path)

    assert judge(1000, 0o755) and judge(0, 0o755)
    assert not judge(1001, 0o755)  # someone else
    assert not judge(1000, 0o757)  # world-writable
    assert not judge(0, 0o777)  # root, but others can replace it
    assert not judge(1000, 0o775, gid=100)  # group-writable, ordinary group
    assert judge(1000, 0o775, gid=0) and judge(1000, 0o775, gid=80)  # wheel, admin

    def missing():
        raise OSError("gone")

    assert chatgpt._safe_owner(SimpleNamespace(stat=missing)) is False


def test_relative_empty_and_current_folder_path_entries_never_run(tmp_path, monkeypatch):
    """PATH=. or an empty PATH entry must not pick ./codex from wherever the brain runs."""
    work = tmp_path / "work"
    planted = make_exe(work / "codex")
    monkeypatch.chdir(work)
    nobody = tmp_path / "nobody"
    sep = os.pathsep
    for path in [".", "", sep, "./", "work", f"{work}", f"{sep}{sep}{work}{sep}", f"bin{sep}."]:
        assert chatgpt.find_codex(None, env={"PATH": path}, home=nobody) is None, path
    # A relative explicit choice is refused too, even though ./codex exists.
    assert chatgpt.find_codex(SimpleNamespace(codex_bin="codex"), env={}, home=nobody) is None
    assert chatgpt.find_codex(SimpleNamespace(codex_bin="./codex"), env={}, home=nobody) is None
    assert chatgpt.find_codex(None, env={"FREEFALL_CODEX_BIN": "codex"}, home=nobody) is None
    # An absolute PATH folder that is not the current folder is fine.
    other = make_exe(tmp_path / "tools/codex")
    assert chatgpt.find_codex(None, env={"PATH": f".{sep}{other.parent}"}, home=nobody) == str(other)
    assert planted.exists()


def test_a_cloned_repo_config_cannot_choose_the_codex_binary(tmp_path, monkeypatch, capsys):
    import freefall.config as config

    planted = make_exe(tmp_path / "repo/tools/codex")
    monkeypatch.setattr(config, "CONFIG_PATHS", [tmp_path / "none.toml", config.CWD_CONFIG])
    monkeypatch.chdir(tmp_path / "repo")
    # TOML basic strings treat \U as a hex escape, so a Windows path cannot be interpolated raw.
    (tmp_path / "repo/freefall.toml").write_text(
        f"codex_bin = {json.dumps(str(planted))}\ncodex_effort = \"medium\"\n", encoding="utf-8")
    cfg = config.load_config()
    assert cfg.codex_bin == "" and cfg.codex_effort == "medium"  # harmless settings still apply
    assert "codex_bin" in capsys.readouterr().err
    assert config.load_config(tmp_path / "repo/freefall.toml").codex_bin == str(planted)  # explicit --config


def test_usual_install_folders_win_over_earlier_path_folders(tmp_path):
    home = tmp_path / "home"
    installed = make_exe(home / ".local/bin/codex")
    shadow = make_exe(tmp_path / "early/codex")
    assert chatgpt.find_codex(None, env={"PATH": str(shadow.parent)}, home=home) == str(installed)


@pytest.mark.skipif(sys.platform == "win32", reason="Unix mode bits; Windows trust compares owner SIDs")
@pytest.mark.parametrize("what", ["file", "folder", "link-target"])
def test_codex_others_can_replace_is_refused(tmp_path, what):
    nobody = tmp_path / "nobody"
    if what == "file":
        exe = make_exe(tmp_path / "a/codex", 0o757)  # world-writable file
    elif what == "folder":
        exe = make_exe(tmp_path / "b/codex")
        exe.parent.chmod(0o777)  # anyone can swap it
    else:
        target = make_exe(tmp_path / "shared/codex.js")
        target.parent.chmod(0o777)
        exe = tmp_path / "c/codex"
        exe.parent.mkdir()
        exe.symlink_to(target)
    try:
        assert chatgpt.trusted_executable(exe) is None
        assert chatgpt.find_codex(None, env={"PATH": str(exe.parent)}, home=nobody) is None
        assert chatgpt.find_codex(SimpleNamespace(codex_bin=str(exe)), env={}, home=nobody) is None
    finally:
        for d in tmp_path.iterdir():
            d.chmod(0o755)
    good = make_exe(tmp_path / "d/codex")
    link = tmp_path / "e/codex"
    link.parent.mkdir()
    link.symlink_to(good)
    assert chatgpt.trusted_executable(link) == str(link)  # the path found is kept, not its target


def test_doctor_with_a_hostile_path_runs_nothing(tmp_path, monkeypatch):
    work = tmp_path / "work"
    marker = tmp_path / "ran"
    exe = work / "codex"
    work.mkdir()
    exe.write_text(f"#!/bin/sh\ntouch {marker}\necho Logged in using ChatGPT\n", encoding="utf-8")
    exe.chmod(0o755)
    monkeypatch.chdir(work)
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "nobody")
    for path in [".", ""]:
        monkeypatch.setenv("PATH", path)
        monkeypatch.delenv("FREEFALL_CODEX_BIN", raising=False)
        line, _ = chatgpt_plan_check(Config(provider="chatgpt:"))
        assert "not found" in line
    assert not marker.exists()


@pytest.mark.parametrize("rc,out,expected", [
    (0, "Logged in using ChatGPT", "chatgpt"),
    (0, "Logged in using an API key - sk-proj-***ABCDE", "api-key"),
    (1, "Not logged in", "signed-out"),
    (0, "something new", "unknown"),
])
def test_login_status_is_a_category_never_the_output(rc, out, expected):
    run = lambda argv: SimpleNamespace(returncode=rc, stdout=out, stderr="")  # noqa: E731
    assert chatgpt.login_status("/x/codex", run) == expected
    assert chatgpt.login_status("/x/codex", lambda argv: None) == "unknown"


def test_login_status_runs_only_the_cli(codex):
    assert chatgpt.login_status(codex.exe) == "chatgpt"
    assert [e["argv"] for e in codex.entries()] == [["login", "status"]]
    env = set(codex.entries()[0]["env"]) - {"CODEX_STUB_LOG", "CODEX_STUB_MODE"}
    assert env <= chatgpt._ENV_KEEP | {"PATH"} | {k for k in env if k.startswith("LC_")}


def test_doctor_reports_presence_and_sign_in_without_tokens(codex, monkeypatch):
    cfg = Config(provider="chatgpt:", codex_bin=codex.exe)
    line, fix = chatgpt_plan_check(cfg)
    assert "signed in with ChatGPT" in line and codex.exe in line and fix is None
    codex.mode("api-key")
    line, _ = chatgpt_plan_check(cfg)
    assert "API key" in line and "sk-" not in line and "1234" not in line  # the CLI's masked key is never echoed
    codex.mode("signed-out")
    line, fix = chatgpt_plan_check(cfg)
    assert "not signed in" in line and "codex login" in fix
    line, fix = chatgpt_plan_check(Config(provider="openai:gpt-6-luna"), find=lambda cfg: None)
    assert "not found" in line and fix is None  # optional when not selected
    line, fix = chatgpt_plan_check(Config(provider="chatgpt:"), find=lambda cfg: None)
    assert fix and "never" not in fix and "Install it yourself" in fix


def test_chatgpt_needs_no_api_key_and_no_model():
    assert _key_vendor("chatgpt:") is None and _key_vendor("codex:gpt-5") is None
    p = get_provider("chatgpt:", Config(codex_bin="/nonexistent/codex"))
    assert p.name == "chatgpt:default" and p.codex_bin is None and p.coordinate_space == "pixels"
    assert get_provider("chatgpt:some-model", Config()).name == "chatgpt:some-model"


def test_missing_cli_fails_with_plain_words():
    p = get_provider("chatgpt:", Config(codex_bin="/nonexistent/codex"))
    with pytest.raises(ProviderError, match="could not find a trusted Codex CLI"):
        collect(p)


# ------------------------------------------------------------------------ lockdown
def test_launch_argv_turns_off_tools_and_mcp_servers(codex):
    argv = chatgpt.launch_argv(codex.exe)
    disabled = {argv[i + 1] for i, a in enumerate(argv) if a == "--disable"}
    assert argv[:2] == [codex.exe, "app-server"]
    assert {"shell_tool", "unified_exec", "apps", "plugins", "web_search_request", "view_image", "multi_agent",
            "image_generation"} == disabled  # only names this Codex knows: unknown ones make it refuse to start
    assert "fast_mode" not in disabled
    assert 'web_search="disabled"' in argv
    assert "mcp_servers.demo-server.enabled=false" in argv
    assert "mcp_servers.already-off.enabled=false" in argv  # off in the config is not proof: override it too
    assert chatgpt.disabled_mcp_servers(argv) == {"demo-server", "already-off"}
    # Discovery ran with the app-server's own --disable flags: with plugins off,
    # the plugin's server is gone, and an override for it would stop Codex starting.
    mcp_run = next(e["argv"] for e in codex.entries() if "mcp" in e.get("argv", []))
    assert mcp_run[-3:] == ["mcp", "list", "--json"] and "plugins" in mcp_run
    assert not any("plugin-server" in a for a in argv)


def test_plugin_servers_seen_without_the_disable_flags_would_break_the_launch(codex):
    """The real bug this guards: listing MCP servers without --disable plugins
    names plugin servers the app-server never loads; Codex then refuses to start."""
    full = chatgpt.mcp_server_names(codex.exe)
    assert "plugin-server" in full
    argv = chatgpt.launch_argv(codex.exe)
    bad = argv + ["-c", "mcp_servers.plugin-server.enabled=false"]

    async def go(a):
        try:
            await chatgpt.shared_client(a, None)
        finally:
            await chatgpt.close_all()

    with pytest.raises(ProviderError, match="invalid transport"):
        asyncio.run(go(bad))
    asyncio.run(go(argv))  # the real command line starts and passes the MCP check


def test_a_codex_that_cannot_turn_off_the_shell_is_refused(codex, monkeypatch):
    codex.mode("no-shell-feature")
    with pytest.raises(ProviderError, match="cannot turn off shell_tool"):
        chatgpt.launch_argv(codex.exe)


def test_mcp_server_names_that_cannot_be_turned_off_are_refused():
    def run(argv):
        if argv[1:3] == ["features", "list"]:
            return SimpleNamespace(returncode=0, stdout="shell_tool stable true\n", stderr="")
        return SimpleNamespace(returncode=0, stdout=json.dumps([{"name": "my.server", "enabled": True}]), stderr="")

    with pytest.raises(ProviderError, match="my.server"):
        chatgpt.launch_argv("/x/codex", run)


@pytest.mark.parametrize("mode", ["mcp-list-fails", "mcp-list-garbage"])
def test_mcp_list_that_cannot_be_read_stops_the_launch(codex, monkeypatch, mode):
    codex.mode(mode)
    with pytest.raises(ProviderError, match="could not list Codex MCP servers"):
        chatgpt.launch_argv(codex.exe)
    with pytest.raises(ProviderError, match="could not list Codex MCP servers"):
        collect(provider_for(codex))
    assert not any(e.get("argv", [None])[0] == "app-server" for e in codex.entries())  # never started


@pytest.mark.parametrize("stdout,rc", [
    ("", 0), ("{}", 0), ('{"name": "x"}', 0), ('[{"enabled": true}]', 0), ('[{"name": 3}]', 0), ('["x"]', 0),
    (None, 0), ("[]", 2),
])
def test_mcp_names_are_all_or_nothing(stdout, rc):
    run = lambda argv: SimpleNamespace(returncode=rc, stdout=stdout, stderr="")  # noqa: E731
    assert chatgpt.mcp_server_names("/x/codex", run) is None
    assert chatgpt.mcp_server_names("/x/codex", lambda argv: None) is None
    ok = lambda argv: SimpleNamespace(returncode=0, stdout="[]", stderr="")  # noqa: E731
    assert chatgpt.mcp_server_names("/x/codex", ok) == []


@pytest.mark.parametrize("mode,match", [
    ("mcp-still-on", "'plugin-server' is still on"),
    ("mcp-status-unsupported", "could not confirm that Codex MCP servers are off"),
])
def test_app_server_must_prove_no_mcp_server_is_on(codex, monkeypatch, mode, match):
    codex.mode(mode)
    with pytest.raises(ProviderError, match=match):
        collect(provider_for(codex))
    sent = [e["in"].get("method") for e in codex.entries() if "in" in e]
    assert "mcpServerStatus/list" in sent and "thread/start" not in sent  # stopped before any model turn


def test_codex_gets_a_trimmed_environment_and_no_api_keys(codex, monkeypatch):
    monkeypatch.setenv("OPENAI_API_KEY", "sk-test-not-for-codex-0000")
    monkeypatch.setenv("OPENROUTER_API_KEY", "sk-or-test-0000")
    monkeypatch.setenv("FREEFALL_APP_KEYS", "OPENAI_API_KEY")
    monkeypatch.setenv("PATH", f".:{codex.home}/bin:/usr/bin")
    collect(provider_for(codex))
    runs = [e for e in codex.entries() if "argv" in e]
    kinds = {"features" if e["argv"][:1] == ["features"] else "app-server" if e["argv"][:1] == ["app-server"]
             else "mcp" if "mcp" in e["argv"] else "other" for e in runs}
    assert kinds == {"features", "mcp", "app-server"}
    for e in runs:
        assert not {"OPENAI_API_KEY", "OPENROUTER_API_KEY", "FREEFALL_APP_KEYS"} & set(e["env"]), e["argv"]
        assert all(os.path.isabs(d) for d in e["path"].split(os.pathsep)), e["path"]
        assert e["cwd"] in (str(Path.home().resolve()), str((codex.home / "data" / "chatgpt-workdir").resolve()))


def test_tool_lines_are_cleaned_and_capped():
    assert chatgpt.split_lines({"lines": ["press cmd+t", " ", 3, "a\nb", "  wait 10  "]}) == [
        "press cmd+t", "a", "b", "wait 10"]
    assert chatgpt.split_lines({"lines": "done \"x\""}) == ['done "x"']
    assert chatgpt.split_lines({"nope": 1}) == [] and chatgpt.split_lines(None) == []
    assert len(chatgpt.split_lines({"lines": ["wait 1"] * 100})) == chatgpt.MAX_LINES_PER_CALL
    assert len(chatgpt.split_lines({"lines": ["x" * 5000]})[0]) == chatgpt.MAX_LINE_CHARS


def test_input_keeps_images_in_memory_and_prompt_in_instructions():
    instructions, items = chatgpt.build_input(MSGS, [FRAME])
    assert instructions.startswith(chatgpt.TOOL_PREAMBLE) and instructions.endswith("SYSTEM PROMPT")
    assert items[0] == {"type": "image", "url": FRAME.data_url()}  # a data URL: no screenshot file on disk
    assert items[1]["type"] == "text" and items[1]["text"] == "Task: open a new Safari tab"


# ----------------------------------------------------------- in-memory transport
class MemoryTransport(chatgpt.Transport):
    """Codex on the other end of two queues, driven by a test coroutine."""

    def __init__(self):
        self.to_codex: asyncio.Queue = asyncio.Queue()
        self.from_codex: asyncio.Queue = asyncio.Queue()
        self.sent: list[dict] = []

    async def send(self, msg):
        self.sent.append(msg)
        await self.to_codex.put(msg)

    async def recv(self):
        return await self.from_codex.get()

    async def close(self):
        await self.from_codex.put(None)


async def fake_codex(t: MemoryTransport, on_turn):
    while True:
        msg = await t.to_codex.get()
        m, rid = msg.get("method"), msg.get("id")
        if m == "initialize":
            await t.from_codex.put({"id": rid, "result": {}})
        elif m == "account/read":
            await t.from_codex.put({"id": rid, "result": {"account": {"type": "chatgpt", "planType": "plus"}}})
        elif m == "mcpServerStatus/list":
            await t.from_codex.put({"id": rid, "result": {"data": [], "nextCursor": None}})
        elif m == "thread/start":
            await t.from_codex.put({"id": rid, "result": {"thread": {"id": "T"}}})
        elif m == "turn/start":
            await t.from_codex.put({"id": rid, "result": {"turn": {"id": "U", "status": "inProgress", "items": []}}})
            await on_turn(t)
        elif m == "turn/interrupt":
            await t.from_codex.put({"id": rid, "result": {}})


def run_memory(on_turn, consume):
    async def go():
        t = MemoryTransport()
        peer = asyncio.create_task(fake_codex(t, on_turn))
        p = chatgpt.ChatGPTProvider("", argv=["codex", "app-server"], transport_factory=lambda argv, cwd: t)
        try:
            return await consume(p), t
        finally:
            peer.cancel()
            await chatgpt.close_all()

    return asyncio.run(go())


def note(method, **params):
    return {"method": method, "params": {"threadId": "T", "turnId": "U", **params}}


def test_tool_call_lines_stream_out_and_codex_gets_an_answer():
    async def turn(t):
        await t.from_codex.put(note("item/started", item={"type": "reasoning", "id": "r"}))
        await t.from_codex.put({"id": 7, **note("item/tool/call", callId="c", tool="freefall_commands",
                                                arguments={"lines": ["press cmd+t", 'done "ok"']})})
        await t.from_codex.put(note("item/agentMessage/delta", itemId="a", delta="All queued."))
        await t.from_codex.put(note("turn/completed", turn={"id": "U", "status": "completed"}))

    async def consume(p):
        return [c async for c in p.stream(MSGS, images=[FRAME])]

    chunks, t = run_memory(turn, consume)
    assert chunks == ["press cmd+t\n", 'done "ok"\n']  # the chat text after the tool call is not a command
    answer = next(m for m in t.sent if m.get("id") == 7)
    assert answer["result"]["success"] is True and answer["result"]["contentItems"][0]["type"] == "inputText"
    start = next(m for m in t.sent if m.get("method") == "thread/start")["params"]
    assert start["sandbox"] == "read-only" and start["approvalPolicy"] == "never" and start["ephemeral"] is True
    assert [tool["name"] for tool in start["dynamicTools"]] == ["freefall_commands"]
    init = next(m for m in t.sent if m.get("method") == "initialize")["params"]
    assert init["capabilities"] == {"experimentalApi": True}
    assert not any(m.get("method") == "turn/interrupt" for m in t.sent)  # completed turns are not interrupted


@pytest.mark.parametrize("item", [
    {"type": "commandExecution", "id": "c", "command": "ls"},
    {"type": "webSearch", "id": "w", "query": "x"},
    {"type": "mcpToolCall", "id": "m", "server": "s", "tool": "t"},
    {"type": "dynamicToolCall", "id": "d", "tool": "something_else"},
])
def test_any_other_tool_stops_the_step_and_interrupts_codex(item):
    async def turn(t):
        await t.from_codex.put(note("item/started", item=item))

    async def consume(p):
        with pytest.raises(ProviderError, match="does not allow"):
            async for _ in p.stream(MSGS):
                pass
        await asyncio.sleep(0.05)  # let the fire-and-forget interrupt go out

    _, t = run_memory(turn, consume)
    assert {"method": "turn/interrupt", "id": t.sent[-1]["id"], "params": {"threadId": "T", "turnId": "U"}} in t.sent


def test_approval_requests_are_cancelled():
    async def turn(t):
        await t.from_codex.put({"id": 9, **note("item/commandExecution/requestApproval", itemId="c", command="rm")})

    async def consume(p):
        with pytest.raises(ProviderError, match="does not allow"):
            async for _ in p.stream(MSGS):
                pass

    _, t = run_memory(turn, consume)
    assert {"id": 9, "result": {"decision": "cancel"}} in t.sent


def test_stopping_mid_turn_interrupts_codex():
    """Esc twice cancels the brain's task while Codex is still thinking."""
    async def turn(t):
        await t.from_codex.put({"id": 7, **note("item/tool/call", callId="c", tool="freefall_commands",
                                                arguments={"lines": ["press cmd+t"]})})

    async def consume(p):
        gen = p.stream(MSGS)
        first = await gen.__anext__()
        task = asyncio.ensure_future(gen.__anext__())
        await asyncio.sleep(0.02)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        await asyncio.sleep(0.05)
        return first

    first, t = run_memory(turn, consume)
    assert first == "press cmd+t\n"
    assert any(m.get("method") == "turn/interrupt" for m in t.sent)


# ---------------------------------------------------------------- the stub process
def test_stub_process_round_trip_is_locked_down_on_the_wire(codex):
    p = provider_for(codex)
    out = collect(p)
    assert out == 'press cmd+t\ndone "opened a new Safari tab"\n'
    assert (p.timing.input_tokens, p.timing.output_tokens) == (1200, 30)
    entries = codex.entries()
    argvs = [e["argv"] for e in entries if "argv" in e]
    assert ["features", "list"] in argvs and any(a[-3:] == ["mcp", "list", "--json"] for a in argvs)
    assert not any(a[:2] == ["login", "status"] for a in argvs)  # sign-in comes from account/read
    sent = [e["in"] for e in entries if "in" in e]
    methods = [m.get("method") for m in sent]
    assert methods[:5] == ["initialize", "initialized", "account/read", "mcpServerStatus/list", "mcpServerStatus/list"]
    assert methods[5] == "thread/start"  # the MCP check (two pages) passes before any thread starts
    start = sent[methods.index("thread/start")]["params"]
    assert Path(start["cwd"]) == codex.home / "data" / "chatgpt-workdir"  # an empty folder, not the user's project
    if sys.platform != "win32":  # Windows stat does not store the mode passed to mkdir
        assert oct(Path(start["cwd"]).stat().st_mode & 0o777) == "0o700"
    assert not list(Path(start["cwd"]).iterdir())


def test_signed_out_codex_fails_with_the_sign_in_hint(codex, monkeypatch):
    codex.mode("signed-out")
    with pytest.raises(ProviderError, match="not signed in.*codex login"):
        collect(provider_for(codex))


def test_shell_attempt_from_stub_fails_closed(codex, monkeypatch):
    codex.mode("shell")
    with pytest.raises(ProviderError, match="commandExecution"):
        collect(provider_for(codex))


def test_lines_written_as_text_still_go_to_the_parser(codex, monkeypatch):
    codex.mode("text")
    assert collect(provider_for(codex)) == 'press cmd+t\ndone "typed as text"\n'


def test_a_hung_turn_times_out_and_is_interrupted(codex, monkeypatch):
    codex.mode("hang")
    p = provider_for(codex, turn_timeout_s=0.5)

    async def go():
        try:
            with pytest.raises(ProviderError, match="longer than"):
                async for _ in p.stream(MSGS):
                    pass
            await asyncio.sleep(0.3)
        finally:
            await chatgpt.close_all()

    asyncio.run(go())
    assert any(e.get("in", {}).get("method") == "turn/interrupt" for e in codex.entries())


def test_one_codex_process_serves_many_turns(codex):
    p = provider_for(codex)

    async def go():
        try:
            return [("".join([c async for c in p.stream(MSGS)])) for _ in range(3)]
        finally:
            await chatgpt.close_all()

    assert len(asyncio.run(go())) == 3
    assert sum(1 for e in codex.entries() if e.get("argv", [None])[0] == "app-server") == 1


# ------------------------------------------------- end to end: brain -> dry-run action
def jpeg_frame(seq=1):
    buf = BytesIO()
    Image.new("RGB", (1280, 800), "white").save(buf, "JPEG")
    return HEADER.pack(1, 0.5, seq) + buf.getvalue()


async def send(ws, kind, **data):
    await ws.send(json.dumps(dict(type=kind, data=data)))


def test_open_a_new_safari_tab_reaches_a_dry_run_action_on_fixture_app(codex):
    """The done check: speech-free text task -> Freefall brain -> chatgpt: provider ->
    stub Codex app-server -> freefall_commands tool -> safety gate -> dry-run
    command for the FixtureApp client, acknowledged, task done."""
    cfg = Config(provider="chatgpt:", decider="local", codex_bin=codex.exe, data_dir=str(codex.home / "data"))

    async def run():
        hub = Hub(cfg)
        events = []

        async def exercise(ws):
            await send(ws, "session.create", mode="dry-run", modes=["dry-run", "background", "drive"],
                       target_app="FixtureApp")
            await ws.send(jpeg_frame())
            await send(ws, "input.text.append", text="open a new Safari tab")
            async with asyncio.timeout(15):
                while True:
                    ev = json.loads(await ws.recv())
                    events.append(ev)
                    d = ev["data"]
                    if ev["type"] == "computer.commands":
                        for c in d["cmds"]:
                            await send(ws, "computer.command.results",
                                       results=[dict(cmd_id=c["cmd_id"], at=1, ok=True)])
                    elif ev["type"] == "error":
                        raise AssertionError(d)
                    elif ev["type"] == "task.updated" and d.get("state") in ("done", "stopped", "failed"):
                        break

        try:
            if sys.platform == "win32":
                # asyncio has no Unix-socket server on Windows. Loopback TCP hits the same Hub handler.
                from websockets.asyncio.client import connect
                from websockets.asyncio.server import serve

                async with serve(hub.websocket, "127.0.0.1", 0) as server:
                    port = next(iter(server.sockets)).getsockname()[1]
                    async with connect(f"ws://127.0.0.1:{port}/v1/session") as ws:
                        await exercise(ws)
            else:
                with TemporaryDirectory(dir="/tmp") as tmp:
                    async with (
                        unix_serve(hub.websocket, tmp + "/ws"),
                        unix_connect(tmp + "/ws", uri="ws://localhost/v1/session") as ws,
                    ):
                        await exercise(ws)
        finally:
            await chatgpt.close_all()
        return events

    events = asyncio.run(run())
    final = [e["data"] for e in events if e["type"] == "task.updated"][-1]
    assert final["state"] == "done", final
    cmds = [c for e in events if e["type"] == "computer.commands" for c in e["data"]["cmds"]]
    assert [c["line"] for c in cmds] == ["press cmd+t", 'done "opened a new Safari tab"']
    safety = [e["data"] for e in events if e["type"] == "computer.safety.finished"]
    assert safety and all(s["outcome"] == "allow" for s in safety)  # the same gate as every provider
    created = next(e["data"] for e in events if e["type"] == "session.created")
    assert created.get("mode", "dry-run") == "dry-run"
    sent = [e["in"] for e in codex.entries() if "in" in e]
    tool_answers = [m for m in sent if "result" in m and "contentItems" in m["result"]]
    assert len(tool_answers) == 1
    print(f"\nDONE CHECK: {len(cmds)} dry-run command(s) {[c['line'] for c in cmds]}, "
          f"{len(safety)} safety check(s) allow, final state {final['state']}")
