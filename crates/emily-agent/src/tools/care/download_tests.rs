use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::super::testkit::{Fx, ctx, fixture, question, say, staged, sub_agent_ctx};
use super::*;
use crate::confirm::Resolution;
use crate::jobs::JobOutcome;
use sha2::Sha256;

/// What the test server answers.
#[derive(Clone, Default)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Send `Content-Length` (of `declared` when set, else of the body).
    length: bool,
    declared: Option<u64>,
    /// Send the body this many bytes at a time, waiting between pieces (never finishes when
    /// `declared` is larger than the body).
    slow: Option<(usize, Duration)>,
}

impl Resp {
    fn ok(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            length: true,
            body,
            ..Self::default()
        }
    }

    fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }

    fn redirect(to: &str) -> Self {
        Self {
            status: 302,
            ..Self::default()
        }
        .header("Location", to)
    }
}

/// A tiny HTTP server on this computer. `handler(method, path, has_range)` answers.
async fn serve(
    handler: impl Fn(&str, &str, bool) -> Resp + Send + Sync + 'static,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            counted.fetch_add(1, Ordering::SeqCst);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_lowercase();
                let first = text.lines().next().unwrap_or("").to_owned();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_uppercase();
                let path = parts.next().unwrap_or("").to_owned();
                let resp = handler(&method, &path, text.contains("\r\nrange:"));
                let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", resp.status);
                for (k, v) in &resp.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                if resp.length {
                    let n = resp.declared.unwrap_or(resp.body.len() as u64);
                    head.push_str(&format!("Content-Length: {n}\r\n"));
                }
                head.push_str("\r\n");
                if sock.write_all(head.as_bytes()).await.is_err() || method == "HEAD" {
                    return;
                }
                match resp.slow {
                    None => {
                        let _ = sock.write_all(&resp.body).await;
                    }
                    Some((piece, wait)) => {
                        let mut sent = 0;
                        // Until the client goes away.
                        loop {
                            let end = (sent + piece).min(resp.body.len());
                            if sock.write_all(&resp.body[sent..end]).await.is_err() {
                                return;
                            }
                            sent = if end >= resp.body.len() { 0 } else { end };
                            tokio::time::sleep(wait).await;
                        }
                    }
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    (addr, hits)
}

const LOCAL: Policy = Policy {
    https_only: false,
    allow_private: true,
};

fn tool(fx: &Fx, max: u64) -> Download {
    Download::with_limits(Arc::clone(&fx.care), LOCAL, max, 0)
}

fn url(addr: SocketAddr, path: &str) -> String {
    format!("http://{addr}{path}")
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

async fn finish(fx: &Fx) {
    tokio::time::timeout(Duration::from_secs(20), fx.care.jobs.wait_idle())
        .await
        .expect("the job ended");
}

fn downloads(fx: &Fx) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fx.home.join("Downloads"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn it_asks_with_name_size_and_source_then_downloads_in_the_background() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr -w com.apple.quarantine", true, "");
    let body = bytes(3000);
    let served = body.clone();
    let (addr, _) = serve(move |_, _, _| Resp::ok(served.clone())).await;
    let t = tool(&fx, MAX_DOWNLOAD_BYTES);
    let out = t
        .call(json!({"url": url(addr, "/files/ubuntu.iso")}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    assert_eq!(
        question(&fx).split(". Say yes").next().unwrap(),
        "Emily needs your OK: From 127.0.0.1: download ubuntu.iso, 3 kilobytes, into Downloads"
    );
    // Nothing is written before the yes, and no job runs.
    assert!(downloads(&fx).is_empty());
    assert!(!fx.care.jobs.is_running());
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("started downloading ubuntu.iso"), "{said}");
    finish(&fx).await;
    assert_eq!(downloads(&fx), ["ubuntu.iso"], "no part file is left");
    assert_eq!(
        std::fs::read(fx.home.join("Downloads/ubuntu.iso")).unwrap(),
        body
    );
    let job = fx.care.jobs.last_finished().unwrap();
    assert_eq!(job.kind, JobKind::Download);
    assert_eq!(job.outcome, JobOutcome::Done);
    assert_eq!(
        job.summary,
        "Downloaded ubuntu.iso, 3 kilobytes, into Downloads."
    );
    // Marked as downloaded from the internet; never opened or run.
    let calls = fx.runner.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(
        calls[0].starts_with("xattr -w ai.emily.partial 1")
            && calls[0].ends_with("ubuntu.iso.emily-download"),
        "{calls:?}"
    );
    let calls = calls[1..].to_vec();
    assert!(
        calls[0].starts_with("xattr -w com.apple.quarantine 0083;")
            && calls[0].ends_with("Downloads/ubuntu.iso"),
        "{calls:?}"
    );
    // Where it came from, without the query.
    assert!(
        calls[1].starts_with("xattr -wx com.apple.metadata:kMDItemWhereFroms 62706c697374")
            && calls[1].ends_with("Downloads/ubuntu.iso"),
        "{calls:?}"
    );
    let written = String::from_utf8_lossy(&hex_bytes(&calls[1])).into_owned();
    assert!(
        written.contains("http://127.0.0.1:") && written.contains("/files/ubuntu.iso"),
        "{written}"
    );
}

#[tokio::test]
async fn an_existing_file_is_never_overwritten() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    std::fs::write(fx.home.join("Downloads/a.bin"), "mine").unwrap();
    std::fs::write(fx.home.join("Downloads/a (2).bin"), "mine too").unwrap();
    let (addr, _) = serve(|_, _, _| Resp::ok(bytes(100))).await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/a.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    assert_eq!(
        downloads(&fx),
        ["a (2).bin", "a (3).bin", "a.bin"],
        "{:?}",
        downloads(&fx)
    );
    assert_eq!(
        std::fs::read(fx.home.join("Downloads/a.bin")).unwrap(),
        b"mine"
    );
    assert_eq!(
        std::fs::read(fx.home.join("Downloads/a (2).bin")).unwrap(),
        b"mine too"
    );
}

#[tokio::test]
async fn the_name_comes_from_the_header_and_is_cleaned() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|_, path, _| {
        let name = match path {
            "/one" => "attachment; filename=\"../../evil.sh\"",
            "/two" => "attachment; filename*=UTF-8''my%20file.zip",
            _ => "attachment; filename=\".bashrc\"",
        };
        Resp::ok(bytes(10)).header("Content-Disposition", name)
    })
    .await;
    let t = tool(&fx, MAX_DOWNLOAD_BYTES);
    for (path, expect) in [
        ("/one", "evil.sh"),
        ("/two", "my file.zip"),
        ("/three", "bashrc"),
    ] {
        t.call(json!({"url": url(addr, path)}), &ctx(&fx, 0))
            .await
            .unwrap();
        assert!(
            question(&fx).contains(&format!("download {expect},")),
            "{}",
            question(&fx)
        );
    }
}

