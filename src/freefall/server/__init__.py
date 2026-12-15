"""WebSocket sessions and an owner-only local control channel.

POSIX uses a unix socket in ~/.freefall (0700). Windows has no asyncio unix
server, so there the control channel is a loopback TCP port; its port and a
random per-run token go to ~/.freefall/control-<port>.json, protected by the
user profile's ACLs, and every request must carry that token.
"""

import asyncio
import hmac
import json
import logging
import os
import secrets
import struct
import sys
import tempfile
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from websockets.asyncio.server import serve as listen
from websockets.exceptions import ConnectionClosed, InvalidMessage, InvalidUpgrade

from .dispatch import DryRunOnly
from .session import Session


def socket_path(port):
    directory = Path.home() / ".freefall"
    if sys.platform == "win32":
        directory.mkdir(parents=True, exist_ok=True)
        return directory / f"control-{port}.json"
    directory.mkdir(mode=0o700, exist_ok=True)
    info = directory.stat()
    if info.st_uid == os.getuid() and info.st_mode & 0o077 and not info.st_mode & 0o022:
        # Made earlier under the default umask: others could read it but never
        # write to it, so nothing can have been planted and tightening is safe.
        directory.chmod(0o700)
        info = directory.stat()
    if info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise PermissionError("~/.freefall must be private (0700)")
    return directory / f"control-{port}.sock"


def _same_token(presented: str | None, expected: str) -> bool:
    if not isinstance(presented, str):
        return False
    got = presented.encode()
    want = expected.encode()
    return len(got) == len(want) and hmac.compare_digest(got, want)


def session_request(path: str, headers) -> tuple[str, str | None]:
    """Path without the query, and the session token from the query or a Bearer header.

    The two sources must agree when both are present. A mismatch presents no token.
    """
    parts = urlsplit(path)
    presented = None
    if parts.query:
        values = parse_qs(parts.query, keep_blank_values=False).get("token") or []
        if values and isinstance(values[0], str):
            presented = values[0]
    auth = headers.get("Authorization") if headers is not None else None
    if isinstance(auth, str) and auth.lower().startswith("bearer "):
        header_token = auth[7:].strip()
        if presented is not None and not _same_token(presented, header_token):
            presented = None
        elif presented is None:
            presented = header_token
    return parts.path, presented


def session_endpoint_file(directory: Path, port: int) -> Path:
    """Where `serve` publishes the per-run session token. The token is not logged."""
    return Path(directory) / f"session-{port}.json"


def _session_token() -> str:
    raw = os.environ.get("FREEFALL_SESSION_TOKEN", "")
    if not raw:
        return secrets.token_hex(32)
    if len(raw) < 32 or not raw.isascii() or not raw.isprintable() or any(c.isspace() for c in raw):
        raise ValueError("FREEFALL_SESSION_TOKEN must be 32 or more printable ASCII characters with no spaces")
    return raw


def _require_bind_host(host: str) -> None:
    if host != "127.0.0.1":
        raise ValueError("freefall serve listens only on 127.0.0.1")


def _write_session_file(directory: Path, port: int, token: str) -> Path:
    path = session_endpoint_file(directory, port)
    tmp = None
    try:
        fd, name = tempfile.mkstemp(dir=str(directory), prefix=path.name + ".", suffix=".tmp")
        tmp = Path(name)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps({"host": "127.0.0.1", "port": port, "token": token}))
        os.replace(tmp, path)
    except BaseException:
        if tmp is not None:
            tmp.unlink(missing_ok=True)
        raise
    return path


