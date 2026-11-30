//! Windows only: embed the app icon and version info in `emily.exe`, so Explorer, the taskbar,
//! the Start Menu and the installer show Emily's icon. Other platforms do nothing.

fn main() {
    println!("cargo:rerun-if-changed=../assets/emily.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed();
    }
}

#[cfg(windows)]
fn embed() {
    let mut res = winres::WindowsResource::new();
    res.set_icon("../assets/emily.ico");
    res.set("ProductName", "Emily");
    res.set("FileDescription", "Emily voice assistant");
    if let Err(e) = res.compile() {
        // A missing resource compiler must not break the build; the exe just has no icon.
        println!("cargo:warning=could not embed the Windows icon: {e}");
    }
}

#[cfg(not(windows))]
fn embed() {}
