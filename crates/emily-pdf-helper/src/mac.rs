//! The macOS side: a hidden WKWebView, printed with an NSPrintOperation that saves a PDF.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::process::{ExitCode, exit};
use std::ptr::NonNull;
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSPaperOrientation,
    NSPrintInfo, NSPrintJobSavingURL, NSPrintOperation, NSPrintSaveJob, NSPrintingPaginationMode,
    NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSCopying, NSError, NSPoint, NSRect, NSSize, NSString, NSURL};
use objc2_web_kit::{
    WKContentRuleList, WKContentRuleListStore, WKNavigation, WKNavigationAction,
    WKNavigationActionPolicy, WKNavigationDelegate, WKWebView, WKWebViewConfiguration,
    WKWebsiteDataStore,
};

use crate::args::{self, Job};

/// Blocks every load of every URL the page makes, whatever it is (images, styles, frames,
/// scripts, fonts, fetches). The page itself comes from a string, not a URL.
const BLOCK_ALL_RULES: &str = r#"[{"trigger":{"url-filter":".*"},"action":{"type":"block"}}]"#;

/// How long the whole job may take before the helper gives up (the caller also has a limit).
const WATCHDOG: Duration = Duration::from_secs(45);

const EXIT_SETUP: i32 = 1;
const EXIT_LOAD: i32 = 2;
const EXIT_PRINT: i32 = 3;
const EXIT_TIMEOUT: i32 = 4;

fn die(code: i32, msg: &str) -> ! {
    eprintln!("emily-pdf-helper: {msg}");
    exit(code)
}

