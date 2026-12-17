import array
import asyncio
import json
import math

from freefall.audio import EnergyVAD, FakeSTT, VoicePipeline, read_wav, write_wav
from freefall.audio.sources import resample, wav_chunks
from freefall.cli import build_parser, main
from freefall.decide.fake import FakeDecider

RATE = 16000


def tone(seconds, amp=8000, freq=220):
    n = int(RATE * seconds)
    return array.array("h", (int(amp * math.sin(2 * math.pi * freq * i / RATE)) for i in range(n))).tobytes()


def silence(seconds):
    return b"\x00\x00" * int(RATE * seconds)


def test_vad_finds_one_utterance():
    vad = EnergyVAD(rate=RATE)
    pcm = silence(0.5) + tone(1.0) + silence(1.0)
    events = []
    step = RATE * 30 // 1000 * 2
    for i in range(0, len(pcm), step):
        events += vad.feed(pcm[i : i + step])
    kinds = [e.kind for e in events if e.kind != "speech"]
    assert kinds == ["start", "end"]
    end = [e for e in events if e.kind == "end"][0]
    assert 0.9 < len(end.pcm) / 2 / RATE < 2.0


def test_vad_wav_hangover_uses_actual_samples(tmp_path):
    rate = 22050
    chunk = rate * 30 // 1000  # 661 samples, slightly less than 30 ms
    path = tmp_path / "speech.wav"
    write_wav(path, b"\x00\x20" * (4 * chunk) + bytes(2 * 17 * chunk), rate)
    vad = EnergyVAD(rate=rate)

    async def boundaries():
        events = []
        async for pcm, _ in wav_chunks(path, realtime=False):
            events.extend((e.kind, e.t) for e in vad.feed(pcm) if e.kind != "speech")
        return events

    # Three chunks fall short of 90 ms, but 17 silent chunks exceed 500 ms.
    assert asyncio.run(boundaries()) == [("start", 4 * chunk / rate), ("end", 21 * chunk / rate)]


def test_vad_counts_partial_milliseconds_at_thresholds():
    rate = 44100
    vad = EnergyVAD(rate=rate)
    voiced = b"\x00\x20"
    assert not vad.feed(voiced * 3968)  # One sample short of 90 ms.
    start, = vad.feed(voiced)
    assert (start.kind, start.t) == ("start", 0.09)
    speech, = vad.feed(bytes(2 * 22049))  # One sample short of 500 ms.
    assert speech.kind == "speech"
    assert [(e.kind, e.t) for e in vad.feed(bytes(2))] == [("speech", 0.59), ("end", 0.59)]


def test_vad_flush_timestamp_includes_idle_samples():
    vad = EnergyVAD(rate=RATE)
    for _ in range(1000):
        vad.feed(bytes(2 * 17))
    vad.feed(tone(0.09))
    end, = vad.flush()
    assert end.t == (17000 + 1440) / RATE


def test_wav_roundtrip_and_resample(tmp_path):
    path = tmp_path / "a.wav"
    write_wav(path, tone(0.2), RATE)
    pcm, rate = read_wav(path)
    assert rate == RATE and len(pcm) == len(tone(0.2))
    assert abs(len(resample(pcm, RATE, 24000)) / 2 - 0.2 * 24000) <= 2


def test_voice_pipeline_acts_before_utterance_ends(tmp_path):
    path = tmp_path / "speech.wav"
    write_wav(path, silence(0.3) + tone(2.5) + silence(0.8), RATE)
    intents, finals = [], []
    pipe = VoicePipeline(
        FakeSTT("search for jev in the browser please"),
        FakeDecider({"addressed_to_agent": 0.95, "intent_complete": 0.9}),
        partial_every_s=0.3,
        on_intent=intents.append,
        on_final=finals.append,
    )
    events = asyncio.run(pipe.run(wav_chunks(path, realtime=True, chunk_ms=30)))
    intent = [e for e in events if e.kind == "intent"]
    final = [e for e in events if e.kind == "final"]
    assert intent and final
    assert intent[0].t < final[0].t  # started acting before the final transcript
    assert intents[0] != finals[0]  # the intent came from a partial
    assert finals == ["search for jev in the browser please"]


