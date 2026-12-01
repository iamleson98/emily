# Test fixtures

`speech_en.wav` is synthetic speech (16 kHz, mono, 16-bit, 2.8 s) made with the
Kokoro model (Apache-2.0), voice `af_heart`. It is not a human recording. Rebuild it with
`cargo run --release -p emily-tts --example make_fixture` and resample with ffmpeg.
Never commit real voice recordings here.