#[test]
fn file_names_are_made_safe() {
    assert_eq!(clean_file_name("a/b/c.txt"), "c.txt");
    assert_eq!(clean_file_name("..\\..\\x.exe"), "x.exe");
    assert_eq!(clean_file_name(".hidden"), "hidden");
    assert_eq!(clean_file_name("..."), "download");
    assert_eq!(clean_file_name(""), "download");
    assert_eq!(clean_file_name("a\u{202e}b\u{0}c.txt"), "abc.txt");
    assert_eq!(clean_file_name("what?*.txt"), "what__.txt");
    let long = format!("{}.tar.gz", "x".repeat(300));
    let cleaned = clean_file_name(&long);
    assert!(
        cleaned.len() <= MAX_NAME_BYTES && cleaned.ends_with(".gz"),
        "{cleaned}"
    );
    assert_eq!(numbered("a.bin", 2), "a (2).bin");
    assert_eq!(numbered("a", 3), "a (3)");
    assert_eq!(numbered("a.bin", 1), "a.bin");
    assert_eq!(
        disposition_name("attachment; filename=\"x y.pdf\"").unwrap(),
        "x y.pdf"
    );
    assert_eq!(disposition_name("inline"), None);
}

#[tokio::test]
async fn redirects_are_followed_by_hand_and_at_most_five() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|_, path, _| match path {
        "/start" => Resp::redirect("/real/file.bin"),
        "/real/file.bin" => Resp::ok(bytes(2000)),
        p => {
            let n: u32 = p.trim_start_matches("/hop").parse().unwrap_or(0);
            Resp::redirect(&format!("/hop{}", n + 1))
        }
    })
    .await;
    let t = tool(&fx, MAX_DOWNLOAD_BYTES);
    t.call(json!({"url": url(addr, "/start")}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        question(&fx).contains("download file.bin, 2 kilobytes"),
        "{}",
        question(&fx)
    );
    let e = t
        .call(json!({"url": url(addr, "/hop0")}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("too many redirects"), "{e}");
}

#[tokio::test]
async fn a_server_without_head_is_asked_for_its_first_byte() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|method, _, range| {
        if method == "HEAD" {
            Resp {
                status: 405,
                ..Resp::default()
            }
        } else if range {
            Resp {
                status: 206,
                length: true,
                body: vec![1],
                ..Resp::default()
            }
            .header("Content-Range", "bytes 0-0/5000")
        } else {
            Resp::ok(bytes(5000))
        }
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        question(&fx).contains("download f.bin, 5 kilobytes"),
        "{}",
        question(&fx)
    );
}

