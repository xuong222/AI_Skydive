"""CommandResult.status decides whether a delivered command finished.

Only succeeded, or an omitted status with ok true, counts as posted.
accepted and unverified were delivered and are not done.
"""
import asyncio

from freefall.clock import SessionClock
from freefall.commands import parse_line
from freefall.server.dispatch import WireSink
from freefall.types import Frame


class _Session:
    """Just enough of a client session for WireSink.execute to ask and record."""

    def __init__(self, reply):
        self.reply = reply
        self.mode = "background"
        self.modes = {"dry-run", "background", "drive", "guide"}
        self.local = False
        self.acted = []
        self.last_scroll = None
        self.cmd_id = "c_000000000001"
        self.clock = SessionClock()
        self.asked = False

    def newest(self):
        return self.frame

    def validate_mode(self, mode):
        assert mode == self.mode

    async def label(self, value):
        return None

    async def request(self, key, kind, timeout, **data):
        self.asked = True
        assert kind == "computer.commands" and data["cmds"][0]["line"]
        return self.reply


def _run(reply):
    session = _Session(reply)
    session.frame = Frame(b"jpg", 100, 80, session.clock.now(), seq=3)
    session.ring = session
    cmd = parse_line("click 10 20", width=100, height=80)
    result = asyncio.run(WireSink(session).execute(cmd, session.frame))
    return session, result


def test_only_succeeded_or_omitted_ok_finishes_a_delivered_command():
    done, result = _run({"cmd_id": "c_000000000001", "ok": True, "at": 1.0, "status": "succeeded"})
    assert done.asked and result.error is None and result.posted_t is not None
    assert [row[1] for row in done.acted] == ["click"]

    legacy, result = _run({"cmd_id": "c_000000000001", "ok": True, "at": 1.0})
    assert legacy.asked and result.error is None and result.posted_t is not None
    assert [row[1] for row in legacy.acted] == ["click"]

    for status in ("accepted", "unverified"):
        session, result = _run({"cmd_id": "c_000000000001", "ok": True, "at": 1.0, "status": status})
        assert session.asked and session.acted == [] and session.last_scroll is None
        assert result.posted_t is None and result.error == status
        assert result.error != "no acknowledgement"

    failed, result = _run({"cmd_id": "c_000000000001", "ok": False, "at": 2.0, "error": "stale_target"})
    assert failed.acted == [] and result.posted_t is None and result.error == "stale_target"

    planned = _Session({"cmd_id": "c_000000000001", "ok": True, "at": 1.0, "status": "unverified"})
    planned.mode = "dry-run"
    planned.frame = Frame(b"jpg", 100, 80, planned.clock.now(), seq=3)
    planned.ring = planned
    result = asyncio.run(WireSink(planned).execute(parse_line("click 10 20", width=100, height=80), planned.frame))
    assert planned.acted == [] and result.error is None and result.posted_t is not None


def test_windows_posted_unverified_finishes_like_macos_omitted_status():
    """Windows reports a delivered click, open, or key as unverified.

    The macOS client omits status after the same delivery. An unverified
    result with no posted via is still not done.
    """
    for via in ("sendinput", "shell", "focus", "hid-events", "wm-close"):
        session, result = _run({
            "cmd_id": "c_000000000001",
            "ok": True,
            "at": 1.0,
            "status": "unverified",
            "observed": {"via": via},
        })
        assert result.error is None and result.posted_t is not None, via
        assert [row[1] for row in session.acted] == ["click"], via

    bare, result = _run({
        "cmd_id": "c_000000000001",
        "ok": True,
        "at": 1.0,
        "status": "unverified",
        "observed": {"via": "ax-value"},
    })
    assert bare.acted == [] and result.error == "unverified" and result.posted_t is None
