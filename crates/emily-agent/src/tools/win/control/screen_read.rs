//! `screen_read`: the text visible on screen, read locally with the text recognition built into
//! Windows 10/11 (`Windows.Media.Ocr`).
//!
//! The screenshot only lives in memory inside the script (it is never written to disk), is
//! recognized on the device, and only the compact text goes to the model. Nothing leaves the
//! computer and no image tokens are spent.

use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use crate::error::AgentError;
use crate::tools::win::ps;
use crate::tools::{Tool, ToolContext, truncate_with_note};

/// Argument `EMILY_AREA`: `window` (the front window, the default) or `screen` (the main
/// display). Output: `{app, window, items}` where `window` says whether only the front window
/// was read and `items` is a JSON array of `{t, x, y, w, h}`: text pieces with their
/// normalized bounding boxes, origin at the bottom left (the same convention as the Mac tool).
pub(super) const SCRIPT: &str = concat!(
    win_helper!(),
    ps_app_info!(),
    r##"Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
$null = [Windows.Media.Ocr.OcrEngine,Windows.Foundation,ContentType=WindowsRuntime]
$null = [Windows.Media.Ocr.OcrResult,Windows.Foundation,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.SoftwareBitmap,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
"##,
    ps_await!(),
    r##"$engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
if ($null -eq $engine) {
  foreach ($lang in [Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages) {
    $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($lang)
    if ($null -ne $engine) { break }
  }
}
if ($null -eq $engine) { throw 'no text recognition language is installed (Windows Settings, Time and language, Language and region)' }

$app = $null
$rect = $null
$front = [EmilyWin]::Foreground()
if ($front) {
  $f = $front.Split("`t")
  $app = (Get-AppInfo ([int]$f[1]) $f[2]).name
  if ($env:EMILY_AREA -ne 'screen') {
    $b = [EmilyWin]::Bounds([int64]$f[0])
    if ($b) {
      $n = @($b.Split(',') | ForEach-Object { [int]$_ })
      $winRect = New-Object System.Drawing.Rectangle($n[0], $n[1], ($n[2] - $n[0]), ($n[3] - $n[1]))
      $rect = [System.Drawing.Rectangle]::Intersect($winRect, [System.Windows.Forms.SystemInformation]::VirtualScreen)
      if ($rect.Width -lt 60 -or $rect.Height -lt 60) { $rect = $null }
    }
  }
}
$ofWindow = $null -ne $rect
if (-not $ofWindow) { $rect = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds }

$bmp = New-Object System.Drawing.Bitmap($rect.Width, $rect.Height)
$ms = $null
try {
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  try { $g.CopyFromScreen($rect.Location, [System.Drawing.Point]::Empty, $rect.Size) } finally { $g.Dispose() }
  $limit = [double][Windows.Media.Ocr.OcrEngine]::MaxImageDimension
  if ($bmp.Width -gt $limit -or $bmp.Height -gt $limit) {
    $scale = [Math]::Min($limit / $bmp.Width, $limit / $bmp.Height)
    $small = New-Object System.Drawing.Bitmap($bmp, [int]($bmp.Width * $scale), [int]($bmp.Height * $scale))
    $bmp.Dispose()
    $bmp = $small
  }
  $ms = New-Object System.IO.MemoryStream
  $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
  $ms.Position = 0
  $stream = [System.IO.WindowsRuntimeStreamExtensions]::AsRandomAccessStream($ms)
  $decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
  $soft = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
  $result = Await ($engine.RecognizeAsync($soft)) ([Windows.Media.Ocr.OcrResult])
  $imgW = [double]$soft.PixelWidth
  $imgH = [double]$soft.PixelHeight
} finally {
  if ($null -ne $ms) { $ms.Dispose() }
  $bmp.Dispose()
}

# Split a line where a wide gap separates columns or table cells.
$items = New-Object System.Collections.ArrayList
foreach ($ocrLine in $result.Lines) {
  $seg = $null
  foreach ($word in $ocrLine.Words) {
    $r = $word.BoundingRect
    if ($null -ne $seg -and ($r.X - $seg.x2) -le (3 * [Math]::Max($r.Height, 1))) {
      $seg.t = $seg.t + ' ' + $word.Text
      $seg.x2 = $r.X + $r.Width
      $seg.y1 = [Math]::Min($seg.y1, $r.Y)
      $seg.y2 = [Math]::Max($seg.y2, $r.Y + $r.Height)
    } else {
      if ($null -ne $seg) { [void]$items.Add($seg) }
      $seg = @{ t = [string]$word.Text; x1 = $r.X; x2 = $r.X + $r.Width; y1 = $r.Y; y2 = $r.Y + $r.Height }
    }
  }
  if ($null -ne $seg) { [void]$items.Add($seg) }
}
$list = @()
foreach ($s in $items) {
  $list += @{ t = $s.t; x = $s.x1 / $imgW; y = 1 - ($s.y2 / $imgH); w = ($s.x2 - $s.x1) / $imgW; h = ($s.y2 - $s.y1) / $imgH }
}
ConvertTo-Json -InputObject @{ app = $app; window = $ofWindow; items = @($list) } -Depth 5 -Compress
"##
);

const MAX_CHARS: usize = 3000;
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, PartialEq)]
struct Obs {
    text: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// What the script found.
struct Reading {
    app: Option<String>,
    of_window: bool,
    items: Vec<Obs>,
}

fn parse_reading(raw: &str) -> Result<Reading, AgentError> {
    let v: Value = serde_json::from_str(raw)
        .map_err(|_| AgentError::tool("could not read the text recognition result"))?;
    let num = |o: &Value, k: &str| o.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let items = v
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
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
        .collect();
    Ok(Reading {
        app: v
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        of_window: v.get("window").and_then(Value::as_bool).unwrap_or(false),
        items,
    })
}

/// Order observations top to bottom, join those on the same line left to right and drop
/// duplicate consecutive lines.
fn layout_lines(mut obs: Vec<Obs>) -> Vec<String> {
    // `y` grows upwards: a larger top edge is higher on screen.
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

/// The answer for the model: a header and the lines, or `None` when no text was found.
fn format_reading(reading: Reading) -> Option<String> {
    let header = match (&reading.app, reading.of_window) {
        (Some(a), true) => format!("Text in {a} window (top to bottom):"),
        (Some(a), false) => format!("Text on screen, front app {a} (top to bottom):"),
        (None, _) => "Text on screen (top to bottom):".into(),
    };
    let lines = layout_lines(reading.items);
    if lines.is_empty() {
        return None;
    }
    Some(truncate_with_note(
        format!("{header}\n{}", lines.join("\n")),
        MAX_CHARS,
    ))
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
        Duration::from_secs(30)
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
        let area = match input.get("area").and_then(Value::as_str) {
            None | Some("window") => "window",
            Some("screen") => "screen",
            Some(other) => {
                return Err(AgentError::tool(format!(
                    "unknown area `{other}`; use window or screen"
                )));
            }
        };
        let raw = ps::run(SCRIPT, &[("EMILY_AREA", area)], SCRIPT_TIMEOUT).await?;
        let reading = parse_reading(&raw)?;
        Ok(format_reading(reading).unwrap_or_else(|| "No readable text found on screen.".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(t: &str, x: f64, y: f64, w: f64, h: f64) -> Value {
        json!({"t": t, "x": x, "y": y, "w": w, "h": h})
    }

    fn text_of(items: Vec<Value>, header: &str) -> Option<String> {
        let raw = json!({"app": null, "window": false, "items": items}).to_string();
        let mut r = parse_reading(&raw).unwrap();
        r.app = Some(header.into());
        format_reading(r)
    }

    #[test]
    fn sorts_top_to_bottom_and_merges_lines() {
        let s = text_of(
            vec![
                o("bottom", 0.1, 0.1, 0.1, 0.03),
                o("world", 0.22, 0.80, 0.1, 0.03),
                o("Hello", 0.10, 0.801, 0.1, 0.03),
                o("Price", 0.10, 0.5, 0.1, 0.03),
                o("$5", 0.70, 0.5, 0.05, 0.03),
                o("  ", 0.1, 0.4, 0.1, 0.03),
            ],
            "Notepad",
        )
        .unwrap();
        assert_eq!(
            s,
            "Text on screen, front app Notepad (top to bottom):\nHello world\nPrice\t$5\nbottom"
        );
    }

    #[test]
    fn drops_duplicate_consecutive_lines() {
        let s = text_of(
            vec![
                o("Save", 0.1, 0.9, 0.1, 0.03),
                o("Save", 0.1, 0.8, 0.1, 0.03),
                o("Open", 0.1, 0.7, 0.1, 0.03),
                o("Save", 0.1, 0.6, 0.1, 0.03),
            ],
            "X",
        )
        .unwrap();
        assert!(s.ends_with("\nSave\nOpen\nSave"), "{s}");
    }

    #[test]
    fn header_says_window_or_screen() {
        let raw = json!({"app": "Notepad", "window": true,
                         "items": [o("a", 0.1, 0.1, 0.1, 0.03)]})
        .to_string();
        let s = format_reading(parse_reading(&raw).unwrap()).unwrap();
        assert!(
            s.starts_with("Text in Notepad window (top to bottom):"),
            "{s}"
        );
        let raw = json!({"app": null, "window": false,
                         "items": [o("a", 0.1, 0.1, 0.1, 0.03)]})
        .to_string();
        let s = format_reading(parse_reading(&raw).unwrap()).unwrap();
        assert!(s.starts_with("Text on screen (top to bottom):"), "{s}");
    }

    #[test]
    fn empty_and_bad_input() {
        assert_eq!(text_of(vec![], "X"), None);
        assert_eq!(text_of(vec![o(" ", 0.0, 0.0, 0.0, 0.0)], "X"), None);
        assert!(parse_reading("nope").is_err());
        // An empty result may come as no `items` at all.
        assert_eq!(
            format_reading(parse_reading(r#"{"app":"X","window":false}"#).unwrap()),
            None
        );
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
        let s = text_of(items, "X").unwrap();
        assert!(s.ends_with("[truncated]"));
        assert!(s.chars().count() < MAX_CHARS + 20);
    }

    #[test]
    fn flags_and_spec() {
        assert!(ScreenRead.untrusted());
        assert!(!ScreenRead.sensitive());
        assert_eq!(ScreenRead.spec().name, "screen_read");
    }

    #[tokio::test]
    async fn rejects_an_unknown_area() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        assert!(
            ScreenRead
                .call(json!({"area": "everything"}), &ctx)
                .await
                .is_err()
        );
    }
}