#[tokio::test]
async fn too_big_or_too_little_room_is_refused_before_asking() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|_, _, _| Resp {
        status: 200,
        length: true,
        declared: Some(10_000),
        ..Resp::default()
    })
    .await;
    let e = tool(&fx, 5_000)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("over the 5 kilobytes limit"), "{e}");
    assert!(fx.reg.question().is_none());
    // Room: the size plus the margin must fit.
    fx.free.store(10_500, Ordering::Relaxed);
    let e = Download::with_limits(Arc::clone(&fx.care), LOCAL, MAX_DOWNLOAD_BYTES, 1_000)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("not enough free space"), "{e}");
}

#[tokio::test]
async fn an_unknown_size_is_said_and_the_stream_is_capped() {
    let fx = fixture(&[]);
    // No Content-Length: the body ends when the server closes the connection.
    let (addr, _) = serve(|_, _, _| Resp {
        status: 200,
        body: bytes(20_000),
        ..Resp::default()
    })
    .await;
    let t = tool(&fx, 5_000);
    t.call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        question(&fx).contains("size unknown; I will stop at 5 kilobytes"),
        "{}",
        question(&fx)
    );
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    let job = fx.care.jobs.last_finished().unwrap();
    assert_eq!(job.outcome, JobOutcome::Failed);
    assert!(
        job.summary.contains("stopped at the 5 kilobytes limit"),
        "{}",
        job.summary
    );
    assert!(
        downloads(&fx).is_empty(),
        "no part or final file: {:?}",
        downloads(&fx)
    );
}

#[tokio::test]
async fn a_body_that_ends_early_leaves_nothing_behind() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|_, _, _| Resp {
        status: 200,
        length: true,
        declared: Some(5000),
        body: bytes(100),
        ..Resp::default()
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    let job = fx.care.jobs.last_finished().unwrap();
    assert_eq!(job.outcome, JobOutcome::Failed);
    assert!(downloads(&fx).is_empty(), "{:?}", downloads(&fx));
}

