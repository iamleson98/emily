//! The helper end to end: real HTML in, real PDFs out, read back with PDFKit. They need no
//! window and no user session (the helper runs with no Dock icon and shows nothing).

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const HELPER: &str = env!("CARGO_BIN_EXE_emily-pdf-helper");

/// A temp folder, removed afterwards.
struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "emily-helper-test-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const A4: [&str; 6] = ["595", "842", "56.693", "56.693", "56.693", "56.693"];
const SLIDE: [&str; 6] = ["960", "540", "0", "0", "0", "0"];

fn run(tmp: &Tmp, html: &str, geometry: [&str; 6]) -> (Output, PathBuf) {
    let input = tmp.path("in.html");
    let output = tmp.path("out.pdf");
    std::fs::write(&input, html).unwrap();
    let out = Command::new(HELPER)
        .arg(&input)
        .arg(&output)
        .args(geometry)
        .output()
        .unwrap();
    (out, output)
}

/// Print and insist it worked.
fn print_ok(tmp: &Tmp, html: &str, geometry: [&str; 6]) -> PathBuf {
    let (out, pdf) = run(tmp, html, geometry);
    assert!(
        out.status.success(),
        "helper failed: {:?} {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let bytes = std::fs::read(&pdf).unwrap();
    assert!(bytes.starts_with(b"%PDF"), "not a PDF");
    pdf
}

struct Page {
    width: f64,
    height: f64,
    text: String,
    /// Right edge of the text's first line's sixth character (see `margin_html`).
    edge: f64,
}

/// Pages of `pdf` as PDFKit sees them.
fn inspect(pdf: &Path) -> Vec<Page> {
    const JXA: &str = r#"function run(argv) {
  ObjC.import('PDFKit');
  var doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(argv[0]));
  if (doc.isNil()) { throw new Error('not a PDF'); }
  var out = [];
  for (var i = 0; i < doc.pageCount; i++) {
    var p = doc.pageAtIndex(i);
    var b = p.boundsForBox(0);
    var s = p.string;
    var text = s.isNil() ? '' : ObjC.unwrap(s);
    var edge = -1;
    if (text.length > 5) {
      var sb = p.selectionForRange($.NSMakeRange(5, 1)).boundsForPage(p);
      edge = sb.origin.x + sb.size.width;
    }
    out.push({w: b.size.width, h: b.size.height, text: text, edge: edge});
  }
  return JSON.stringify(out);
}"#;
    let out = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", JXA])
        .arg("--")
        .arg(pdf)
        .output()
        .unwrap();
    // `osascript -e` takes the script, and the arguments after it go to `run`.
    let text = String::from_utf8_lossy(if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    })
    .into_owned();
    let v: serde_json::Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("PDFKit script gave: {text} ({e})"));
    v.as_array()
        .unwrap()
        .iter()
        .map(|p| Page {
            width: p["w"].as_f64().unwrap(),
            height: p["h"].as_f64().unwrap(),
            text: p["text"].as_str().unwrap().to_owned(),
            edge: p["edge"].as_f64().unwrap(),
        })
        .collect()
}

/// The colours (sRGB, 0-255) at points of the first page of `pdf`, drawn at 1 pixel per point
/// (x to the right, y down from the top).
fn pixels(pdf: &Path, at: &[(u32, u32)]) -> Vec<(u8, u8, u8)> {
    const JXA: &str = r#"function run(argv) {
  ObjC.import('PDFKit'); ObjC.import('AppKit');
  var doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(argv[0]));
  var p = doc.pageAtIndex(0);
  var b = p.boundsForBox(0);
  var img = p.thumbnailOfSizeForBox({width: b.size.width, height: b.size.height}, 0);
  var rep = $.NSBitmapImageRep.imageRepWithData(img.TIFFRepresentation);
  var out = [];
  for (var i = 1; i + 1 < argv.length; i += 2) {
    var c = rep.colorAtXY(parseInt(argv[i]), parseInt(argv[i + 1]))
      .colorUsingColorSpace($.NSColorSpace.sRGBColorSpace);
    out.push([Math.round(c.redComponent * 255), Math.round(c.greenComponent * 255),
      Math.round(c.blueComponent * 255)]);
  }
  return JSON.stringify(out);
}"#;
    let mut cmd = Command::new("osascript");
    cmd.args(["-l", "JavaScript", "-e", JXA]).arg("--").arg(pdf);
    for (x, y) in at {
        cmd.arg(x.to_string()).arg(y.to_string());
    }
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap_or_else(|e| {
        panic!(
            "pixel script gave: {text} {} ({e})",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    v.as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let n = |i: usize| c[i].as_u64().unwrap() as u8;
            (n(0), n(1), n(2))
        })
        .collect()
}

