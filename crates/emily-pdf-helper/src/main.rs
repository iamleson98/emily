//! `emily-pdf-helper`: prints one HTML file to a PDF with the WebKit that ships with macOS.
//!
//! ```text
//! emily-pdf-helper <in.html> <out.pdf> <width_pt> <height_pt> <top> <right> <bottom> <left>
//! ```
//!
//! This is Emily's `make_pdf` engine (see `emily-agent`'s `tools/pdf.rs`). It runs as a process
//! of its own so a hung or crashing page can only ever cost this process, and so the page runs
//! in a sandbox that is set up here: no scripts, and nothing loaded from anywhere (a block-all
//! content rule list, a navigation delegate that allows only the first load, a non-persistent
//! data store). The caller also puts a content security policy at the top of the document.
//!
//! Exit status: 0 the PDF was written; 1 bad arguments or setup failed; 2 the page failed to
//! load or the web process died; 3 printing failed; 4 it took too long. Errors go to stderr.
//! On every other system the program only says that it does not exist there and exits with 1.

#![cfg_attr(target_os = "macos", allow(unsafe_code))]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

#[cfg(target_os = "macos")]
mod mac;

/// The command line, checked.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod args;

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    mac::main()
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("emily-pdf-helper: this helper prints with macOS WebKit and exists only on macOS");
    std::process::ExitCode::from(1)
}
