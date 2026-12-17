"""Pluggable speech-to-text. Specs:

  openai:<model>      OpenAI /v1/audio/transcriptions (e.g. gpt-4o-mini-transcribe)
  groq:<model>        any OpenAI-compatible transcription endpoint via base_urls
  openai-compatible:<model>  a local or self-hosted server; the key is optional
  gemini:<model>      Google Gemini generateContent with inline WAV audio
  deepseek            DeepSeek ASR. No model id. ``deepseek:`` is the same spec
  fake:<text>         returns fixed text (tests)

DeepSeek ASR (checked 2026-12, https://api-docs.deepseek.com/guides/asr/):
POST {origin}/v1/tools/asr with multipart field ``file``. The chat base URL
is https://api.deepseek.com with no /v1; this path adds /v1 on that host.
Body is 16-bit PCM WAV (24000 Hz is accepted) or Ogg Opus. No language
parameter and no streaming. At most 120 seconds and 8 MiB. JSON fields are
request_id, text, and duration_ms.
"""
from __future__ import annotations

import base64
import io
import time
import wave
from typing import Protocol

import httpx

from ..config import Config, split_spec
from ..providers._http import _origin, _safe_error_text, client
from ..redact import redact


class STT(Protocol):
    name: str

    async def transcribe(self, pcm: bytes, rate: int) -> str: ...


def pcm_to_wav(pcm: bytes, rate: int) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(pcm)
    return buf.getvalue()


# Local OpenAI-compatible servers (LiteLLM, vLLM, faster-whisper-server, ...)
# often run without a key, like the openai-compatible planner provider.
KEYLESS_VENDORS = {"openai-compatible"}

# The spec Config has always shipped. Anything else was set on purpose.
HISTORICAL_DEFAULT_STT = "openai:gpt-4o-mini-transcribe"

# Groq's adapter is ``groq:<model>``. This repo names no Groq speech model,
# so Groq is not chosen until ``stt`` is set to a full spec.
_STT_ADAPTERS = frozenset({"deepseek", "openai", "gemini", "groq"})
_AUTO_STT = {
    "deepseek": "deepseek",
    "gemini": "gemini:gemini-3.5-flash-lite",
    "openai": HISTORICAL_DEFAULT_STT,
}
_FALLBACK_VENDORS = ("deepseek", "gemini", "groq", "openai")


def _key_env_name(config: Config, vendor: str) -> str:
    names = list((getattr(config, "key_envs", None) or {}).get(vendor) or [])
    if names:
        return str(names[0])
    return {
        "openai": "OPENAI_API_KEY",
        "gemini": "GEMINI_API_KEY",
        "deepseek": "DEEPSEEK_API_KEY",
        "openai-compatible": "OPENAI_COMPATIBLE_API_KEY",
    }.get(vendor, f"{vendor.upper().replace('-', '_')}_API_KEY")


def _has_stt_key(config: Config, vendor: str) -> bool:
    api_key = getattr(config, "api_key", None)
    if not callable(api_key):
        return False
    return bool(api_key(vendor))


def _candidate_vendors(config: Config) -> list[str]:
    planner, _ = split_spec(str(getattr(config, "provider", "") or ""))
    order: list[str] = []
    if planner in _STT_ADAPTERS:
        order.append(planner)
    for vendor in _FALLBACK_VENDORS:
        if vendor not in order:
            order.append(vendor)
    return order


def _join_or(names: list[str]) -> str:
    if not names:
        return "an API key"
    if len(names) == 1:
        return names[0]
    return ", ".join(names[:-1]) + ", or " + names[-1]


def resolve_stt_spec(config: Config) -> str:
    """Speech spec for one brain or CLI run.

    A value other than the historical default is used as written. The default
    stays when that vendor's key is set. Otherwise the first vendor with a key
    and a known spec is used: the planner's vendor, then deepseek, gemini,
    groq, openai. Groq is in that order and is skipped until a model id exists
    in this repo.
    """
    spec = str(getattr(config, "stt", "") or HISTORICAL_DEFAULT_STT).strip() or HISTORICAL_DEFAULT_STT
    if spec != HISTORICAL_DEFAULT_STT:
        return spec
    if _has_stt_key(config, "openai"):
        return spec
    for vendor in _candidate_vendors(config):
        chosen = _AUTO_STT.get(vendor)
        if chosen and _has_stt_key(config, vendor):
            return chosen
    names: list[str] = []
    for vendor in ("deepseek", "gemini", "openai"):
        name = _key_env_name(config, vendor)
        if name not in names:
            names.append(name)
    raise RuntimeError(f"no speech-to-text key (set {_join_or(names)})")


def user_stt_error(exc: BaseException) -> str:
    """Banner text. Names the speech service and the reason. No traceback, no key."""
    reason = " ".join(redact(str(exc)).split())
    if not reason:
        reason = "the speech service failed"
    if not reason.startswith("Cannot transcribe"):
        reason = f"Cannot transcribe: {reason}"
    return reason[:300]