class Hub:
    def __init__(self, cfg, *, session_token: str | None = None):
        self.cfg = cfg
        self.sessions = set()
        # None only for in-process tests that never open a listening socket.
        # `serve` always sets a token, and a connection without it is not a session.
        self.session_token = session_token

    async def websocket(self, ws):
        path, presented = session_request(ws.request.path, ws.request.headers)
        if path != "/v1/session":
            await ws.close(1008, "expected /v1/session")
            return
        if self.session_token is not None and not _same_token(presented, self.session_token):
            await ws.close(1008, "unauthorized")
            return
        s = Session(self.cfg, ws)
        try:
            raw = await asyncio.wait_for(ws.recv(), 10)
            if not isinstance(raw, str):
                raise ValueError
            first = json.loads(raw)
            if not isinstance(first["data"], dict):
                raise ValueError
            if first["type"] != "session.create":
                raise ValueError
            await s.create(first["data"])
            self.sessions.add(s)
            async for msg in ws:
                try:
                    await s.receive(msg)
                except DryRunOnly as exc:
                    await s.emit("error", code="dry_run_only", message=str(exc))
                except (
                    ValueError,
                    TypeError,
                    KeyError,
                    AttributeError,
                    RecursionError,
                    OverflowError,
                    SyntaxError,
                    struct.error,
                    OSError,
                ):
                    await s.emit(
                        "error",
                        code="bad_event",
                        message="Invalid event or busy session",
                    )
        except (ValueError, TypeError, KeyError, IndexError, RecursionError, TimeoutError):
            await ws.close(1008, "invalid session.create or missing consent")
        except ConnectionClosed:
            pass
        finally:
            self.sessions.discard(s)
            await s.close()

    async def control(self, reader, writer, *, token=None):
        try:
            req = json.loads(await asyncio.wait_for(reader.readline(), 5))
            if token is not None:  # Windows loopback port: anyone local can connect
                presented = req.pop("token", None) if isinstance(req, dict) else None
                if not isinstance(presented, str) or not hmac.compare_digest(presented, token):
                    raise ValueError("unauthorized")
            if not self.sessions:
                result = {"offline": True}
            elif len(self.sessions) > 1:
                raise ValueError("connect only one app for MCP control")
            else:
                result = {"value": await next(iter(self.sessions)).call(**req)}
        except ValueError as exc:
            result = {"error": str(exc)}
        except Exception:
            result = {"error": "control request failed"}
        try:
            writer.write(json.dumps(result).encode() + b"\n")
            await writer.drain()
        finally:
            writer.close()


class _WindowsControl:
    """Loopback control server plus its endpoint file, removed on exit."""

    def __init__(self, server, path):
        self.server = server
        self.path = path

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc):
        self.path.unlink(missing_ok=True)
        self.server.close()
        await self.server.wait_closed()
        return False


async def _start_windows_control(hub, path):
    token = secrets.token_hex(32)
    server = await asyncio.start_server(
        lambda r, w: hub.control(r, w, token=token), "127.0.0.1", 0, limit=256 << 10
    )
    path = Path(path)
    tmp = None
    try:
        fd, name = tempfile.mkstemp(dir=str(path.parent), prefix=path.name + ".", suffix=".tmp")
        tmp = Path(name)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps({"port": server.sockets[0].getsockname()[1], "token": token}))
        os.replace(tmp, path)
    except BaseException:
        if tmp is not None:
            tmp.unlink(missing_ok=True)
        server.close()
        await server.wait_closed()
        raise
    return _WindowsControl(server, path)


class _ProbeFilter(logging.Filter):
    """Drop websockets' "opening handshake failed" traceback when the peer was
    only checking the port: the macOS app connects and closes to see whether a
    brain is listening, and plain HTTP clients send `Connection: close`. Any
    other handshake failure keeps its traceback."""

    def filter(self, record: logging.LogRecord) -> bool:
        if record.getMessage() != "opening handshake failed" or not record.exc_info:
            return True
        exc = record.exc_info[1]
        probe = isinstance(exc, InvalidUpgrade) or (
            isinstance(exc, InvalidMessage) and isinstance(exc.__cause__, EOFError)
        )
        return not probe


def ws_logger() -> logging.Logger:
    log = logging.getLogger("freefall.server.ws")
    if not any(isinstance(f, _ProbeFilter) for f in log.filters):
        log.addFilter(_ProbeFilter())
    return log


def _reject_session(connection, request, token: str):
    """Refuse the WebSocket handshake unless this is `/v1/session` with the run token.

    A 401 here means the client never gets a session. The library still checks
    `Origin` after this returns None, so a browser origin stays 403.
    """
    path, presented = session_request(request.path, request.headers)
    if path != "/v1/session":
        return connection.respond(404, "expected /v1/session\n")
    if not _same_token(presented, token):
        return connection.respond(401, "unauthorized\n")
    return None


async def serve(host, port, cfg):
    _require_bind_host(host)
    token = _session_token()
    hub = Hub(cfg, session_token=token)
    path = socket_path(port)

    def process_request(connection, request):
        return _reject_session(connection, request, token)

    async with listen(
        hub.websocket, host, port, max_size=8 << 20, origins=[None], logger=ws_logger(), process_request=process_request
    ) as listener:
        bound = listener.sockets[0].getsockname()
        bound_host = bound[0]
        if bound_host != "127.0.0.1":
            raise RuntimeError("freefall serve refused to listen: bound address is not 127.0.0.1")
        session_path = _write_session_file(path.parent, bound[1], token)
        print(f"session token file: {session_path} (token is not printed)", flush=True)
        try:
            if sys.platform == "win32":
                control = await _start_windows_control(hub, path)
            else:
                control = await asyncio.start_unix_server(hub.control, path)
            async with control:
                await asyncio.Future()
        finally:
            session_path.unlink(missing_ok=True)