pub struct Ivars {
    job: Job,
    html: String,
    /// The first navigation action (the string load) was allowed already.
    first_load_seen: Cell<bool>,
    /// The print started: later failures of the page no longer matter.
    printing: Cell<bool>,
    /// Kept alive for as long as the program runs.
    window: RefCell<Option<Retained<NSWindow>>>,
    web_view: RefCell<Option<Retained<WKWebView>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class uses only main-thread state.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "EmilyPdfController"]
    #[ivars = Ivars]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl WKNavigationDelegate for Controller {
        /// Only the load of the document string is allowed: the first action, in the main frame,
        /// for `about:blank` (what `loadHTMLString` with no base URL looks like). Anything else (a
        /// link, a meta refresh, a script's location change, a frame, a new window) is cancelled.
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy(
            &self,
            _web_view: &WKWebView,
            action: &WKNavigationAction,
            handler: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            let first = !self.ivars().first_load_seen.replace(true);
            // SAFETY: plain getters of the action, on the main thread.
            let (main_frame, url) = unsafe {
                (
                    action.targetFrame().is_some_and(|f| f.isMainFrame()),
                    action
                        .request()
                        .URL()
                        .and_then(|u| u.absoluteString())
                        .map(|s| s.to_string()),
                )
            };
            let about_blank = url.as_deref() == Some("about:blank");
            if first && main_frame && about_blank {
                handler.call((WKNavigationActionPolicy::Allow,));
            } else {
                handler.call((WKNavigationActionPolicy::Cancel,));
                if first {
                    // The document itself would not load: say so now instead of waiting.
                    die(
                        EXIT_LOAD,
                        &format!(
                            "the first navigation was not the document (main frame: {main_frame}, url: {})",
                            url.as_deref().unwrap_or("none")
                        ),
                    );
                }
            }
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, web_view: &WKWebView, _navigation: Option<&WKNavigation>) {
            if self.ivars().printing.replace(true) {
                return;
            }
            self.start_print(web_view);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(
            &self,
            _web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            if !self.ivars().printing.get() {
                die(EXIT_LOAD, &format!("the page did not load: {error}"));
            }
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(
            &self,
            _web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            if !self.ivars().printing.get() {
                die(EXIT_LOAD, &format!("the page failed: {error}"));
            }
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn process_terminated(&self, _web_view: &WKWebView) {
            die(EXIT_LOAD, "the web content process ended unexpectedly");
        }
    }

    impl Controller {
        /// Called by the print operation when it is over.
        #[unsafe(method(printOperationDidRun:success:contextInfo:))]
        fn print_did_run(&self, _op: &NSPrintOperation, success: bool, _ctx: *mut c_void) {
            let out = &self.ivars().job.output;
            if !success {
                die(EXIT_PRINT, "printing failed");
            }
            match std::fs::metadata(out) {
                Ok(m) if m.len() > 0 => exit(0),
                _ => die(EXIT_PRINT, "printing finished but no PDF was written"),
            }
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker, job: Job, html: String) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(Ivars {
            job,
            html,
            first_load_seen: Cell::new(false),
            printing: Cell::new(false),
            window: RefCell::new(None),
            web_view: RefCell::new(None),
        });
        // SAFETY: plain `init` of an NSObject subclass.
        unsafe { msg_send![super(this), init] }
    }

    /// The web view, in a window that is never shown, with the sandbox applied.
    fn build_web_view(&self, rules: &WKContentRuleList) {
        let mtm = self.mtm();
        let job = &self.ivars().job;
        let paper = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(job.width, job.height));
        // SAFETY: main thread; plain configuration calls on objects made here.
        unsafe {
            let config = WKWebViewConfiguration::new(mtm);
            // Nothing is stored on disk and nothing is shared with other web views.
            config.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm));
            // No script of the page runs (the document's own CSP says the same).
            config
                .defaultWebpagePreferences()
                .setAllowsContentJavaScript(false);
            config.userContentController().addContentRuleList(rules);
            // Backgrounds and colours in the PDF: macOS 13.3 and later have a switch for it
            // (the print stylesheet also asks, with print-color-adjust).
            let prefs = config.preferences();
            if prefs.respondsToSelector(sel!(setShouldPrintBackgrounds:)) {
                prefs.setShouldPrintBackgrounds(true);
            }
            let view = WKWebView::initWithFrame_configuration(mtm.alloc(), paper, &config);
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(self)));
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                paper,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window.setContentView(Some(&view));
            // The window is never ordered front: nothing appears on the screen.
            *self.ivars().window.borrow_mut() = Some(window);
            let html = NSString::from_str(&self.ivars().html);
            view.loadHTMLString_baseURL(&html, None);
            *self.ivars().web_view.borrow_mut() = Some(view);
        }
    }

    /// The page is loaded: print it to the PDF file.
    fn start_print(&self, web_view: &WKWebView) {
        let job = &self.ivars().job;
        let Some(out) = out_url(&job.output) else {
            die(EXIT_PRINT, "the output path is not a usable file path");
        };
        // Nothing left from an earlier run can be mistaken for this one's PDF.
        let _ = std::fs::remove_file(&job.output);
        let info = NSPrintInfo::new();
        // A page wider than tall is a landscape page: with a portrait orientation AppKit swaps
        // the two sizes (960 x 540 would come out 540 x 960).
        info.setPaperSize(NSSize::new(job.width, job.height));
        info.setOrientation(if job.width > job.height {
            NSPaperOrientation::Landscape
        } else {
            NSPaperOrientation::Portrait
        });
        info.setTopMargin(job.top);
        info.setRightMargin(job.right);
        info.setBottomMargin(job.bottom);
        info.setLeftMargin(job.left);
        info.setScalingFactor(1.0);
        info.setHorizontallyCentered(false);
        info.setVerticallyCentered(false);
        info.setHorizontalPagination(NSPrintingPaginationMode::Fit);
        info.setVerticalPagination(NSPrintingPaginationMode::Automatic);
        // SAFETY: AppKit's own keys and values; the dictionary is the print info's own.
        unsafe {
            info.setJobDisposition(NSPrintSaveJob);
            info.dictionary().setObject_forKey(
                &*out,
                ProtocolObject::<dyn NSCopying>::from_ref(NSPrintJobSavingURL),
            );
        }
        // SAFETY: main thread, objects made here.
        let op = unsafe { web_view.printOperationWithPrintInfo(&info) };
        op.setShowsPrintPanel(false);
        op.setShowsProgressPanel(false);
        // The view that is printed must have the size of the paper before pagination starts.
        if let Some(view) = op.view() {
            view.setFrame(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(job.width, job.height),
            ));
        }
        let window = self.ivars().window.borrow();
        let Some(window) = window.as_ref() else {
            die(EXIT_SETUP, "no window");
        };
        // SAFETY: the delegate (self) outlives the operation (the program ends after it); the
        // selector has the signature `(NSPrintOperation *, BOOL, void *)`.
        unsafe {
            op.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
                window,
                Some(self),
                Some(sel!(printOperationDidRun:success:contextInfo:)),
                std::ptr::null_mut(),
            );
        }
    }
}

