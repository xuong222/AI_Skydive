"""DeepSeek adapter: one model table, thinking off, and bad replies never become commands."""
import asyncio
import json

import httpx
import pytest

from freefall.cli import default_ping_models
from freefall.commands import Command, parse_all
from freefall.config import Config
from freefall.providers import _http, get_provider
from freefall.providers.base import Message, ProviderError
from freefall.providers.deepseek import (
    CHECKED,
    LEGACY_VISION_ALIASES,
    TEXT_MODELS,
    VISION_MODELS,
    current_vision_model,
    vision_model_ids,
)
from freefall.types import Frame

FRAME = Frame(b"jpg", 1280, 800, 0.0)
MSGS = [Message("system", "sys"), Message("user", "do it")]


def sse(events):
    body = "".join(f"data: {json.dumps(e)}\n\n" for e in events) + "data: [DONE]\n\n"
    return httpx.Response(200, content=body.encode(), headers={"content-type": "text/event-stream"})


@pytest.fixture
def mock(monkeypatch):
    seen = []

    def install(handler):
        def wrapped(request):
            seen.append(request)
            return handler(request)

        client = httpx.AsyncClient(transport=httpx.MockTransport(wrapped))
        monkeypatch.setattr(_http, "client", lambda base_url="": client)
        return seen

    return install


def commands(chunks):
    """The brain parses only yielded text. An exception is not a command stream."""
    parsed = parse_all("".join(chunks), width=1280, height=800)
    return [item for item in parsed if isinstance(item, Command)]


def drain(provider, images=(FRAME,)):
    async def go():
        out = []
        try:
            async for chunk in provider.stream(MSGS, images=images, max_tokens=50):
                out.append(chunk)
        except ProviderError as exc:
            return out, exc
        return out, None

    return asyncio.run(go())


def test_model_table_is_the_only_id_source():
    assert CHECKED == "2026-12"
    assert VISION_MODELS == ("deepseek-flash",)
    assert TEXT_MODELS == ("deepseek-v4-pro",)
    assert LEGACY_VISION_ALIASES == ("deepseek-v4-flash", "deepseek-v4-flash-vision-exp")
    assert current_vision_model() == VISION_MODELS[0]
    assert vision_model_ids() == frozenset(VISION_MODELS) | frozenset(LEGACY_VISION_ALIASES)
    assert default_ping_models()["deepseek"] == f"deepseek:{current_vision_model()}"
    planner = get_provider(f"deepseek:{current_vision_model()}", Config())
    assert planner.coordinate_space == "pixels"
    assert planner.name == f"deepseek:{current_vision_model()}"


def test_request_shape_thinking_off_and_reasoning_is_not_a_command(mock, monkeypatch):
    seen = mock(lambda r: sse([
        {"choices": [{"delta": {"reasoning_content": "click 9 9\n", "content": "click 2 2"}}]},
        {"choices": [{"delta": {"content": "\n"}, "finish_reason": "stop"}],
         "usage": {"prompt_tokens": 3, "completion_tokens": 2}},
    ]))
    monkeypatch.setenv("DEEPSEEK_API_KEY", "k")
    provider = get_provider(f"deepseek:{current_vision_model()}", Config())
    chunks, err = drain(provider)
    assert err is None
    parsed = commands(chunks)
    assert len(parsed) == 1 and parsed[0].args["x"] == 2 and parsed[0].args["y"] == 2
    assert all("click 9 9" not in chunk for chunk in chunks)
    body = json.loads(seen[0].content)
    assert seen[0].url.host == "api.deepseek.com"
    assert seen[0].url.path == "/chat/completions"
    assert seen[0].headers["authorization"] == "Bearer k"
    image = body["messages"][-1]["content"][0]["image_url"]
    assert image["url"].startswith("data:image/jpeg;base64,")
    assert "detail" not in image
    assert body["thinking"] == {"type": "disabled"}
    assert "reasoning_effort" not in body
    assert provider.timing.input_tokens == 3 and provider.timing.first_token_at is not None


def test_legacy_alias_may_take_an_image_and_text_model_may_not(mock, monkeypatch):
    seen = mock(lambda r: sse([
        {"choices": [{"delta": {"content": "wait 1\n"}, "finish_reason": "stop"}]},
    ]))
    monkeypatch.setenv("DEEPSEEK_API_KEY", "k")
    legacy = get_provider(f"deepseek:{LEGACY_VISION_ALIASES[0]}", Config())
    assert commands(drain(legacy)[0])
    assert json.loads(seen[0].content)["model"] == LEGACY_VISION_ALIASES[0]
    text_only = get_provider(f"deepseek:{TEXT_MODELS[0]}", Config())
    chunks, err = drain(text_only)
    assert chunks == [] and err is not None and current_vision_model() in str(err)
    assert len(seen) == 1
    chunks, err = drain(text_only, images=())
    assert err is None and [item.verb for item in commands(chunks)] == ["wait"]
    assert len(seen) == 2


def test_missing_key_and_bad_base_url_make_no_request(mock, monkeypatch):
    monkeypatch.delenv("DEEPSEEK_API_KEY", raising=False)
    monkeypatch.delenv("FREEFALL_DEEPSEEK_BASE_URL", raising=False)
    seen = mock(lambda r: sse([]))
    provider = get_provider(f"deepseek:{current_vision_model()}", Config())
    chunks, err = drain(provider, images=())
    assert chunks == [] and err is not None and "DEEPSEEK_API_KEY" in str(err)
    assert seen == []
    assert Config().base_url("deepseek") == "https://api.deepseek.com"
    monkeypatch.setenv("FREEFALL_DEEPSEEK_BASE_URL", "https://user:s3cret-value@example.com/v1")
    with pytest.raises(ValueError) as bad:
        Config().base_url("deepseek")
    assert "s3cret" not in str(bad.value)


def test_empty_truncated_and_api_errors_yield_no_commands(mock, monkeypatch):
    monkeypatch.setenv("DEEPSEEK_API_KEY", "k")
    spec = f"deepseek:{current_vision_model()}"

    def install(events=None, status=200, body=None):
        def handler(request):
            if status >= 400:
                return httpx.Response(status, json=body)
            return sse(events)

        mock(handler)

    install([{"choices": [{"delta": {"content": "  \n"}, "finish_reason": "stop"}]}])
    chunks, err = drain(get_provider(spec, Config()), images=())
    assert err is None and chunks == [] and commands(chunks) == []

    install([{"choices": [{"delta": {"content": "click 10 10\nclick 20 20\n"}, "finish_reason": "length"}]}])
    chunks, err = drain(get_provider(spec, Config()), images=())
    assert chunks == [] and commands(chunks) == []
    assert err is not None and "length" in str(err) and "click 10 10" not in str(err)

    install([
        {"choices": [{"delta": {"content": "click 10 10\n"}}]},
        {"choices": [{"delta": {"content": "cli"}}]},
    ])
    chunks, err = drain(get_provider(spec, Config()), images=())
    assert chunks == [] and commands(chunks) == []
    assert err is not None and "finish_reason=stop" in str(err) and "click 10 10" not in str(err)

    install(status=500, body={"error": {"message": "click 30 30", "code": 500}})
    chunks, err = drain(get_provider(spec, Config()), images=())
    assert chunks == [] and commands(chunks) == []
    assert isinstance(err, ProviderError) and "click 30 30" in str(err)

    install([{"error": {"message": "click 40 40"}}])
    chunks, err = drain(get_provider(spec, Config()), images=())
    assert chunks == [] and commands(chunks) == []
    assert isinstance(err, ProviderError) and "click 40 40" in str(err)
