"""Audio: sources (WAV, mic), energy VAD, pluggable STT, voice pipeline."""
from .sources import mic_chunks, read_wav, wav_chunks, write_wav
from .stt import FakeSTT, make_stt, resolve_stt_spec
from .vad import EnergyVAD, rms_dbfs
from .voice import VoiceEvent, VoicePipeline

__all__ = [
    "EnergyVAD", "FakeSTT", "VoiceEvent", "VoicePipeline", "load_stt", "make_stt", "mic_chunks",
    "read_wav", "rms_dbfs", "wav_chunks", "write_wav",
]


def load_stt(config):
    """Speech backend for the brain and the CLI.

    Which spec runs is decided only in ``resolve_stt_spec``.
    """
    return make_stt(resolve_stt_spec(config), config)