#[tokio::test]
async fn cancelling_removes_the_part_file() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|_, _, _| Resp {
        status: 200,
        length: true,
        declared: Some(1_000_000),
        body: bytes(1000),
        slow: Some((200, Duration::from_millis(20))),
        ..Resp::default()
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/big.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    // Wait until the part file exists and has something in it.
    let part = fx.home.join("Downloads/big.bin.emily-download");
    for _ in 0..200 {
        if part.metadata().is_ok_and(|m| m.len() > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(part.exists(), "the part file is there while it runs");
    assert!(fx.care.jobs.is_running());
    fx.care.jobs.cancel_one(Some("big.bin"));
    finish(&fx).await;
    assert!(downloads(&fx).is_empty(), "{:?}", downloads(&fx));
    assert_eq!(
        fx.care.jobs.last_finished().unwrap().outcome,
        JobOutcome::Cancelled
    );
}

#[tokio::test]
async fn only_https_and_public_hosts_are_accepted() {
    let fx = fixture(&[]);
    let (addr, hits) = serve(|_, _, _| Resp::ok(bytes(10))).await;
    let t = Download::new(Arc::clone(&fx.care));
    for (link, expect) in [
        ("http://example.com/a.bin", "only https"),
        ("ftp://example.com/a.bin", "only https"),
        (&format!("https://{addr}/a.bin"), "private or local"),
        ("https://localhost/a.bin", "private or local"),
        ("https://192.168.1.1/a.bin", "private or local"),
        ("https://[::1]/a.bin", "private or local"),
        ("https://user:pw@example.com/a.bin", "name and password"),
        ("not a link", "not a valid link"),
    ] {
        let e = t
            .call(json!({"url": link}), &ctx(&fx, 0))
            .await
            .unwrap_err();
        assert!(e.to_string().contains(expect), "{link}: {e}");
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the server was never contacted"
    );
    assert!(fx.reg.question().is_none());
}

#[tokio::test]
async fn the_folder_must_be_a_plain_folder_under_home() {
    let fx = fixture(&[]);
    std::fs::create_dir_all(fx.home.join("Documents/Work")).unwrap();
    std::fs::create_dir_all(fx.home.join(".ssh")).unwrap();
    let (addr, _) = serve(|_, _, _| Resp::ok(bytes(10))).await;
    let t = tool(&fx, MAX_DOWNLOAD_BYTES);
    let go = |folder: &str| {
        let t = &t;
        let input = json!({"url": url(addr, "/a.bin"), "folder": folder});
        let c = ctx(&fx, 0);
        async move { t.call(input, &c).await }
    };
    for bad in [
        "~/Library",
        "~/Library/Caches",
        "~/Applications",
        "~/.ssh",
        "/etc",
        "/",
        "~/..",
        "~/Nowhere",
    ] {
        assert!(go(bad).await.is_err(), "{bad} should be refused");
    }
    go("~/Documents/Work").await.unwrap();
    assert!(
        question(&fx).contains("into ~/Documents/Work"),
        "{}",
        question(&fx)
    );
}

#[tokio::test]
async fn a_folder_that_changed_since_the_question_is_refused() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|_, _, _| Resp::ok(bytes(10))).await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/a.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    // Downloads becomes a link to a folder outside home.
    let outside = fx.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::remove_dir_all(fx.home.join("Downloads")).unwrap();
    std::os::unix::fs::symlink(&outside, fx.home.join("Downloads")).unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("changed since I asked"), "{said}");
    assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    assert!(!fx.care.jobs.is_running());
}

#[tokio::test]
async fn a_sub_agent_cannot_download_and_the_call_reaches_the_network_so_it_is_egress() {
    let fx = fixture(&[]);
    let (addr, hits) = serve(|_, _, _| Resp::ok(bytes(10))).await;
    let t = tool(&fx, MAX_DOWNLOAD_BYTES);
    let e = t
        .call(json!({"url": url(addr, "/a.bin")}), &sub_agent_ctx(&fx))
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("needs the user's confirmation"),
        "{e}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(t.egress());
    let target = t
        .egress_target(&json!({"url": "https://releases.ubuntu.com/x.iso"}))
        .unwrap();
    assert_eq!(target.shown, "contact releases.ubuntu.com/x.iso");
}