/// A file URL for a path, absolute (the print job wants one).
fn out_url(path: &std::path::Path) -> Option<Retained<NSURL>> {
    let abs = std::path::absolute(path).ok()?;
    let s = NSString::from_str(abs.to_str()?);
    Some(NSURL::fileURLWithPath(&s))
}

pub fn main() -> ExitCode {
    // The watchdog is a plain thread, so it works whatever the run loop (or a blocked read of
    // the input) is doing. `EMILY_PDF_HELPER_TIMEOUT_SECS` is for the tests.
    let limit = std::env::var("EMILY_PDF_HELPER_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(WATCHDOG, Duration::from_secs);
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        eprintln!("emily-pdf-helper: took too long");
        // SAFETY: `_exit` ends the process at once. `exit` from this thread would run exit
        // handlers while the main thread is busy in AppKit.
        unsafe { libc::_exit(EXIT_TIMEOUT) }
    });

    let argv: Vec<String> = std::env::args().skip(1).collect();
    let job = match args::parse(&argv) {
        Ok(j) => j,
        Err(e) => die(EXIT_SETUP, &e),
    };
    let html = match std::fs::read_to_string(&job.input) {
        Ok(h) => h,
        Err(e) => die(
            EXIT_SETUP,
            &format!("cannot read {}: {e}", job.input.display()),
        ),
    };
    let Some(mtm) = MainThreadMarker::new() else {
        die(EXIT_SETUP, "not on the main thread");
    };

    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon, no menu bar, no activation: this process only draws into a file.
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);

    let controller = Controller::new(mtm, job, html);

    // The rule list is compiled into a folder of its own, next to the output (a private folder
    // made by the caller), not into the user's library.
    let Some(store_dir) = controller
        .ivars()
        .job
        .output
        .parent()
        .map(|p| p.join("rules"))
    else {
        die(EXIT_SETUP, "the output path has no folder to work in");
    };
    // `create_dir`, not `_all`: the folder of the output must exist already.
    match std::fs::create_dir(&store_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => die(EXIT_SETUP, &format!("cannot make the rules folder: {e}")),
    }
    let Some(store_url) = out_url(&store_dir) else {
        die(EXIT_SETUP, "the rules folder path is not usable");
    };
    // SAFETY: main thread; the URL is a file URL of an existing folder.
    let Some(store) = (unsafe { WKContentRuleListStore::storeWithURL(Some(&store_url), mtm) })
    else {
        die(EXIT_SETUP, "no content rule list store");
    };

    let for_block = controller.clone();
    let done = RcBlock::new(move |list: *mut WKContentRuleList, error: *mut NSError| {
        // SAFETY: WebKit passes either a valid list or a valid error (or null for the other).
        match unsafe { NonNull::new(list).map(|p| p.as_ref()) } {
            Some(list) => for_block.build_web_view(list),
            None => {
                let why = unsafe { error.as_ref() }
                    .map_or_else(|| "unknown error".to_owned(), |e| e.to_string());
                die(
                    EXIT_SETUP,
                    &format!("the safety rules could not be set up: {why}"),
                );
            }
        }
    });
    let id = NSString::from_str("emily-block-all");
    let rules = NSString::from_str(BLOCK_ALL_RULES);
    // SAFETY: main thread; all arguments are valid objects, and the block stays alive in `done`.
    unsafe {
        store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
            Some(&id),
            Some(&rules),
            Some(&done),
        );
    }
    app.run();
    ExitCode::SUCCESS
}
