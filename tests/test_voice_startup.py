import asyncio
import math
import struct
import wave
from types import SimpleNamespace

import pytest

from freefall import audio
from freefall.cli import _voice_start


def test_voice_startup_propagates_missing_audio_file(tmp_path):
    async def scenario():
        brain = SimpleNamespace()
        args = SimpleNamespace(voice_file=str(tmp_path / "missing.wav"))
        cfg = SimpleNamespace(stt="fake:fixture", partial_every_s=0.3)
        try:
            with pytest.raises(FileNotFoundError, match="missing.wav"):
                await asyncio.wait_for(_voice_start(args, cfg, None, brain, lambda _: None), 0.5)
        finally:
            await asyncio.gather(brain._voice_task, return_exceptions=True)

    asyncio.run(scenario())


def test_cancelling_voice_startup_stops_the_audio_worker(monkeypatch):
    async def scenario():
        started = asyncio.Event()
        stopped = asyncio.Event()

        async def blocked_file(*args, **kwargs):
            try:
                started.set()
                await asyncio.Future()
                yield b"", 16_000
            finally:
                stopped.set()

        monkeypatch.setattr(audio, "wav_chunks", blocked_file)
        brain = SimpleNamespace()
        args = SimpleNamespace(voice_file="fixture.wav")
        cfg = SimpleNamespace(stt="fake:fixture", partial_every_s=0.3)
        startup = asyncio.create_task(_voice_start(args, cfg, None, brain, lambda _: None))
        try:
            await asyncio.wait_for(started.wait(), 1)
            startup.cancel()
            with pytest.raises(asyncio.CancelledError):
                await startup
            assert stopped.is_set()
        finally:
            brain._voice_task.cancel()
            await asyncio.gather(brain._voice_task, return_exceptions=True)

    asyncio.run(scenario())


def test_voice_startup_reports_transcription_failure(tmp_path, monkeypatch):
    """A WAV that reaches STT must not look like silence when transcription fails."""
    path = tmp_path / "tone.wav"
    rate = 16000
    n = rate // 2
    pcm = b"".join(struct.pack("<h", int(8000 * math.sin(2 * math.pi * 440 * i / rate))) for i in range(n))
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(2)
        handle.setframerate(rate)
        handle.writeframes(pcm)

    class Boom:
        name = "boom"

        async def transcribe(self, pcm, rate):
            raise RuntimeError("STT HTTP 404: not found")

    monkeypatch.setattr(audio, "make_stt", lambda spec, cfg: Boom())

    async def scenario():
        brain = SimpleNamespace()
        args = SimpleNamespace(voice_file=str(path))
        cfg = SimpleNamespace(stt="openai-compatible:deepseek-flash", partial_every_s=10)
        try:
            with pytest.raises(RuntimeError, match="STT HTTP 404"):
                await _voice_start(args, cfg, None, brain, lambda _: None)
        finally:
            task = getattr(brain, "_voice_task", None)
            if task is not None:
                await asyncio.gather(task, return_exceptions=True)

    asyncio.run(scenario())