def test_voice_pipeline_ignores_background_talk(tmp_path):
    path = tmp_path / "talk.wav"
    write_wav(path, tone(0.8) + silence(0.8), RATE)
    intents = []
    pipe = VoicePipeline(FakeSTT("yeah see you tomorrow"), FakeDecider({"addressed_to_agent": 0.1}), on_intent=intents.append)
    events = asyncio.run(pipe.run(wav_chunks(path, realtime=False)))
    assert intents == [] and [e.kind for e in events][-1] == "ignored"


def test_voice_pipeline_ignores_speech_when_the_decider_fails(tmp_path):
    path = tmp_path / "talk.wav"
    write_wav(path, tone(0.8) + silence(0.8), RATE)

    class Broken(FakeDecider):
        async def decide(self, questions, **kw):
            raise RuntimeError("offline")

    intents, finals = [], []
    pipe = VoicePipeline(FakeSTT("delete the folder"), Broken(), on_intent=intents.append, on_final=finals.append)
    events = asyncio.run(pipe.run(wav_chunks(path, realtime=False)))
    assert intents == [] and finals == [] and [e.kind for e in events][-1] == "ignored"
    # No decider configured still means every utterance is for the agent.
    finals = []
    pipe = VoicePipeline(FakeSTT("open mail"), None, on_final=finals.append)
    asyncio.run(pipe.run(wav_chunks(path, realtime=False)))
    assert finals == ["open mail"]


def test_cli_parser_and_replay(tmp_path, capsys):
    args = build_parser().parse_args(["run", "--text", "x", "--provider", "fake:s"])
    assert args.live is False and args.text == "x"
    run = tmp_path / "r.jsonl"
    lines = [
        {"t": 0, "type": "session", "provider": "fake:s", "decider": "local", "live": False},
        {"t": 0.1, "type": "turn", "turn": 1, "frame_seq": 1},
        {"t": 0.5, "type": "turn_done", "turn": 1, "text": "click 1 1\n"},
        {"t": 0.6, "type": "timing", "turn": 1, "index": 1, "command": "click 1 1", "frame_t": 0.0,
         "request_t": 0.1, "headers_t": 0.2, "line_start_t": 0.3, "line_done_t": 0.35, "dispatched_t": 0.4,
         "app_response_t": None, "feedback_t": None, "extra": {}},
        {"t": 0.7, "type": "run_done", "status": "done", "summary": "ok"},
    ]
    run.write_text("\n".join(json.dumps(x) for x in lines) + "\n", encoding="utf-8")
    assert main(["replay", str(run)]) == 0
    out = capsys.readouterr().out
    assert "click 1 1" in out and "done: ok" in out and "400" in out


def test_voice_source_failure_is_reported_not_hung(monkeypatch):
    """A mic source that fails (e.g. sounddevice missing) must end the wait
    with its error instead of hanging the run silently. No real microphone:
    the source is a stub that raises."""
    import types

    import pytest

    from freefall import audio, cli
    from freefall.config import Config

    async def broken_mic(*_a, **_k):
        raise RuntimeError("live mic needs the voice extra")
        yield  # pragma: no cover - makes this an async generator

    monkeypatch.setattr(audio, "mic_chunks", broken_mic)
    cfg = Config()
    cfg.stt = "fake:hi"
    args = types.SimpleNamespace(voice_file=None)
    brain = types.SimpleNamespace()

    async def go():
        return await asyncio.wait_for(cli._voice_start(args, cfg, FakeDecider(), brain, lambda _line: None), 2)

    with pytest.raises(RuntimeError, match="live mic needs the voice extra"):
        asyncio.run(go())


def test_gemini_stt_mocked(monkeypatch):
    from unittest.mock import patch

    import httpx

    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    monkeypatch.setenv("GEMINI_API_KEY", "test-key")
    seen = {}

    def handler(req: httpx.Request) -> httpx.Response:
        seen["url"] = str(req.url)
        seen["key"] = req.headers.get("x-goog-api-key")
        body = json.loads(req.content)
        seen["mime"] = body["contents"][0]["parts"][0]["inline_data"]["mime_type"]
        return httpx.Response(200, json={"candidates": [{"content": {"parts": [{"text": "open settings"}]}}]})

    mock_client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    try:
        with patch.object(stt_mod, "client", return_value=mock_client):
            rec = stt_mod.make_stt("gemini:gemini-3.5-flash-lite", Config())
            text = asyncio.run(rec.transcribe(tone(0.1), RATE))
    finally:
        asyncio.run(mock_client.aclose())

    assert text == "open settings"
    assert seen["url"].endswith("/models/gemini-3.5-flash-lite:generateContent")
    assert seen["key"] == "test-key"
    assert seen["mime"] == "audio/wav"


