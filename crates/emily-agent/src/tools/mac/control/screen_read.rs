//! `screen_read`: the text visible on screen, read locally with Apple's Vision text recognition.
//!
//! A screenshot is taken to a private temp file (deleted afterwards), recognized on the device,
//! and only the compact text goes to the model. Nothing leaves the Mac and no image tokens are
//! spent.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use crate::error::AgentError;
use crate::tools::mac::osa::{self, Lang};
use crate::tools::{Tool, ToolContext, truncate_with_note};

use super::run_program;

/// Output: `{app, id, access}`: the frontmost app's name, the CGWindowID of its first normal
/// on-screen window (or null) and whether Screen Recording is allowed.
pub(super) const WINDOW_SCRIPT: &str = r#"function run(argv) {
  ObjC.import('AppKit');
  ObjC.import('CoreGraphics');
  const front = $.NSWorkspace.sharedWorkspace.frontmostApplication;
  const out = {app: null, id: null, access: true};
  try { out.access = !!$.CGPreflightScreenCaptureAccess(); } catch (e) {}
  if (!front) { return JSON.stringify(out); }
  out.app = ObjC.unwrap(front.localizedName);
  const pid = front.processIdentifier;
  try {
    const raw = $.CGWindowListCopyWindowInfo(17, 0);
    const list = ObjC.deepUnwrap(ObjC.castRefToObject(raw));
    for (const w of list) {
      if (w.kCGWindowOwnerPID !== pid || w.kCGWindowLayer !== 0) { continue; }
      const b = w.kCGWindowBounds || {};
      if ((b.Width || 0) < 60 || (b.Height || 0) < 60) { continue; }
      out.id = w.kCGWindowNumber;
      break;
    }
  } catch (e) {}
  return JSON.stringify(out);
}"#;

/// Argument: the image path. Output: a JSON array of `{t, x, y, w, h}` (Vision's normalized
/// bounding boxes, origin at the bottom left).
pub(super) const OCR_SCRIPT: &str = r#"function run(argv) {
  ObjC.import('Foundation');
  ObjC.import('Vision');
  const url = $.NSURL.fileURLWithPath(argv[0]);
  const handler = $.VNImageRequestHandler.alloc.initWithURLOptions(url, $({}));
  const request = $.VNRecognizeTextRequest.alloc.init;
  request.recognitionLevel = 0;
  request.usesLanguageCorrection = true;
  // Vision defaults to English, which mangles Vietnamese. Prefer Vietnamese + English (Apple's
  // code for Vietnamese is "vi-VT") and let newer systems detect the language; every step is
  // guarded so an older macOS without these properties still reads text.
  try {
    const supported = [];
    const sl = request.supportedRecognitionLanguagesAndReturnError(null);
    for (let i = 0; sl && i < sl.count; i++) { supported.push(ObjC.unwrap(sl.objectAtIndex(i))); }
    const langs = ['vi-VT', 'en-US'].filter(function (l) { return supported.indexOf(l) >= 0; });
    if (langs.length) { request.recognitionLanguages = $(langs); }
  } catch (e) {}
  try { request.automaticallyDetectsLanguage = true; } catch (e) {}
  const ok = handler.performRequestsError($([request]), null);
  if (!ok) { throw new Error('text recognition failed'); }
  const out = [];
  const results = request.results;
  const n = results ? results.count : 0;
  for (let i = 0; i < n; i++) {
    const o = results.objectAtIndex(i);
    const top = o.topCandidates(1).firstObject;
    if (!top) { continue; }
    const b = o.boundingBox;
    out.push({t: ObjC.unwrap(top.string), x: b.origin.x, y: b.origin.y,
              w: b.size.width, h: b.size.height});
  }
  return JSON.stringify(out);
}"#;

const MAX_CHARS: usize = 3000;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
const OCR_TIMEOUT: Duration = Duration::from_secs(15);

const PERMISSION_HINT: &str = "Emily cannot see the screen yet. Tell the user to turn on System \
Settings → Privacy & Security → Screen & System Audio Recording → Emily, then try again.";