#[test]
fn two_page_breaks_make_two_pages_on_a4() {
    let tmp = Tmp::new("two");
    let pdf = print_ok(
        &tmp,
        "<!doctype html><meta charset=utf-8><style>body{font-family:sans-serif} .b{break-before:page}</style>\
         <h1>First page</h1><p>Caf\u{e9} r\u{e9}sum\u{e9}</p><section class=b><h1>Second page</h1></section>",
        A4,
    );
    let pages = inspect(&pdf);
    assert_eq!(pages.len(), 2);
    for p in &pages {
        assert_eq!((p.width, p.height), (595.0, 842.0));
    }
    assert!(pages[0].text.contains("First page") && pages[0].text.contains("Caf\u{e9}"));
    assert!(pages[1].text.contains("Second page"));
}

#[test]
fn old_style_page_break_property_works_too() {
    let tmp = Tmp::new("old");
    let pdf = print_ok(
        &tmp,
        "<p>one</p><div style=\"page-break-before: always\"><p>two</p></div>",
        A4,
    );
    assert_eq!(inspect(&pdf).len(), 2);
}

#[test]
fn long_text_flows_onto_more_pages() {
    let tmp = Tmp::new("long");
    let para = "<p>The quick brown fox jumps over the lazy dog. </p>".repeat(200);
    let pdf = print_ok(&tmp, &para, A4);
    let pages = inspect(&pdf);
    assert!(pages.len() >= 3, "{} pages", pages.len());
    assert!(pages.iter().all(|p| p.width == 595.0 && p.height == 842.0));
}

#[test]
fn three_sections_make_three_slides_of_960_by_540() {
    let tmp = Tmp::new("slides");
    let css = "@page{size:13.333in 7.5in;margin:0} html,body{margin:0;padding:0} \
               section{box-sizing:border-box;width:13.333in;height:7.49in;padding:0.7in;\
               page-break-after:always;overflow:hidden;border-top:0.22in solid #1F4E79} \
               section:last-of-type{page-break-after:auto}";
    let html = format!(
        "<style>{css}</style><section><h1>Slide A</h1></section>\
         <section><h1>Slide B</h1></section><section><h1>Slide C</h1></section>"
    );
    let pdf = print_ok(&tmp, &html, SLIDE);
    let pages = inspect(&pdf);
    assert_eq!(pages.len(), 3);
    for (p, name) in pages.iter().zip(["Slide A", "Slide B", "Slide C"]) {
        assert_eq!((p.width, p.height), (960.0, 540.0));
        assert!(p.text.contains(name), "{}", p.text);
    }
}

#[test]
fn a_custom_paper_size_is_used() {
    let tmp = Tmp::new("paper");
    let pdf = print_ok(&tmp, "<p>x</p>", ["420", "595", "30", "30", "30", "30"]);
    let pages = inspect(&pdf);
    assert_eq!((pages[0].width, pages[0].height), (420.0, 595.0));
    let tmp = Tmp::new("paper2");
    let pdf = print_ok(&tmp, "<p>x</p>", ["842", "595", "30", "30", "30", "30"]);
    let pages = inspect(&pdf);
    assert_eq!((pages[0].width, pages[0].height), (842.0, 595.0));
}

/// A right-aligned word, so the right edge of its letters shows the right margin.
fn margin_html(page_rule: &str) -> String {
    format!(
        "<!doctype html><style>{page_rule} body{{margin:0;font-family:Helvetica;font-size:12pt}} \
         p{{margin:0;text-align:right}}</style><p>XRIGHT</p>"
    )
}