def _stt_capture(monkeypatch, spec, env=None):
    """Transcribe through a mocked endpoint and return (text, headers seen)."""
    from unittest.mock import patch

    import httpx

    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    for name in ("OPENAI_API_KEY", "OPENAI_COMPATIBLE_API_KEY"):
        monkeypatch.delenv(name, raising=False)
    for name, value in (env or {}).items():
        monkeypatch.setenv(name, value)
    seen = {}

    def handler(req: httpx.Request) -> httpx.Response:
        seen["url"] = str(req.url)
        seen["auth"] = req.headers.get("authorization")
        return httpx.Response(200, json={"text": "open notes"})

    mock_client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    try:
        with patch.object(stt_mod, "client", return_value=mock_client):
            rec = stt_mod.make_stt(spec, Config())
            text = asyncio.run(rec.transcribe(tone(0.1), RATE))
    finally:
        asyncio.run(mock_client.aclose())
    return text, seen


def test_openai_compatible_stt_works_without_a_key(monkeypatch):
    text, seen = _stt_capture(monkeypatch, "openai-compatible:local-stt")
    assert text == "open notes"
    assert seen["url"] == "http://localhost:8000/v1/audio/transcriptions"
    assert seen["auth"] is None  # no "Bearer None" sent to a keyless server


def test_openai_compatible_stt_sends_a_key_when_set(monkeypatch):
    _, seen = _stt_capture(monkeypatch, "openai-compatible:local-stt", {"OPENAI_COMPATIBLE_API_KEY": "test-key"})
    assert seen["auth"] == "Bearer test-key"


def test_hosted_openai_stt_still_needs_a_key(monkeypatch):
    import pytest

    with pytest.raises(RuntimeError, match="no API key for STT openai:gpt-4o-mini-transcribe"):
        _stt_capture(monkeypatch, "openai:gpt-4o-mini-transcribe")
    with pytest.raises(RuntimeError, match="OPENAI_API_KEY"):
        _stt_capture(monkeypatch, "openai:gpt-4o-mini-transcribe")


_STT_ENV = (
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "CLAUDE_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENAI_COMPATIBLE_API_KEY",
    "GROQ_API_KEY",
    "DEEPGRAM_API_KEY",
    "DASHSCOPE_API_KEY",
    "TYPESAFE_API_KEY",
    "FREEFALL_DEXTER_KEY",
    "FREEFALL_DEEPSEEK_BASE_URL",
    "FREEFALL_OPENAI_BASE_URL",
    "FREEFALL_GEMINI_BASE_URL",
    "FREEFALL_STT",
)


def _clear_stt_env(monkeypatch):
    for name in _STT_ENV:
        monkeypatch.delenv(name, raising=False)


def _deepseek_client(monkeypatch, handler):
    from unittest.mock import patch

    import httpx

    from freefall.audio import stt as stt_mod

    mock_client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    return stt_mod, patch.object(stt_mod, "client", return_value=mock_client), mock_client


def test_deepseek_stt_posts_wav_and_reads_text(monkeypatch):
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    seen = {}

    def handler(req):
        import httpx

        seen["url"] = str(req.url)
        seen["auth"] = req.headers.get("authorization")
        seen["body"] = req.content
        return httpx.Response(200, json={"request_id": "req_1", "text": " open notes ", "duration_ms": 400})

    stt_mod, patched, mock_client = _deepseek_client(monkeypatch, handler)
    try:
        with patched:
            rec = stt_mod.make_stt("deepseek", Config())
            text = asyncio.run(rec.transcribe(tone(0.1), RATE))
            bare = stt_mod.make_stt("deepseek:", Config())
            assert bare.name == "deepseek" and bare.partials is False
    finally:
        asyncio.run(mock_client.aclose())

    assert text == "open notes"
    assert seen["url"] == "https://api.deepseek.com/v1/tools/asr"
    assert seen["auth"] == "Bearer test-key"
    assert b'name="file"' in seen["body"]
    assert b'filename="audio.wav"' in seen["body"]
    assert b'name="model"' not in seen["body"]
    assert b"RIFF" in seen["body"] and b"WAVE" in seen["body"]
    assert b"test-key" not in seen["body"]


