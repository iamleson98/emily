//! OpenAI cloud text-to-speech.

use std::time::Duration;

use crate::error::TtsError;
use crate::{Speech, TextToSpeech};

/// Default endpoint.
const ENDPOINT: &str = "https://api.openai.com/v1/audio/speech";
/// `response_format: "pcm"` is 24 kHz signed 16-bit little-endian mono.
const PCM_SAMPLE_RATE: u32 = 24_000;

/// OpenAI `/v1/audio/speech`. Uses a blocking client, so call it from `spawn_blocking`.
pub struct OpenAiTts {
    api_key: String,
    model: String,
    voice: String,
    speed: f32,
    endpoint: String,
    /// Built once and reused so connections (TLS sessions) are pooled across sentences.
    client: reqwest::blocking::Client,
}

impl std::fmt::Debug for OpenAiTts {
    // Never print the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiTts")
            .field("model", &self.model)
            .field("voice", &self.voice)
            .field("speed", &self.speed)
            .finish_non_exhaustive()
    }
}

impl OpenAiTts {
    /// `speed` is clamped to the API's 0.25-4.0 range.
    ///
    /// The HTTP client is built once here and reused for every sentence.
    pub fn new(api_key: String, model: String, voice: String, speed: f32) -> Self {
        let speed = if speed.is_finite() {
            speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        Self {
            api_key,
            model,
            voice,
            speed,
            endpoint: ENDPOINT.to_owned(),
            client: build_client(),
        }
    }

    /// Point at a different endpoint (an OpenAI-compatible server, or a test double).
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    fn request_body(&self, text: &str) -> serde_json::Value {
        serde_json::json!({
            "model": self.model,
            "voice": self.voice,
            "input": text,
            "speed": self.speed,
            "response_format": "pcm",
        })
    }
}

/// The shared blocking client. Falls back to a default client (no timeouts set) only if the
/// configured builder fails, which would require a broken TLS backend.
fn build_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not build the configured OpenAI TTS client; using defaults");
            reqwest::blocking::Client::new()
        })
}

/// Convert signed 16-bit little-endian PCM to f32 in -1..1. A dangling odd byte is ignored.
pub(crate) fn pcm_s16le_to_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0)
        .collect()
}