#[test]
fn page_rule_margins_are_not_added_to_the_print_margins() {
    // The same right edge whether the margin comes from the print job alone, from @page alone,
    // or from both (20mm = 56.693pt): the two are not added.
    let edge = |html: &str, margins: [&str; 6]| {
        let tmp = Tmp::new("margin");
        let pdf = print_ok(&tmp, html, margins);
        inspect(&pdf)[0].edge
    };
    let job_only = edge(&margin_html(""), A4);
    let page_only = edge(
        &margin_html("@page{margin:20mm}"),
        ["595", "842", "0", "0", "0", "0"],
    );
    let both = edge(&margin_html("@page{margin:20mm}"), A4);
    // Right edge of the sixth letter: about the right margin away from the paper's edge.
    assert!(job_only > 500.0 && job_only < 540.0, "{job_only}");
    assert!((job_only - page_only).abs() < 0.5, "{job_only} {page_only}");
    assert!((job_only - both).abs() < 0.5, "{job_only} {both}");
    // And a different margin moves it, so the check can fail.
    let wide = edge(&margin_html("@page{margin:40mm}"), A4);
    assert!(job_only - wide > 20.0, "{job_only} {wide}");
}

#[test]
fn data_pictures_and_backgrounds_are_drawn() {
    // The page is under the block-all rules and still shows what it carries itself: a data:
    // picture (a red pixel scaled up), a background colour and a CSS background picture.
    const RED_PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
    let tmp = Tmp::new("data");
    let html = format!(
        "<style>body{{margin:0}} .a{{width:100pt;height:50pt;background:#1F4E79;color:#fff}} \
         .b{{width:100pt;height:50pt;background:url(data:image/png;base64,{RED_PIXEL}) 0 0/100% 100%}}</style>\
         <img src=\"data:image/png;base64,{RED_PIXEL}\" style=\"width:100pt;height:50pt;display:block\">\
         <div class=a>Blue</div><div class=b></div>"
    );
    let pdf = print_ok(&tmp, &html, ["595", "842", "0", "0", "0", "0"]);
    let c = pixels(&pdf, &[(50, 25), (50, 75), (50, 125), (300, 300)]);
    let red = |p: (u8, u8, u8)| p.0 > 200 && p.1 < 90 && p.2 < 90;
    assert!(red(c[0]), "the data: picture is missing: {:?}", c[0]);
    assert!(
        c[1].2 > 90 && c[1].0 < 60 && c[1].1 < 120,
        "the background colour is missing: {:?}",
        c[1]
    );
    assert!(red(c[2]), "the CSS data: background is missing: {:?}", c[2]);
    assert_eq!(c[3], (255, 255, 255));
}

/// A server that counts the connections it gets.
fn listener() -> (u16, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            if s.is_ok() {
                h.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    (port, hits)
}

#[test]
fn the_page_cannot_reach_the_network() {
    let (port, hits) = listener();
    // The counter works.
    std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    hits.store(0, Ordering::SeqCst);

    let base = format!("http://127.0.0.1:{port}");
    // Every way a page can ask: no content security policy here, only the helper's own sandbox.
    let html = format!(
        "<!doctype html><html><head>\
         <link rel=stylesheet href=\"{base}/s.css\">\
         <script src=\"{base}/j.js\"></script>\
         <script>fetch('{base}/fetch'); new Image().src='{base}/img2'; location.href='{base}/nav'</script>\
         <style>@import url('{base}/import.css'); p{{background:url({base}/bg.png)}} \
         @font-face{{font-family:F;src:url({base}/f.woff)}} p.f{{font-family:F}}</style>\
         </head><body><p class=f>hello network</p><img src=\"{base}/x.png\">\
         <iframe src=\"{base}/frame\"></iframe><a href=\"{base}/link\">link</a></body></html>"
    );
    let tmp = Tmp::new("net");
    let pdf = print_ok(&tmp, &html, A4);
    assert!(inspect(&pdf)[0].text.contains("hello network"));
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the page reached the network"
    );
}