/// The bytes of the hex argument of an `xattr -wx name HEX path` command line.
fn hex_bytes(call: &str) -> Vec<u8> {
    let hex = call.split(' ').nth(3).expect("a hex argument");
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

#[test]
fn the_origin_is_a_binary_plist_the_system_can_read() {
    for url in [
        "https://a.io/x",
        "https://example.com/some/path/file.iso",
        &format!("https://example.com/{}", "p".repeat(300)),
    ] {
        let bytes = where_from_bplist(url).unwrap();
        assert!(bytes.starts_with(b"bplist00"));
        // The real `plutil` reads it back (it only reads a file in a temp folder).
        let plutil = std::path::Path::new("/usr/bin/plutil");
        if !plutil.exists() {
            continue;
        }
        let tmp = crate::testutil::TempDir::new("bplist");
        let file = tmp.path().join("origin.plist");
        std::fs::write(&file, &bytes).unwrap();
        let out = std::process::Command::new(plutil)
            .args(["-p"])
            .arg(&file)
            .output()
            .unwrap();
        let shown = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{shown} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(shown.contains(url), "{shown}");
        assert!(shown.trim_start().starts_with('['), "an array: {shown}");
    }
    assert!(where_from_bplist("https://exämple.com/").is_none());
}

fn sha256_hex(body: &[u8]) -> String {
    Sha256::digest(body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[tokio::test]
async fn a_file_that_is_not_the_size_the_user_was_told_is_refused() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    // HEAD promises 3000; the download then says 4000.
    let (addr, _) = serve(|method, _, _| {
        if method == "HEAD" {
            Resp {
                status: 200,
                length: true,
                declared: Some(3000),
                ..Resp::default()
            }
        } else {
            Resp::ok(bytes(4000))
        }
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    let job = fx.care.jobs.last_finished().unwrap();
    assert_eq!(job.outcome, JobOutcome::Failed);
    assert!(
        job.summary.contains(
            "the server now says the file is 4 kilobytes, not the 3 kilobytes I asked about"
        ),
        "{}",
        job.summary
    );
    assert!(downloads(&fx).is_empty(), "{:?}", downloads(&fx));
}

#[tokio::test]
async fn a_stream_that_outgrows_the_size_the_user_was_told_is_stopped() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    // HEAD says 3000; the download has no length and goes on for 9000.
    let (addr, _) = serve(|method, _, _| {
        if method == "HEAD" {
            Resp {
                status: 200,
                length: true,
                declared: Some(3000),
                ..Resp::default()
            }
        } else {
            Resp {
                status: 200,
                body: bytes(9000),
                ..Resp::default()
            }
        }
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    let job = fx.care.jobs.last_finished().unwrap();
    assert_eq!(job.outcome, JobOutcome::Failed);
    assert!(
        job.summary
            .contains("bigger than the 3 kilobytes I was told about"),
        "{}",
        job.summary
    );
    assert!(downloads(&fx).is_empty());
}

#[test]
fn a_download_of_unknown_size_stops_at_two_gigabytes() {
    assert_eq!(UNKNOWN_SIZE_MAX, 2_000_000_000);
    let fx = fixture(&[]);
    let t = Download::new(Arc::clone(&fx.care));
    assert_eq!(t.unknown_cap, 2_000_000_000);
    assert_eq!(t.max_bytes, 20_000_000_000);
    // With the production limits the question says so.
    let tool = Download::with_limits(Arc::clone(&fx.care), LOCAL, MAX_DOWNLOAD_BYTES, 0);
    assert_eq!(tool.unknown_cap, UNKNOWN_SIZE_MAX);
}

#[tokio::test]
async fn the_question_for_an_unknown_size_says_two_gigabytes() {
    let fx = fixture(&[]);
    let (addr, _) = serve(|_, _, _| Resp {
        status: 200,
        body: bytes(100),
        ..Resp::default()
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        question(&fx)
            .contains("download f.bin, size unknown; I will stop at 2 gigabytes, into Downloads"),
        "{}",
        question(&fx)
    );
}

#[tokio::test]
async fn a_web_page_is_not_the_file() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    let (addr, _) = serve(|method, path, _| match path {
        // The server says "page" at once.
        "/login" => Resp::ok(b"<html>sign in</html>".to_vec())
            .header("Content-Type", "text/html; charset=utf-8"),
        // The server only says it when the real request is made.
        "/later.bin" if method != "HEAD" => {
            Resp::ok(b"<html>oops</html>".to_vec()).header("Content-Type", "text/html")
        }
        "/page.html" => {
            Resp::ok(b"<html>a page</html>".to_vec()).header("Content-Type", "text/html")
        }
        _ => Resp::ok(bytes(100)).header("Content-Type", "application/octet-stream"),
    })
    .await;
    let t = tool(&fx, MAX_DOWNLOAD_BYTES);
    let e = t
        .call(json!({"url": url(addr, "/login")}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("the link gave a web page, not the file"),
        "{e}"
    );
    assert!(fx.reg.question().is_none());
    // A page that was asked for by name is fine.
    t.call(json!({"url": url(addr, "/page.html")}), &ctx(&fx, 0))
        .await
        .unwrap();
    fx.reg.clear();
    // A server that only shows its page on the real request: the job fails, nothing is kept.
    t.call(json!({"url": url(addr, "/later.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    let job = fx.care.jobs.last_finished().unwrap();
    assert_eq!(job.outcome, JobOutcome::Failed);
    assert!(
        job.summary.contains("web page, not the file"),
        "{}",
        job.summary
    );
    assert!(downloads(&fx).is_empty());
}

#[tokio::test]
async fn a_checksum_is_verified_and_a_wrong_file_is_removed() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    let body = bytes(2000);
    let served = body.clone();
    let (addr, _) = serve(move |_, _, _| Resp::ok(served.clone())).await;
    let t = tool(&fx, MAX_DOWNLOAD_BYTES);
    // Right checksum (in capitals, as people paste them).
    let good = sha256_hex(&body).to_uppercase();
    t.call(
        json!({"url": url(addr, "/f.bin"), "sha256": good}),
        &ctx(&fx, 0),
    )
    .await
    .unwrap();
    assert!(
        question(&fx).contains("and check it against the SHA-256 you gave"),
        "{}",
        question(&fx)
    );
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    assert_eq!(
        fx.care.jobs.last_finished().unwrap().outcome,
        JobOutcome::Done
    );
    assert_eq!(downloads(&fx), ["f.bin"]);
    std::fs::remove_file(fx.home.join("Downloads/f.bin")).unwrap();
    // Wrong checksum: the job fails and nothing stays.
    t.call(
        json!({"url": url(addr, "/f.bin"), "sha256": sha256_hex(b"other")}),
        &ctx(&fx, 2),
    )
    .await
    .unwrap();
    say(&fx, 3, "yes").await;
    finish(&fx).await;
    let job = fx.care.jobs.last_finished().unwrap();
    assert_eq!(job.outcome, JobOutcome::Failed);
    assert!(
        job.summary
            .contains("does not match the SHA-256 checksum you gave, so I removed it"),
        "{}",
        job.summary
    );
    assert!(downloads(&fx).is_empty(), "{:?}", downloads(&fx));
    // Not a checksum.
    let e = t
        .call(
            json!({"url": url(addr, "/f.bin"), "sha256": "abc"}),
            &ctx(&fx, 4),
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("64 hexadecimal digits"), "{e}");
}

#[tokio::test]
async fn where_the_file_came_from_is_noted_without_the_query() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    let (addr, _) = serve(|_, _, _| Resp::ok(bytes(100))).await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(
            json!({"url": url(addr, "/f.bin?token=SECRET&x=1#frag")}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    let calls = fx.runner.calls.lock().unwrap().clone();
    let origin = calls
        .iter()
        .find(|c| c.contains("kMDItemWhereFroms"))
        .expect("the origin was noted");
    let written = String::from_utf8_lossy(&hex_bytes(origin)).into_owned();
    assert!(written.contains("/f.bin"), "{written}");
    assert!(
        !written.contains("SECRET") && !written.contains("frag") && !origin.contains("SECRET"),
        "{written}"
    );
}

#[tokio::test]
async fn only_emilys_own_old_part_files_are_swept_when_a_download_starts() {
    let fx = fixture(&["xattr"]);
    let dl = fx.home.join("Downloads");
    // Marked as hers: the xattr check says yes, except for the one that lacks the mark.
    fx.runner.reply(
        &format!(
            "xattr -p ai.emily.partial {}",
            dl.join("unmarked.emily-download").display()
        ),
        false,
        "",
    );
    fx.runner.reply("xattr", true, "");
    let names = [
        "old.emily-download",
        "unmarked.emily-download",
        "fresh.emily-download",
        // Other apps' files: never touched, however old.
        "foo.part",
        "movie.mkv.part",
        "keep.txt",
        "old.iso",
    ];
    for name in names {
        std::fs::write(dl.join(name), "x").unwrap();
    }
    let two_days = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600);
    for name in names.iter().filter(|n| **n != "fresh.emily-download") {
        std::fs::File::open(dl.join(name))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(two_days))
            .unwrap();
    }
    let (addr, _) = serve(|_, _, _| Resp::ok(bytes(100))).await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    // Nothing is touched before the yes.
    assert!(dl.join("old.emily-download").exists());
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    assert_eq!(
        downloads(&fx),
        [
            "f.bin",
            "foo.part",
            "fresh.emily-download",
            "keep.txt",
            "movie.mkv.part",
            "old.iso",
            "unmarked.emily-download"
        ],
        "{:?}",
        downloads(&fx)
    );
}

#[tokio::test]
async fn nothing_is_swept_when_the_mark_cannot_be_checked() {
    // No `xattr` program: no file can be proven to be Emily's.
    let fx = fixture(&[]);
    let dl = fx.home.join("Downloads");
    std::fs::write(dl.join("old.emily-download"), "x").unwrap();
    let two_days = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600);
    std::fs::File::open(dl.join("old.emily-download"))
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(two_days))
        .unwrap();
    let (addr, _) = serve(|_, _, _| Resp::ok(bytes(100))).await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    assert!(dl.join("old.emily-download").exists());
}

#[tokio::test]
async fn the_part_file_is_named_and_marked_as_emilys_while_it_downloads() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    let (addr, _) = serve(|_, _, _| Resp {
        status: 200,
        length: true,
        declared: Some(1_000_000),
        body: bytes(1000),
        slow: Some((200, Duration::from_millis(20))),
        ..Resp::default()
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/big.bin")}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    let part = fx.home.join("Downloads/big.bin.emily-download");
    for _ in 0..200 {
        if part.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(part.exists());
    for _ in 0..100 {
        if fx.runner.called("xattr -w ai.emily.partial 1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        fx.runner
            .called(&format!("xattr -w ai.emily.partial 1 {}", part.display())),
        "{:?}",
        fx.runner.calls.lock().unwrap()
    );
    fx.care.jobs.cancel_one(Some("big.bin"));
    finish(&fx).await;
    assert!(downloads(&fx).is_empty());
}

#[tokio::test]
async fn a_long_name_is_spoken_short_but_saved_whole() {
    let fx = fixture(&["xattr"]);
    fx.runner.reply("xattr", true, "");
    let long = format!("{}.bin", "a".repeat(100));
    let name = long.clone();
    let (addr, _) = serve(move |_, _, _| {
        Resp::ok(bytes(10)).header(
            "Content-Disposition",
            &format!("attachment; filename=\"{name}\""),
        )
    })
    .await;
    tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/x")}), &ctx(&fx, 0))
        .await
        .unwrap();
    let q = question(&fx);
    assert!(
        q.contains(&format!("download {}...", "a".repeat(57))),
        "{q}"
    );
    assert!(!q.contains(&"a".repeat(58)), "{q}");
    say(&fx, 1, "yes").await;
    finish(&fx).await;
    assert_eq!(downloads(&fx), [long]);
}

#[tokio::test]
async fn a_downloads_folder_that_leads_outside_home_is_explained() {
    let fx = fixture(&[]);
    let outside = fx.root.join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::remove_dir_all(fx.home.join("Downloads")).unwrap();
    std::os::unix::fs::symlink(&outside, fx.home.join("Downloads")).unwrap();
    let (addr, hits) = serve(|_, _, _| Resp::ok(bytes(10))).await;
    let e = tool(&fx, MAX_DOWNLOAD_BYTES)
        .call(json!({"url": url(addr, "/f.bin")}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("your Downloads folder leads to"),
        "{e}"
    );
    assert!(e.to_string().contains("outside your home folder"), "{e}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}