impl TextToSpeech for OpenAiTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Speech {
                samples: Vec::new(),
                sample_rate: PCM_SAMPLE_RATE,
            });
        }
        let resp = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&self.request_body(text))
            .send()
            .map_err(|e| TtsError::Http(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            let snippet: String = body.chars().take(300).collect();
            return Err(TtsError::Http(format!(
                "OpenAI TTS returned HTTP {status}: {snippet}"
            )));
        }
        let bytes = resp.bytes().map_err(|e| TtsError::Http(e.to_string()))?;
        if bytes.len() % 2 != 0 {
            tracing::warn!(
                len = bytes.len(),
                "PCM response has an odd byte count; dropping the last byte"
            );
        }
        Ok(Speech {
            samples: pcm_s16le_to_f32(&bytes),
            sample_rate: PCM_SAMPLE_RATE,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn pcm_conversion() {
        let bytes = [
            0x00, 0x00, 0x00, 0x40, 0x00, 0xC0, 0xFF, 0x7F, 0x00, 0x80, 0x99,
        ];
        let f = pcm_s16le_to_f32(&bytes);
        assert_eq!(f.len(), 5, "odd trailing byte dropped");
        assert_eq!(f[0], 0.0);
        assert_eq!(f[1], 0.5);
        assert_eq!(f[2], -0.5);
        assert!((f[3] - 32_767.0 / 32_768.0).abs() < 1e-9);
        assert_eq!(f[4], -1.0);
        assert!(pcm_s16le_to_f32(&[]).is_empty());
    }

    #[test]
    fn body_shape_and_speed_clamp() {
        let t = OpenAiTts::new("k".into(), "gpt-4o-mini-tts".into(), "alloy".into(), 9.0);
        let body = t.request_body("hi");
        assert_eq!(body["model"], "gpt-4o-mini-tts");
        assert_eq!(body["voice"], "alloy");
        assert_eq!(body["input"], "hi");
        assert_eq!(body["speed"], 4.0);
        assert_eq!(body["response_format"], "pcm");
    }

    #[test]
    fn debug_hides_key() {
        let t = OpenAiTts::new("sk-secret".into(), "m".into(), "v".into(), 1.0);
        assert!(!format!("{t:?}").contains("sk-secret"));
    }

    /// One-shot HTTP server; returns its URL and a handle yielding the raw request.
    fn serve_once(status: &str, body: Vec<u8>) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!(
            "http://{}/v1/audio/speech",
            listener.local_addr().expect("addr")
        );
        let status = status.to_owned();
        let h = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).expect("read");
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).into_owned();
                if let Some(idx) = text.find("\r\n\r\n") {
                    let len = text[..idx]
                        .to_lowercase()
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("content-length: ")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if req.len() >= idx + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            s.write_all(head.as_bytes()).expect("head");
            s.write_all(&body).expect("body");
            String::from_utf8_lossy(&req).into_owned()
        });
        (url, h)
    }

    #[test]
    fn synthesizes_against_local_server() {
        let pcm: Vec<u8> = [0i16, 16_384, -16_384]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let (url, handle) = serve_once("200 OK", pcm);
        let tts = OpenAiTts::new(
            "sk-test".into(),
            "gpt-4o-mini-tts".into(),
            "nova".into(),
            1.2,
        )
        .with_endpoint(url);
        let speech = tts.synthesize("Hello there").expect("speech");
        assert_eq!(speech.sample_rate, 24_000);
        assert_eq!(speech.samples, vec![0.0, 0.5, -0.5]);
        let req = handle.join().expect("server");
        let lower = req.to_lowercase();
        assert!(lower.starts_with("post /v1/audio/speech"));
        assert!(lower.contains("authorization: bearer sk-test"));
        assert!(req.contains(r#""response_format":"pcm""#));
        assert!(req.contains(r#""input":"Hello there""#));
        assert!(req.contains(r#""voice":"nova""#));
    }

    #[test]
    fn http_errors_surface_status_and_body() {
        let (url, handle) = serve_once("401 Unauthorized", br#"{"error":"bad key"}"#.to_vec());
        let tts = OpenAiTts::new("nope".into(), "m".into(), "alloy".into(), 1.0).with_endpoint(url);
        let err = tts.synthesize("hi").expect_err("401");
        let msg = err.to_string();
        assert!(msg.contains("401") && msg.contains("bad key"), "{msg}");
        assert!(!msg.contains("nope"));
        handle.join().expect("server");
    }

    #[test]
    fn empty_text_makes_no_request() {
        let t = OpenAiTts::new("k".into(), "m".into(), "v".into(), 1.0)
            .with_endpoint("http://127.0.0.1:1/");
        assert!(t.synthesize("  ").expect("empty").samples.is_empty());
    }

    #[test]
    fn client_is_built_once_and_connection_is_reused() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!(
            "http://{}/v1/audio/speech",
            listener.local_addr().expect("addr")
        );
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        // Detached keep-alive server: one thread per connection, answering until EOF.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(n) = s.read(&mut chunk) else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        // Requests are small: one read holds the whole request.
                        if !String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
                            continue;
                        }
                        buf.clear();
                        let head = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n";
                        if s.write_all(head.as_bytes()).is_err() || s.write_all(&[0, 0]).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let tts = OpenAiTts::new("k".into(), "m".into(), "v".into(), 1.0).with_endpoint(url);
        for _ in 0..3 {
            assert_eq!(tts.synthesize("hi").expect("speech").samples, vec![0.0]);
        }
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }
}