def test_deepseek_stt_uses_the_host_of_a_custom_base_url(monkeypatch):
    import httpx

    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    seen = {}

    def handler(req):
        seen["url"] = str(req.url)
        return httpx.Response(200, json={"text": "ok"})

    stt_mod, patched, mock_client = _deepseek_client(monkeypatch, handler)
    cfg = Config()
    cfg.base_urls["deepseek"] = "https://asr.example.com/v1"
    try:
        with patched:
            rec = stt_mod.make_stt("deepseek", cfg)
            text = asyncio.run(rec.transcribe(tone(0.05), RATE))
    finally:
        asyncio.run(mock_client.aclose())
    assert text == "ok"
    assert seen["url"] == "https://asr.example.com/v1/tools/asr"


def test_deepseek_stt_missing_key_names_the_env(monkeypatch):
    import pytest

    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    called = {"n": 0}

    def handler(_req):
        import httpx

        called["n"] += 1
        return httpx.Response(200, json={"text": "nope"})

    _stt_mod, patched, mock_client = _deepseek_client(monkeypatch, handler)
    try:
        with patched:
            rec = stt_mod.make_stt("deepseek", Config())
            with pytest.raises(RuntimeError, match="DEEPSEEK_API_KEY"):
                asyncio.run(rec.transcribe(tone(0.05), RATE))
            assert asyncio.run(rec.transcribe(b"", 24000)) == ""
    finally:
        asyncio.run(mock_client.aclose())
    assert called["n"] == 0


def test_deepseek_stt_refuses_audio_over_120_seconds_locally(monkeypatch):
    import pytest

    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    called = {"n": 0}

    def handler(_req):
        import httpx

        called["n"] += 1
        return httpx.Response(200, json={"text": "too long"})

    stt_mod, patched, mock_client = _deepseek_client(monkeypatch, handler)
    rate = 200
    try:
        with patched:
            rec = stt_mod.make_stt("deepseek", Config())
            with pytest.raises(RuntimeError, match="120 seconds"):
                asyncio.run(rec.transcribe(b"\x01\x00" * (121 * rate), rate))
            assert asyncio.run(rec.transcribe(b"\x01\x00" * (120 * rate), rate)) == "too long"
    finally:
        asyncio.run(mock_client.aclose())
    assert called["n"] == 1


def test_deepseek_stt_scrubs_the_key_from_an_http_error(monkeypatch):
    import httpx
    import pytest

    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")

    def handler(_req):
        return httpx.Response(401, json={"error": {"message": "rejected test-key"}})

    stt_mod, patched, mock_client = _deepseek_client(monkeypatch, handler)
    try:
        with patched:
            rec = stt_mod.make_stt("deepseek", Config())
            with pytest.raises(RuntimeError) as caught:
                asyncio.run(rec.transcribe(tone(0.05), RATE))
    finally:
        asyncio.run(mock_client.aclose())
    message = str(caught.value)
    assert message.startswith("DeepSeek speech: HTTP 401:")
    assert "test-key" not in message
    assert "[redacted]" in message
    banner = stt_mod.user_stt_error(caught.value)
    assert banner.startswith("Cannot transcribe: DeepSeek speech: HTTP 401:")
    assert "test-key" not in banner
    assert "Traceback" not in banner


def test_default_stt_uses_deepseek_when_that_is_the_only_key(monkeypatch):
    from freefall.audio import load_stt
    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    cfg = Config()
    cfg.provider = "deepseek:deepseek-flash"
    assert cfg.stt == "openai:gpt-4o-mini-transcribe"
    assert stt_mod.resolve_stt_spec(cfg) == "deepseek"
    assert load_stt(cfg).name == "deepseek"
    cfg.provider = "openrouter:google/gemini-3.1-flash-lite"
    assert stt_mod.resolve_stt_spec(cfg) == "deepseek"


def test_default_stt_prefers_the_planner_when_that_vendor_can_hear(monkeypatch):
    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    monkeypatch.setenv("GEMINI_API_KEY", "test-key")
    cfg = Config()
    cfg.provider = "gemini:gemini-3.1-flash-lite"
    assert stt_mod.resolve_stt_spec(cfg) == "gemini:gemini-3.5-flash-lite"


