#!/usr/bin/env python3
"""Javis VieNeu-TTS sidecar: a tiny local HTTP server around `vieneu`.

Run with the private venv's python (see docs/research/vieneu.md):

    venv/bin/python vieneu_server.py --port 8771 --parent-pid <pid>

Endpoints (127.0.0.1 only):

    GET  /health            -> 200 {"status": "ok", "voices": [...]} once warm, else 503
    POST /v1/audio/speech   -> raw little-endian int16 mono PCM (audio/L16)
                               JSON body {"input": str, "voice": str, "speed": float?}
                               header X-Sample-Rate: output rate (24000 by default)

Audio is produced at 48 kHz by the model and downsampled to 24 kHz here by default (half the
bytes, same rate as the other Javis voices; speech has no useful content above 12 kHz).
Pass --output-rate 48000 to keep the native rate.

The process exits by itself when its parent dies, so it is never orphaned.
"""
import argparse
import os
import sys
import threading
import time

import numpy as np
import uvicorn
from fastapi import FastAPI, HTTPException
from fastapi.responses import JSONResponse, Response
from pydantic import BaseModel

MAX_INPUT_CHARS = 1000
NATIVE_RATE = 48000
WARMUP_TEXT = "Xin chào."
DEFAULT_VOICE = "Kim Thanh"
SILENCE_P = 0.05  # much shorter pauses than the model default (0.15): brisk daily speech
SPEED_MIN, SPEED_MAX = 0.8, 1.6


class SpeechRequest(BaseModel):
    input: str
    voice: str = ""
    speed: float | None = None


class Engine:
    """The loaded model plus a voice cache; inference is serialised (one ONNX session)."""

    def __init__(self, output_rate: int):
        self.output_rate = output_rate
        self.tts = None
        self.voices: dict[str, dict] = {}
        self.names: list[str] = []
        self.ready = False
        self.error: str | None = None
        self.lock = threading.Lock()

    def load(self) -> None:
        try:
            from vieneu import Vieneu

            t0 = time.monotonic()
            self.tts = Vieneu()
            self.names = [_short(label) for label in _labels(self.tts)]
            self._voice(DEFAULT_VOICE)
            self._synthesize(WARMUP_TEXT, DEFAULT_VOICE, 1.35)  # first calls are slow: pay now
            import librosa  # time-stretch pays ~1.3 s of numba JIT on first use

            librosa.effects.time_stretch(np.zeros(NATIVE_RATE // 2, dtype=np.float32), rate=1.1)
            self.ready = True
            print(f"vieneu ready in {time.monotonic() - t0:.1f}s", flush=True)
        except Exception as e:  # noqa: BLE001 - reported through /health
            self.error = f"{type(e).__name__}: {e}"
            print(f"vieneu failed to load: {self.error}", file=sys.stderr, flush=True)

    def _voice(self, name: str) -> dict:
        name = name or DEFAULT_VOICE
        voice = self.voices.get(name)
        if voice is None:
            voice = self.tts.get_preset_voice(name)
            self.voices[name] = voice
        return voice

    def _synthesize(self, text: str, voice: str, speed: float | None) -> bytes:
        with self.lock:
            wav = np.asarray(
                self.tts.infer(text, voice=self._voice(voice), silence_p=SILENCE_P),
                dtype=np.float32,
            )
            if speed is not None and speed != 1.0 and wav.size:
                import librosa

                # Pitch-preserving; the model itself has no speed control.
                rate = min(max(float(speed), SPEED_MIN), SPEED_MAX)
                wav = librosa.effects.time_stretch(wav, rate=rate)
        if self.output_rate != NATIVE_RATE and wav.size:
            from math import gcd

            from scipy.signal import resample_poly

            g = gcd(self.output_rate, NATIVE_RATE)
            wav = resample_poly(wav, self.output_rate // g, NATIVE_RATE // g)
        pcm = (np.clip(wav, -1.0, 1.0) * 32767.0).astype("<i2")
        return pcm.tobytes()

    def speak(self, text: str, voice: str, speed: float | None) -> bytes:
        return self._synthesize(text, voice, speed)


def _labels(tts) -> list[str]:
    out = []
    for item in tts.list_preset_voices():
        out.append(item[0] if isinstance(item, (tuple, list)) else str(item))
    return out


def _short(label: str) -> str:
    """"Kim Thanh — Nữ · Nam · …" -> "Kim Thanh" (also drops a leading star)."""
    return label.split(" — ")[0].lstrip("⭐ ").strip()


def build_app(engine: Engine) -> FastAPI:
    app = FastAPI(title="javis-vieneu", docs_url=None, redoc_url=None, openapi_url=None)

    @app.get("/health")
    def health():
        if engine.ready:
            return {"status": "ok", "voices": engine.names}
        if engine.error:
            return JSONResponse({"status": "error", "error": engine.error}, status_code=503)
        return JSONResponse({"status": "loading"}, status_code=503)

    @app.post("/v1/audio/speech")
    def speech(req: SpeechRequest):
        if not engine.ready:
            raise HTTPException(503, "model is still loading")
        text = req.input.strip()
        if len(text) > MAX_INPUT_CHARS:
            raise HTTPException(400, f"input is {len(text)} chars; the limit is {MAX_INPUT_CHARS}")
        try:
            pcm = engine.speak(text, req.voice, req.speed) if text else b""
        except ValueError as e:  # unknown voice
            raise HTTPException(400, str(e)) from e
        return Response(
            pcm,
            media_type="audio/L16",
            headers={"X-Sample-Rate": str(engine.output_rate)},
        )

    return app


def watch_parent(pid: int) -> None:
    """Exit when `pid` is gone (it died, or we were re-parented to launchd)."""

    def alive() -> bool:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except PermissionError:
            return True
        return os.getppid() == pid

    def run() -> None:
        while alive():
            time.sleep(1.0)
        print("parent exited; shutting down", flush=True)
        os._exit(0)

    threading.Thread(target=run, name="parent-watchdog", daemon=True).start()


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--port", type=int, default=8771)
    ap.add_argument("--parent-pid", type=int, default=0, help="exit when this process dies")
    ap.add_argument("--output-rate", type=int, default=24000, choices=[24000, 48000])
    args = ap.parse_args()

    if args.parent_pid:
        watch_parent(args.parent_pid)
    engine = Engine(args.output_rate)
    threading.Thread(target=engine.load, name="model-loader", daemon=True).start()
    # The host is deliberately not configurable: the sidecar is for this machine only.
    uvicorn.run(build_app(engine), host="127.0.0.1", port=args.port, log_level="warning")


if __name__ == "__main__":
    main()