#[derive(Debug, Clone, PartialEq)]
struct Obs {
    text: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn parse_observations(raw: &str) -> Result<Vec<Obs>, AgentError> {
    let v: Value = serde_json::from_str(raw)
        .map_err(|_| AgentError::tool("could not read the text recognition result"))?;
    let items = v.as_array().map(Vec::as_slice).unwrap_or_default();
    let num = |o: &Value, k: &str| o.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    Ok(items
        .iter()
        .filter_map(|o| {
            let text = o.get("t")?.as_str()?.trim().to_owned();
            (!text.is_empty()).then(|| Obs {
                text,
                x: num(o, "x"),
                y: num(o, "y"),
                w: num(o, "w"),
                h: num(o, "h"),
            })
        })
        .collect())
}

/// Order observations top to bottom, join those on the same line left to right and drop
/// duplicate consecutive lines.
fn layout_lines(mut obs: Vec<Obs>) -> Vec<String> {
    // Vision's y grows upwards: a larger top edge is higher on screen.
    obs.sort_by(|a, b| (b.y + b.h).total_cmp(&(a.y + a.h)));
    let mut rows: Vec<Vec<Obs>> = Vec::new();
    for o in obs {
        let mid = o.y + o.h / 2.0;
        match rows.last_mut() {
            Some(row) => {
                let first = &row[0];
                let ref_mid = first.y + first.h / 2.0;
                let tol = first.h.min(o.h).max(0.005) * 0.5;
                if (mid - ref_mid).abs() <= tol {
                    row.push(o);
                } else {
                    rows.push(vec![o]);
                }
            }
            None => rows.push(vec![o]),
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for mut row in rows {
        row.sort_by(|a, b| a.x.total_cmp(&b.x));
        let mut line = String::new();
        let mut prev_end: Option<f64> = None;
        for o in &row {
            if let Some(end) = prev_end {
                // A wide gap is a column or table cell, a small one a space.
                line.push_str(if o.x - end > 0.05 { "\t" } else { " " });
            }
            line.push_str(&o.text);
            prev_end = Some(o.x + o.w);
        }
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
    lines
}

fn format_text(raw: &str, header: &str) -> Result<Option<String>, AgentError> {
    let lines = layout_lines(parse_observations(raw)?);
    if lines.is_empty() {
        return Ok(None);
    }
    Ok(Some(truncate_with_note(
        format!("{header}\n{}", lines.join("\n")),
        MAX_CHARS,
    )))
}

/// A private temp directory (mode 0700) holding the screenshot; removed on drop.
struct Capture {
    dir: PathBuf,
    file: PathBuf,
}

impl Capture {
    fn new() -> Result<Self, AgentError> {
        use std::io::Read;
        use std::os::unix::fs::DirBuilderExt;
        let mut seed = [0u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut seed))
            .map_err(|e| AgentError::tool(format!("could not prepare a screenshot: {e}")))?;
        let hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("emily-screen-{}", &hex[..16]));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| AgentError::tool(format!("could not prepare a screenshot: {e}")))?;
        let file = dir.join(format!("{}.png", &hex[16..]));
        Ok(Self { dir, file })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn screencapture(args: &[&str], file: &Path) -> Result<(), AgentError> {
    let mut a: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    a.push(file.as_os_str());
    let out = run_program("/usr/sbin/screencapture", &a, CAPTURE_TIMEOUT).await?;
    let has_image = std::fs::metadata(file)
        .map(|m| m.len() > 0)
        .unwrap_or(false);
    if out.status.success() && has_image {
        Ok(())
    } else {
        Err(AgentError::tool(PERMISSION_HINT))
    }
}

/// The `screen_read` tool.
pub struct ScreenRead;

#[async_trait]
impl Tool for ScreenRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "screen_read".into(),
            description: "Read the text visible on screen (front window by default) with \
                          on-device text recognition. Use when the user asks about something on \
                          screen that is not a web page you can fetch."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "area": {"type": "string", "enum": ["window", "screen"]}
                },
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Let me read the screen.".into())
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }

    // Anything on screen can hold text from the web or from other people.
    fn untrusted(&self) -> bool {
        true
    }

