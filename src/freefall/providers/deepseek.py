"""DeepSeek chat completions. One model table; thinking stays off.

The official base URL is ``https://api.deepseek.com`` with no ``/v1``. This
adapter appends ``/chat/completions``. Checked 2026-12: ``deepseek-flash`` is
served by DeepSeek-V4.1-Flash and accepts JPEG, PNG, GIF and WebP.

Other adapters yield text as it arrives. This one holds the whole reply until
``finish_reason`` is ``stop``, then yields it once. An empty reply, a truncated
reply, a stream that dies mid-line, or an API error therefore never becomes
command text. ``delta.reasoning_content`` is ignored.
"""
from __future__ import annotations

from typing import AsyncIterator, Sequence

from ..commands import model_space
from ..redact import redact
from ._http import sse_json
from .base import Frame, Message, ProviderError, StreamTiming, ToolSpec
from .openai_compatible import OpenAICompatibleProvider

# Checked against DeepSeek's model docs, 2026-12. Doctor, ping and the vision
# check read these names from here. Call sites do not keep their own copies.
CHECKED = "2026-12"

# Screen planning. The current id is the first entry.
VISION_MODELS = ("deepseek-flash",)

# Text only. A request that includes images is refused before any HTTP call.
TEXT_MODELS = ("deepseek-v4-pro",)

# Temporary compatibility. These ids will disappear. They stay in this table
# so a picture is still accepted, and they are not copied to call sites.
LEGACY_VISION_ALIASES = ("deepseek-v4-flash", "deepseek-v4-flash-vision-exp")


def current_vision_model() -> str:
    """The vision id to use for screen planning."""
    return VISION_MODELS[0]


def vision_model_ids() -> frozenset[str]:
    """Ids that may receive images, including temporary aliases."""
    return frozenset((*VISION_MODELS, *LEGACY_VISION_ALIASES))


class DeepSeekProvider(OpenAICompatibleProvider):
    vendor = "deepseek"

    def __init__(self, model: str, api_key: str | None, base_url: str):
        super().__init__(model, api_key, base_url, vendor="deepseek")
        # Gemini models on a multi-vendor endpoint use a 0-1000 grid. DeepSeek
        # writes screenshot pixels, same as the JPEG the brain already scaled.
        self.coordinate_space = model_space(model)

    def headers(self) -> dict[str, str]:
        if not self._key:
            raise ProviderError("no DeepSeek API key (set DEEPSEEK_API_KEY)")
        return super().headers()

    def payload(self, messages: list[Message], images: Sequence[Frame], max_tokens: int) -> dict:
        body = super().payload(messages, images, max_tokens)
        # Omitting this turns thinking on, and reasoning then consumes max_tokens
        # before any command line. Do not set reasoning_effort, and do not set
        # image detail (the server treats a missing detail as original).
        body["thinking"] = {"type": "disabled"}
        return body

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        if images and self.model not in vision_model_ids():
            raise ProviderError(
                f"{self.model} does not accept images; use {current_vision_model()} from the DeepSeek vision table"
            )
        if not self.base_url:
            raise ProviderError(f"no base URL for {self.vendor}")
        self.timing = StreamTiming()
        headers = self.headers()
        payload = self.payload(messages, images, max_tokens)
        parts: list[str] = []
        finish: str | None = None
        async for ev in sse_json(
            f"{self.base_url}/chat/completions",
            headers=headers,
            payload=payload,
            timing=self.timing,
            base_url=self.base_url,
        ):
            if "error" in ev:
                err = ev["error"]
                msg = err.get("message", "") if isinstance(err, dict) else str(err)
                raise ProviderError(f"deepseek error: {redact(msg)[:200]}")
            for choice in ev.get("choices") or []:
                delta = choice.get("delta") or {}
                # reasoning_content is not command text, even when thinking was requested off.
                text = delta.get("content") if isinstance(delta, dict) else None
                if isinstance(text, str) and text:
                    parts.append(text)
                    self.timing.mark_token()
                reason = choice.get("finish_reason")
                if reason == "length":
                    finish = "length"
                elif isinstance(reason, str) and reason and finish != "length":
                    finish = reason
            usage = ev.get("usage")
            if isinstance(usage, dict):
                self.timing.input_tokens = usage.get("prompt_tokens")
                self.timing.output_tokens = usage.get("completion_tokens")
        if finish != "stop":
            why = "truncated (finish_reason=length)" if finish == "length" else "ended before finish_reason=stop"
            raise ProviderError(f"deepseek reply {why}")
        text = "".join(parts)
        if not text.strip():
            self.timing.mark_done()
            return
        yield text
        self.timing.mark_done()


def create(model: str, config) -> DeepSeekProvider:
    return DeepSeekProvider(model, config.api_key("deepseek"), config.base_url("deepseek"))
