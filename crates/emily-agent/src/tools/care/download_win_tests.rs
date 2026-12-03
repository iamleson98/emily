//! Windows tests of `download`: a tiny HTTP server on this computer, the Mark of the Web on the
//! finished file, and Emily's own part files told by their stream.

use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::super::mark_win;
use super::super::testkit::{Fx, ctx, fixture, open_for_times, question, say, staged};
use super::*;
use crate::confirm::Resolution;

/// A server that answers every request with `body` (as `name` when given).
async fn serve(body: Vec<u8>, name: Option<&'static str>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head_only = buf.starts_with(b"HEAD");
                let mut head = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n",
                    body.len()
                );
                if let Some(n) = name {
                    head.push_str(&format!(
                        "Content-Disposition: attachment; filename=\"{n}\"\r\n"
                    ));
                }
                head.push_str("\r\n");
                if sock.write_all(head.as_bytes()).await.is_err() || head_only {
                    return;
                }
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    addr
}

const LOCAL: Policy = Policy {
    https_only: false,
    allow_private: true,
};

fn tool(fx: &Fx) -> Download {
    Download::with_limits(Arc::clone(&fx.care), LOCAL, 1_000_000_000, 0)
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

/// Download `path` from the server after the user's yes.
async fn fetch(fx: &Fx, addr: SocketAddr, path: &str) {
    let out = tool(fx)
        .call(json!({"url": format!("http://{addr}{path}")}), &ctx(fx, 0))
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    let Resolution::Ran(said) = say(fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("started downloading"), "{said}");
    finish(fx).await;
}

#[tokio::test]
async fn a_download_asks_first_and_gets_the_mark_of_the_web() {
    let fx = fixture(&[]);
    let addr = serve(vec![7u8; 5_000], None).await;
    let out = tool(&fx)
        .call(
            json!({"url": format!("http://{addr}/files/setup.exe?token=secret")}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    let q = question(&fx);
    assert!(
        q.contains("download setup.exe, 5 kilobytes, into Downloads"),
        "{q}"
    );
    // Nothing is fetched before the yes.
    assert!(downloads(&fx).is_empty());
    let Resolution::Ran(_) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    finish(&fx).await;
    assert_eq!(downloads(&fx), ["setup.exe"]);
    let file = fx.home.join("Downloads").join("setup.exe");
    assert_eq!(std::fs::read(&file).unwrap(), vec![7u8; 5_000]);
    let mark = mark_win::zone_of(&file).expect("the file is marked");
    assert!(mark.starts_with("[ZoneTransfer]\r\nZoneId=3\r\n"), "{mark}");
    assert!(
        mark.contains(&format!("HostUrl=http://{addr}/files/setup.exe")),
        "{mark}"
    );
    assert!(!mark.contains("secret"), "{mark}");
    // The part file's own mark does not stay on the finished file.
    assert!(!mark_win::is_part(&file));
}

#[tokio::test]
async fn only_emilys_own_old_part_files_are_swept() {
    let fx = fixture(&[]);
    let dir = fx.home.join("Downloads");
    let old = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    let age = |p: &Path| {
        open_for_times(p)
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
    };
    let mine = dir.join("old.zip.emily-download");
    std::fs::write(&mine, b"x").unwrap();
    assert!(mark_win::mark_part(&mine));
    age(&mine);
    // Same ending, but not marked: another program's, or the user's.
    let unmarked = dir.join("other.zip.emily-download");
    std::fs::write(&unmarked, b"x").unwrap();
    age(&unmarked);
    // Marked, but recent: a download that may still be running.
    let recent = dir.join("now.zip.emily-download");
    std::fs::write(&recent, b"x").unwrap();
    assert!(mark_win::mark_part(&recent));
    let foreign = dir.join("movie.mkv.part");
    std::fs::write(&foreign, b"x").unwrap();
    age(&foreign);
    let addr = serve(b"hello".to_vec(), Some("a.txt")).await;
    fetch(&fx, addr, "/a").await;
    assert!(!mine.exists());
    assert!(unmarked.exists() && recent.exists() && foreign.exists());
    assert!(dir.join("a.txt").exists());
}

#[tokio::test]
async fn a_name_a_device_would_take_is_saved_safely() {
    let fx = fixture(&[]);
    let addr = serve(b"data".to_vec(), Some("CON.txt")).await;
    fetch(&fx, addr, "/x").await;
    assert_eq!(downloads(&fx), ["_CON.txt"]);
    assert!(mark_win::zone_of(&fx.home.join("Downloads").join("_CON.txt")).is_some());
}

#[tokio::test]
async fn appdata_is_never_a_download_folder() {
    let fx = fixture(&[]);
    let addr = serve(b"data".to_vec(), None).await;
    let err = tool(&fx)
        .call(
            json!({"url": format!("http://{addr}/a.bin"), "folder": "~/AppData/Roaming"}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not ~/AppData"), "{err}");
    let err = tool(&fx)
        .call(
            json!({"url": format!("http://{addr}/a.bin"), "folder": "~\\AppData\\Local"}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not ~/AppData"), "{err}");
}