/// Ways other than img, link stylesheet and script that a page can make the browser contact a
/// server (hints and previews included). `{b}` is the server's base URL.
const NETWORK_VECTORS: &[(&str, &str)] = &[
    ("link preconnect", "<link rel=preconnect href=\"{b}/pc\">"),
    (
        "link dns-prefetch",
        "<link rel=dns-prefetch href=\"{b}/dns\">",
    ),
    (
        "link preload image",
        "<link rel=preload as=image href=\"{b}/pre.png\">",
    ),
    (
        "link preload style",
        "<link rel=preload as=style href=\"{b}/pre.css\">",
    ),
    ("link prefetch", "<link rel=prefetch href=\"{b}/pf\">"),
    ("link prerender", "<link rel=prerender href=\"{b}/prr\">"),
    ("link icon", "<link rel=icon href=\"{b}/fav.ico\">"),
    ("a ping", "<a href=\"#x\" ping=\"{b}/ping\">p</a>"),
    (
        "img srcset",
        "<img srcset=\"{b}/s1.png 1x, {b}/s2.png 2x\">",
    ),
    (
        "picture source",
        "<picture><source srcset=\"{b}/ps.png\"><img alt=x></picture>",
    ),
    ("video poster", "<video poster=\"{b}/poster.png\"></video>"),
    (
        "video src",
        "<video src=\"{b}/v.mp4\" preload=auto></video>",
    ),
    (
        "video source",
        "<video preload=auto><source src=\"{b}/v2.mp4\"></video>",
    ),
    (
        "audio src",
        "<audio src=\"{b}/a.mp3\" preload=auto></audio>",
    ),
    ("object data", "<object data=\"{b}/obj\"></object>"),
    ("embed src", "<embed src=\"{b}/emb\">"),
    (
        "iframe srcdoc import",
        "<iframe srcdoc=\"<img src='{b}/sd.png'>\"></iframe>",
    ),
    ("input image", "<input type=image src=\"{b}/in.png\">"),
    (
        "body background",
        "<table background=\"{b}/tb.png\"><tr><td>t</td></tr></table>",
    ),
    (
        "svg image",
        "<svg width=10 height=10><image href=\"{b}/svgi.png\" width=10 height=10/></svg>",
    ),
    (
        "svg xlink image",
        "<svg xmlns:xlink=\"http://www.w3.org/1999/xlink\"><image xlink:href=\"{b}/svgx.png\"/></svg>",
    ),
    ("svg use", "<svg><use href=\"{b}/sprite.svg#a\"/></svg>"),
    (
        "css image-set",
        "<div style=\"background-image:image-set(url({b}/is.png) 1x)\">i</div>",
    ),
    (
        "css cursor",
        "<div style=\"cursor:url({b}/cur.png),auto\">c</div>",
    ),
    (
        "css list-style",
        "<ul style=\"list-style-image:url({b}/ls.png)\"><li>l</li></ul>",
    ),
    (
        "css content",
        "<style>p.c::before{{content:url({b}/ct.png)}}</style><p class=c>c</p>",
    ),
];

#[test]
fn no_other_way_of_asking_reaches_the_network_either() {
    let (port, hits) = listener();
    let base = format!("http://127.0.0.1:{port}");
    let page = |vectors: &[&(&str, &str)]| {
        let body: String = vectors
            .iter()
            .map(|(_, h)| h.replace("{b}", &base))
            .collect();
        // `{{` in the one raw style string above is a literal brace here.
        let body = body.replace("{{", "{").replace("}}", "}");
        format!(
            "<!doctype html><html><head><meta charset=utf-8></head><body><p>vector text</p>{body}</body></html>"
        )
    };
    let all: Vec<&(&str, &str)> = NETWORK_VECTORS.iter().collect();
    let tmp = Tmp::new("vectors");
    let pdf = print_ok(&tmp, &page(&all), A4);
    assert!(inspect(&pdf)[0].text.contains("vector text"));
    std::thread::sleep(Duration::from_millis(1000));
    if hits.load(Ordering::SeqCst) == 0 {
        return;
    }
    // Something leaked: find out which, one by one, so the failure names them.
    let mut leaked = Vec::new();
    for v in NETWORK_VECTORS {
        hits.store(0, Ordering::SeqCst);
        let tmp = Tmp::new("vector");
        print_ok(&tmp, &page(&[v]), A4);
        std::thread::sleep(Duration::from_millis(500));
        if hits.load(Ordering::SeqCst) > 0 {
            leaked.push(v.0);
        }
    }
    panic!("these reached the network: {leaked:?}");
}