def test_default_stt_keeps_openai_when_its_key_exists(monkeypatch):
    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("OPENAI_API_KEY", "test-key")
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    cfg = Config()
    cfg.provider = "deepseek:deepseek-flash"
    assert stt_mod.resolve_stt_spec(cfg) == "openai:gpt-4o-mini-transcribe"


def test_explicit_openai_stt_is_not_replaced_by_deepseek(monkeypatch):
    import pytest

    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    cfg = Config()
    cfg.provider = "deepseek:deepseek-flash"
    cfg.stt = "openai:gpt-4o-transcribe"
    assert stt_mod.resolve_stt_spec(cfg) == "openai:gpt-4o-transcribe"
    with pytest.raises(RuntimeError, match="OPENAI_API_KEY"):
        asyncio.run(stt_mod.make_stt(stt_mod.resolve_stt_spec(cfg), cfg).transcribe(tone(0.05), RATE))


def test_default_stt_without_any_key_names_the_missing_keys(monkeypatch):
    import pytest

    from freefall.audio import stt as stt_mod
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    cfg = Config()
    with pytest.raises(RuntimeError, match="DEEPSEEK_API_KEY") as caught:
        stt_mod.resolve_stt_spec(cfg)
    assert "OPENAI_API_KEY" in str(caught.value)
    banner = stt_mod.user_stt_error(caught.value)
    assert banner.startswith("Cannot transcribe: no speech-to-text key")


def test_deepseek_partials_are_not_sent_until_the_utterance_ends(monkeypatch, tmp_path):
    import httpx

    from freefall.audio import VoicePipeline
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    calls = {"n": 0}

    def handler(_req):
        calls["n"] += 1
        return httpx.Response(200, json={"request_id": "r", "text": "open the notes please", "duration_ms": 800})

    stt_mod, patched, mock_client = _deepseek_client(monkeypatch, handler)
    path = tmp_path / "talk.wav"
    write_wav(path, silence(0.2) + tone(1.0) + silence(0.8), RATE)

    async def paced():
        async for chunk in wav_chunks(path, realtime=False):
            yield chunk
            await asyncio.sleep(0)

    class Counting:
        name = "counting"

        def __init__(self):
            self.calls = 0

        async def transcribe(self, pcm, rate):
            self.calls += 1
            return "open the notes please"

    finals = []
    others = []
    counting = Counting()
    try:
        with patched:
            rec = stt_mod.make_stt("deepseek", Config())
            pipe = VoicePipeline(rec, None, partial_every_s=0, on_final=finals.append)
            asyncio.run(pipe.run(paced()))
            pipe2 = VoicePipeline(counting, None, partial_every_s=0, on_final=others.append)
            asyncio.run(pipe2.run(paced()))
    finally:
        asyncio.run(mock_client.aclose())
    assert calls["n"] == 1
    assert finals == ["open the notes please"]
    assert counting.calls > 1
    assert others == ["open the notes please"]


def test_released_mic_chunks_are_one_transcript(monkeypatch):
    """The brain transcribes the whole released utterance once, the same string a task starts from."""
    from freefall.config import Config

    _clear_stt_env(monkeypatch)
    monkeypatch.setenv("DEEPSEEK_API_KEY", "test-key")
    calls = {"n": 0}

    def handler(req):
        import httpx

        calls["n"] += 1
        body = req.content
        assert b'name="file"' in body and b"RIFF" in body and b"WAVE" in body
        assert b'name="model"' not in body
        assert b"test-key" not in body
        return httpx.Response(200, json={"request_id": "req_talk", "text": " Hello, this is a test. ", "duration_ms": 2800})

    stt_mod, patched, mock_client = _deepseek_client(monkeypatch, handler)
    # Short packets, the size the microphone queues, including a tail under 40 ms.
    packets = [tone(0.01) for _ in range(8)] + [tone(0.004)]
    pcm = b"".join(packets)
    try:
        with patched:
            rec = stt_mod.make_stt("deepseek", Config())
            text = asyncio.run(rec.transcribe(pcm, RATE))
    finally:
        asyncio.run(mock_client.aclose())
    assert calls["n"] == 1
    assert text == "Hello, this is a test."
    assert rec.partials is False