class OpenAITranscription:
    def __init__(
        self,
        model: str,
        api_key: str | None,
        base_url: str,
        vendor: str = "openai",
        key_name: str = "OPENAI_API_KEY",
    ):
        self.model = model
        self.vendor = vendor
        self.name = f"{vendor}:{model}"
        self._key = api_key
        self._key_name = key_name
        self.base_url = base_url
        self.last_ms = 0.0

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        if not self._key and self.vendor not in KEYLESS_VENDORS:
            raise RuntimeError(f"no API key for STT {self.name} (set {self._key_name})")
        t0 = time.perf_counter()
        resp = await client(self.base_url).post(
            f"{self.base_url}/audio/transcriptions",
            headers={"authorization": f"Bearer {self._key}"} if self._key else {},
            data={"model": self.model, "response_format": "json"},
            files={"file": ("audio.wav", pcm_to_wav(pcm, rate), "audio/wav")},
            timeout=httpx.Timeout(30.0),
        )
        self.last_ms = (time.perf_counter() - t0) * 1000
        if resp.status_code >= 400:
            detail = _safe_error_text(resp.content, 200)
            if self._key:
                detail = redact(detail, extra=(self._key,))
            raise RuntimeError(f"STT HTTP {resp.status_code}: {detail}")
        return (resp.json().get("text") or "").strip()


class GeminiTranscription:
    _PROMPT = (
        "Transcribe this audio verbatim. Return only the spoken words, "
        "or an empty string if there is no speech."
    )

    def __init__(self, model: str, api_key: str | None, base_url: str, key_name: str = "GEMINI_API_KEY"):
        self.model = (model or "gemini-3.5-flash-lite").removeprefix("models/")
        self.name = f"gemini:{self.model}"
        self._key = api_key
        self._key_name = key_name
        self.base_url = base_url
        self.last_ms = 0.0

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        if not self._key:
            raise RuntimeError(f"no API key for STT {self.name} (set {self._key_name})")
        audio_b64 = base64.b64encode(pcm_to_wav(pcm, rate)).decode("ascii")
        payload = {
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"inline_data": {"mime_type": "audio/wav", "data": audio_b64}},
                        {"text": self._PROMPT},
                    ],
                }
            ],
            "generationConfig": {"temperature": 0.0, "maxOutputTokens": 256},
        }
        t0 = time.perf_counter()
        resp = await client(self.base_url).post(
            f"{self.base_url}/models/{self.model}:generateContent",
            headers={"x-goog-api-key": self._key, "content-type": "application/json"},
            json=payload,
            timeout=httpx.Timeout(30.0),
        )
        self.last_ms = (time.perf_counter() - t0) * 1000
        if resp.status_code >= 400:
            detail = _safe_error_text(resp.content, 200)
            if self._key:
                detail = redact(detail, extra=(self._key,))
            raise RuntimeError(f"STT HTTP {resp.status_code}: {detail}")
        parts = [
            part.get("text", "")
            for cand in resp.json().get("candidates", [])
            for part in cand.get("content", {}).get("parts", [])
            if part.get("text") and not part.get("thought")
        ]
        return "".join(parts).strip()


class DeepSeekTranscription:
    """Whole-file DeepSeek ASR. ``partials`` is false: the pipeline waits for the utterance."""

    partials = False
    MAX_SECONDS = 120

    def __init__(self, api_key: str | None, base_url: str):
        self.name = "deepseek"
        self.vendor = "deepseek"
        self._key = api_key
        self.base_url = base_url
        self.last_ms = 0.0

    def _endpoint(self) -> tuple[str, str]:
        base = (self.base_url or "https://api.deepseek.com").strip() or "https://api.deepseek.com"
        origin = _origin(base)
        return origin, f"{origin}/v1/tools/asr"

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        if len(pcm) < 2:
            return ""
        if not self._key:
            raise RuntimeError("DeepSeek speech: no DEEPSEEK_API_KEY")
        if rate <= 0:
            raise RuntimeError("DeepSeek speech: audio has no sample rate")
        if len(pcm) // 2 > self.MAX_SECONDS * rate:
            raise RuntimeError("DeepSeek speech: audio is longer than 120 seconds")
        origin, url = self._endpoint()
        t0 = time.perf_counter()
        resp = await client(origin).post(
            url,
            headers={"Authorization": f"Bearer {self._key}"},
            files={"file": ("audio.wav", pcm_to_wav(pcm, rate), "audio/wav")},
            timeout=httpx.Timeout(30.0),
        )
        self.last_ms = (time.perf_counter() - t0) * 1000
        if resp.status_code >= 400:
            detail = redact(_safe_error_text(resp.content, 180), extra=(self._key,))
            raise RuntimeError(f"DeepSeek speech: HTTP {resp.status_code}: {detail}")
        try:
            data = resp.json()
        except ValueError:
            raise RuntimeError("DeepSeek speech: the response was not JSON") from None
        text = data.get("text") if isinstance(data, dict) else None
        return text.strip() if isinstance(text, str) else ""


class FakeSTT:
    def __init__(self, text: str = ""):
        self.text = text
        self.name = "fake"
        self.calls = 0

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        self.calls += 1
        # Partial transcripts grow with audio length, like a real recognizer.
        words = self.text.split()
        secs = len(pcm) / 2 / rate
        n = max(1, min(len(words), int(secs * 3)))
        return " ".join(words[:n])


def make_stt(spec: str, config: Config) -> STT:
    vendor, model = split_spec(spec)
    if vendor == "fake":
        return FakeSTT(model)
    if vendor == "deepseek":
        # The ASR API has no model id. ``deepseek`` and ``deepseek:`` are the spec.
        return DeepSeekTranscription(config.api_key("deepseek"), config.base_url("deepseek"))
    if vendor in {"openai", "groq", "openai-compatible"}:
        return OpenAITranscription(
            model,
            config.api_key(vendor),
            config.base_url(vendor),
            vendor,
            _key_env_name(config, vendor),
        )
    if vendor == "gemini":
        return GeminiTranscription(
            model,
            config.api_key("gemini"),
            config.base_url("gemini"),
            _key_env_name(config, "gemini"),
        )
    raise ValueError(f"unknown STT {spec!r}")