#[test]
fn an_old_pdf_at_the_output_path_is_never_mistaken_for_the_new_one() {
    let tmp = Tmp::new("stale");
    let pdf = tmp.path("out.pdf");
    std::fs::write(&pdf, b"%PDF-1.4 stale\n%%EOF\n").unwrap();
    let pdf = print_ok(&tmp, "<p>fresh text</p>", A4);
    assert!(inspect(&pdf)[0].text.contains("fresh text"));
}

#[test]
fn a_meta_refresh_goes_nowhere() {
    let (port, hits) = listener();
    let tmp = Tmp::new("refresh");
    let html = format!(
        "<!doctype html><meta http-equiv=refresh content=\"0;url=http://127.0.0.1:{port}/r\">\
         <p>refresh text</p>"
    );
    let pdf = print_ok(&tmp, &html, A4);
    assert!(inspect(&pdf)[0].text.contains("refresh text"));
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the refresh was followed");
}

#[test]
fn scripts_do_not_run() {
    let tmp = Tmp::new("script");
    let pdf = print_ok(
        &tmp,
        "<p id=t>original text</p><script>document.getElementById('t').textContent='SCRIPT RAN'</script>\
         <img src=x onerror=\"document.getElementById('t').textContent='HANDLER RAN'\">",
        A4,
    );
    let text = &inspect(&pdf)[0].text;
    assert!(text.contains("original text"), "{text}");
    assert!(!text.contains("RAN"), "{text}");
}

#[test]
fn a_hung_input_is_killed_at_the_timeout() {
    let tmp = Tmp::new("hang");
    let fifo = tmp.path("never.html");
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    let started = Instant::now();
    // Reading a pipe nobody writes to blocks for ever: only the watchdog ends it.
    let out = Command::new(HELPER)
        .env("EMILY_PDF_HELPER_TIMEOUT_SECS", "2")
        .arg(&fifo)
        .arg(tmp.path("out.pdf"))
        .args(A4)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{:?}", out.status);
    assert!(String::from_utf8_lossy(&out.stderr).contains("took too long"));
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(!tmp.path("out.pdf").exists());
}

#[test]
fn bad_arguments_and_missing_input_are_refused() {
    let tmp = Tmp::new("bad");
    let out = Command::new(HELPER).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
    let out = Command::new(HELPER)
        .arg(tmp.path("missing.html"))
        .arg(tmp.path("out.pdf"))
        .args(A4)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot read"));
    // A relative output path is refused (the helper makes a folder beside the output).
    std::fs::write(tmp.path("rel.html"), "<p>x</p>").unwrap();
    let out = Command::new(HELPER)
        .arg(tmp.path("rel.html"))
        .arg("relative.pdf")
        .args(A4)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("absolute"));
    let (out, pdf) = run(&tmp, "<p>x</p>", ["595", "842", "450", "0", "450", "0"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!pdf.exists());
}

#[test]
fn an_output_that_cannot_be_written_is_a_failure_not_a_success() {
    let tmp = Tmp::new("nowrite");
    let input = tmp.path("in.html");
    std::fs::write(&input, "<p>x</p>").unwrap();
    // A folder where the PDF should go: printing fails.
    std::fs::create_dir(tmp.path("out.pdf")).unwrap();
    let out = Command::new(HELPER)
        .arg(&input)
        .arg(tmp.path("out.pdf"))
        .args(A4)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{:?}", out.status);
    assert!(String::from_utf8_lossy(&out.stderr).contains("printing failed"));
    assert!(tmp.path("out.pdf").is_dir());
    // A folder that does not exist is not made.
    let out = Command::new(HELPER)
        .arg(&input)
        .arg(tmp.path("no-such-folder/out.pdf"))
        .args(A4)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{:?}", out.status);
    assert!(!tmp.path("no-such-folder").exists());
}