    /// The user's own private text: what it says may not leave the machine unasked (see
    /// [`Tool::egress`]).
    fn source(&self) -> crate::tools::trust::Source {
        crate::tools::trust::Source::Private
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let whole_screen = match input.get("area").and_then(Value::as_str) {
            None | Some("window") => false,
            Some("screen") => true,
            Some(other) => {
                return Err(AgentError::tool(format!(
                    "unknown area `{other}`; use window or screen"
                )));
            }
        };
        let info_raw =
            osa::run(Lang::JavaScript, WINDOW_SCRIPT, &[], Duration::from_secs(8)).await?;
        let info: Value = serde_json::from_str(&info_raw).unwrap_or(Value::Null);
        let app = info
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let access = info.get("access").and_then(Value::as_bool).unwrap_or(true);
        let window_id = info.get("id").and_then(Value::as_u64);

        let cap = Capture::new()?;
        let of_window = !whole_screen && window_id.is_some();
        match window_id {
            Some(id) if !whole_screen => {
                screencapture(&["-x", "-o", "-l", &id.to_string()], &cap.file).await?;
            }
            _ => screencapture(&["-x", "-m"], &cap.file).await?,
        }
        let path = cap.file.to_string_lossy().into_owned();
        let raw = osa::run(Lang::JavaScript, OCR_SCRIPT, &[&path], OCR_TIMEOUT).await?;
        drop(cap);

        let header = match (&app, of_window) {
            (Some(a), true) => format!("Text in {a} window (top to bottom):"),
            (Some(a), false) => format!("Text on screen, front app {a} (top to bottom):"),
            (None, _) => "Text on screen (top to bottom):".into(),
        };
        match format_text(&raw, &header)? {
            Some(t) => Ok(t),
            None if !access => Ok(PERMISSION_HINT.into()),
            None => Ok("No readable text found on screen.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(t: &str, x: f64, y: f64, w: f64, h: f64) -> Value {
        json!({"t": t, "x": x, "y": y, "w": w, "h": h})
    }

    #[test]
    fn sorts_top_to_bottom_and_merges_lines() {
        let raw = json!([
            o("bottom", 0.1, 0.1, 0.1, 0.03),
            o("world", 0.22, 0.80, 0.1, 0.03),
            o("Hello", 0.10, 0.801, 0.1, 0.03),
            o("Price", 0.10, 0.5, 0.1, 0.03),
            o("$5", 0.70, 0.5, 0.05, 0.03),
            o("  ", 0.1, 0.4, 0.1, 0.03),
        ])
        .to_string();
        let s = format_text(&raw, "H:").unwrap().unwrap();
        assert_eq!(s, "H:\nHello world\nPrice\t$5\nbottom");
    }

    #[test]
    fn drops_duplicate_consecutive_lines() {
        let raw = json!([
            o("Save", 0.1, 0.9, 0.1, 0.03),
            o("Save", 0.1, 0.8, 0.1, 0.03),
            o("Open", 0.1, 0.7, 0.1, 0.03),
            o("Save", 0.1, 0.6, 0.1, 0.03),
        ])
        .to_string();
        let s = format_text(&raw, "H:").unwrap().unwrap();
        assert_eq!(s, "H:\nSave\nOpen\nSave");
    }

    #[test]
    fn empty_and_bad_input() {
        assert_eq!(format_text("[]", "H").unwrap(), None);
        assert_eq!(
            format_text(r#"[{"t":" ","x":0,"y":0,"w":0,"h":0}]"#, "H").unwrap(),
            None
        );
        assert!(format_text("nope", "H").is_err());
    }

    #[test]
    fn truncates_long_text() {
        let items: Vec<Value> = (0..400)
            .map(|i| {
                o(
                    &format!("line number {i} with some words"),
                    0.1,
                    1.0 - i as f64 * 0.002,
                    0.3,
                    0.001,
                )
            })
            .collect();
        let raw = Value::Array(items).to_string();
        let s = format_text(&raw, "H").unwrap().unwrap();
        assert!(s.ends_with("[truncated]"));
        assert!(s.chars().count() < MAX_CHARS + 20);
    }

    #[test]
    fn capture_dir_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let c = Capture::new().unwrap();
        let dir = c.dir.clone();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        drop(c);
        assert!(!dir.exists());
    }

    #[test]
    fn flags_and_spec() {
        assert!(ScreenRead.untrusted());
        assert!(!ScreenRead.sensitive());
        assert_eq!(ScreenRead.spec().name, "screen_read");
    }
}
