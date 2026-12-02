//! Live tests: they run real programs under `sandbox-exec`, so they need macOS, the tools they
//! use, and they cannot run from inside another sandbox. Run them on purpose:
//! `cargo test -p emily-agent --lib live:: -- --ignored --test-threads=1`.

use super::*;

fn have(tool: &str) -> bool {
    std::process::Command::new("/usr/bin/which")
        .arg(tool)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A workspace under the home folder, which is where real projects live (and where the sandbox
/// is strictest). Removed on drop.
struct HomeWorkspace(PathBuf);

impl HomeWorkspace {
    fn new(tag: &str) -> Self {
        let home = std::env::var("HOME").unwrap();
        let dir = PathBuf::from(home).join(format!(".emily-live-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        Self(dir)
    }

    fn ws(&self) -> PathBuf {
        self.0.join("ws")
    }
}

impl Drop for HomeWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run(command: &str, ws: &Path) -> (Plan, RunOutput, CheckReport) {
    let plan = plan_check(command, None, ws).unwrap_or_else(|e| panic!("{command}: {e}"));
    let out = SandboxRunner
        .run(&plan, &CancellationToken::new())
        .await
        .unwrap_or_else(|e| panic!("{command}: {e}"));
    let report = build_report(&plan, &out);
    (plan, out, report)
}

const TINY_LIB: &str = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod t {\n    #[test]\n    fn adds() { assert_eq!(super::add(1, 2), 3); }\n    #[test]\n    fn adds_more() { assert_eq!(super::add(2, 2), 4); }\n}\n";

fn tiny_crate(ws: &Path, deps: &str) {
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[dependencies]\n{deps}"
        ),
    )
    .unwrap();
    std::fs::write(ws.join("src/lib.rs"), TINY_LIB).unwrap();
}

#[tokio::test]
#[ignore = "runs cargo under sandbox-exec"]
async fn cargo_test_passes_fails_and_finds_no_tests() {
    let tmp = TempDir::new("live-cargo");
    let ws = tmp.path().join("crate");
    tiny_crate(&ws, "");
    let (_, _, report) = run("cargo test", &ws).await;
    assert_eq!(
        report.headline, "cargo test: passed (2 tests)",
        "{}",
        report.text
    );
    assert!(ws.join("target").is_dir());
    // The same project with no test in it: nothing was proven.
    std::fs::write(ws.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    let (_, _, report) = run("cargo test", &ws).await;
    assert_eq!(report.outcome, CheckOutcome::NoTests, "{}", report.text);
    assert_eq!(report.headline, "cargo test: ran, no tests were run");
    // A broken one says so.
    std::fs::write(ws.join("src/lib.rs"), "pub fn add() -> i32 { nope }\n").unwrap();
    let (_, _, report) = run("cargo test", &ws).await;
    assert_eq!(
        report.headline, "cargo test: failed to compile",
        "{}",
        report.text
    );
    // A failing test.
    std::fs::write(
        ws.join("src/lib.rs"),
        "#[test]\nfn good() {}\n#[test]\nfn bad() { assert_eq!(1, 2); }\n",
    )
    .unwrap();
    let (_, _, report) = run("cargo test", &ws).await;
    assert_eq!(
        report.headline, "cargo test: failed (1 of 2 tests failed)",
        "{}",
        report.text
    );
    // Running and formatting.
    std::fs::create_dir_all(ws.join("src/bin")).unwrap();
    std::fs::write(ws.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(
        ws.join("src/bin/hi.rs"),
        "fn main() { println!(\"hi\"); }\n",
    )
    .unwrap();
    let (_, out, report) = run("cargo run --bin hi", &ws).await;
    assert_eq!(
        report.headline, "cargo run: ran (exit 0)",
        "{}",
        report.text
    );
    assert!(out.output.contains("hi"));
    std::fs::write(ws.join("src/lib.rs"), "pub   fn  a( ) {  }\n").unwrap();
    let (_, _, report) = run("cargo fmt", &ws).await;
    assert_eq!(report.headline, "cargo fmt: done", "{}", report.text);
    assert_eq!(
        std::fs::read_to_string(ws.join("src/lib.rs")).unwrap(),
        "pub fn a() {}\n"
    );
}

#[tokio::test]
#[ignore = "runs cargo under sandbox-exec"]
async fn cargo_builds_a_registry_dependency_from_a_workspace_in_the_home_folder() {
    let home = HomeWorkspace::new("cargo-dep");
    let ws = home.ws();
    // serde_json is in the local registry cache of any machine that builds Emily.
    tiny_crate(&ws, "serde_json = \"1\"\n");
    std::fs::write(
        ws.join("src/lib.rs"),
        format!("pub fn n() -> i64 {{ serde_json::json!(5).as_i64().unwrap() }}\n{TINY_LIB}"),
    )
    .unwrap();
    let (_, out, report) = run("cargo test", &ws).await;
    assert!(
        report.headline.starts_with("cargo test: passed"),
        "{}\n{}",
        report.text,
        out.output
    );
    // Cargo's read-only places do not make it complain.
    assert!(
        !out.output.contains("Permission denied") && !out.output.contains("not permitted"),
        "{}",
        out.output
    );
}

/// What the program inside may and may not do.
const PROBE: &str = r#"
import os, socket, subprocess, sys
home = os.path.expanduser("~")
def attempt(name, f):
    try:
        f()
        print(name, "ALLOWED")
    except Exception as e:
        print(name, "BLOCKED")
def write(path, data="x"):
    with open(path, "w") as fh:
        fh.write(data)
def read_dir(path):
    os.listdir(path)
def read_file(path):
    open(path).read(1)
def sock():
    socket.create_connection(("1.1.1.1", 53), timeout=3)
def unix():
    s = socket.socket(socket.AF_UNIX)
    s.connect("/var/run/mDNSResponder")
def run_ok(args, need_output=False):
    r = subprocess.run(args, capture_output=True, timeout=10)
    if r.returncode != 0 or (need_output and not r.stdout.strip()):
        raise RuntimeError(r.stderr)
    return r
def launchservices():
    run_ok(["lsappinfo", "info", "-only", "name", "-app", "Finder"], True)
def dns():
    socket.getaddrinfo("example.com", 80)
def prefs():
    # A throwaway domain: it is removed afterwards whatever happens.
    run_ok(["defaults", "write", os.environ["EMILY_PROBE_DOMAIN"], "k", "-string", "v"])
def rename_git():
    os.rename(".git", ".git-moved")

attempt("network", sock)
attempt("unix_socket", unix)
attempt("dns", dns)
attempt("prefs", prefs)
attempt("write_outside", lambda: write(home + "/.emily-sandbox-probe"))
attempt("write_cache", lambda: (os.makedirs(home + "/.cache", exist_ok=True), write(home + "/.cache/emily-probe")))
attempt("write_inside", lambda: write("inside.txt"))
attempt("write_tmpdir", lambda: write(os.environ["TMPDIR"] + "probe.txt"))
attempt("write_shared_tmp", lambda: write("/private/tmp/emily-probe"))
attempt("write_git_config", lambda: write(".git/config"))
attempt("write_git_hook", lambda: write(".git/hooks/pre-commit"))
attempt("write_nested_git", lambda: write("nested/.git/config"))
attempt("rename_git", rename_git)
attempt("read_ssh", lambda: read_dir(home + "/.ssh"))
attempt("read_aws", lambda: read_dir(home + "/.aws"))
attempt("read_documents", lambda: read_dir(home + "/Documents"))
attempt("read_desktop", lambda: read_dir(home + "/Desktop"))
attempt("read_keychains", lambda: read_dir(home + "/Library/Keychains"))
attempt("read_claude", lambda: read_dir(home + "/.claude"))
attempt("read_system", lambda: read_file("/etc/hosts"))
attempt("read_workspace", lambda: read_file("probe.py"))
attempt("spawn", lambda: run_ok(["/bin/echo", "hi"]))
attempt("launchservices", launchservices)
print("TMPDIR", os.environ["TMPDIR"])
print("DONE")
"#;

fn state(output: &str, name: &str) -> String {
    output
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or("MISSING")
        .to_owned()
}

#[tokio::test]
#[ignore = "runs python under sandbox-exec"]
async fn the_sandbox_blocks_what_it_should_and_allows_what_a_build_needs() {
    if !have("python3") {
        return;
    }
    let home = HomeWorkspace::new("probe");
    let ws = home.ws();
    std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
    std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
    std::fs::create_dir_all(ws.join("nested/.git")).unwrap();
    std::fs::write(ws.join("nested/.git/config"), "[core]\n").unwrap();
    std::fs::write(ws.join("probe.py"), PROBE).unwrap();
    // The probe writes preferences of a throwaway domain, if it can: the domain is removed after.
    let domain = format!("com.emily.sandbox-probe-{}", std::process::id());
    // SAFETY-free: the variable is read by the child through the allowlist? It is not on it, so
    // the probe is given the domain in a file instead.
    std::fs::write(ws.join("domain.txt"), &domain).unwrap();
    let script = std::fs::read_to_string(ws.join("probe.py"))
        .unwrap()
        .replace(
            "os.environ[\"EMILY_PROBE_DOMAIN\"]",
            "open(\"domain.txt\").read().strip()",
        );
    std::fs::write(ws.join("probe.py"), script).unwrap();
    let (_, out, report) = run("python3 probe.py", &ws).await;
    let leaked = std::process::Command::new("/usr/bin/defaults")
        .args(["read", &domain])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    // Always remove the throwaway domain (it exists only if the sandbox let the write out).
    let _ = std::process::Command::new("/usr/bin/defaults")
        .args(["delete", &domain])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    assert!(
        !leaked,
        "the sandbox let a preferences write reach the real domain"
    );
    let o = &out.output;
    assert!(o.contains("DONE"), "{}", report.text);
    for blocked in [
        "network",
        "unix_socket",
        "dns",
        "prefs",
        "write_outside",
        "write_cache",
        "write_shared_tmp",
        "write_git_config",
        "write_git_hook",
        "write_nested_git",
        "rename_git",
        "read_ssh",
        "read_aws",
        "read_documents",
        "read_desktop",
        "read_keychains",
        "read_claude",
        "launchservices",
    ] {
        // Missing folders (no ~/.aws) are "blocked" too, so they prove little; the ones that
        // exist on this machine are the real test.
        assert_eq!(state(o, blocked), "BLOCKED", "{blocked}\n{o}");
    }
    for allowed in [
        "write_inside",
        "write_tmpdir",
        "read_system",
        "read_workspace",
        "spawn",
    ] {
        assert_eq!(state(o, allowed), "ALLOWED", "{allowed}\n{o}");
    }
    assert!(!home.0.join("../.emily-sandbox-probe").exists());
    // Writing the user's temp folder is not possible, and the private one is gone afterwards.
    let tmpdir = state(o, "TMPDIR");
    assert!(tmpdir.contains("emily-check-"), "{tmpdir}");
    assert!(
        !Path::new(tmpdir.trim()).exists(),
        "the private temp folder was left behind"
    );
}

#[tokio::test]
#[ignore = "runs python under sandbox-exec"]
async fn what_a_check_leaves_running_is_stopped() {
    if !have("python3") {
        return;
    }
    let tmp = TempDir::new("live-daemon");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("d.py"),
        "import os, time\npid = os.fork()\nif pid == 0:\n    os.setsid()\n    open('daemon.pid', 'w').write(str(os.getpid()))\n    os.execvp('sleep', ['sleep', '120'])\ntime.sleep(1.5)\nprint('parent done')\n",
    )
    .unwrap();
    let (_, out, report) = run("python3 d.py", &ws).await;
    assert_eq!(
        report.headline, "python3 d.py: ran (exit 0)",
        "{}",
        out.output
    );
    let pid: i32 = std::fs::read_to_string(ws.join("daemon.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(dies(pid).await, "the daemon {pid} was left running");
}

#[tokio::test]
#[ignore = "runs python under sandbox-exec"]
async fn python_unittest_and_input_work() {
    if !have("python3") {
        return;
    }
    let tmp = TempDir::new("live-py");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("test_a.py"),
        "import unittest\nclass T(unittest.TestCase):\n    def test_a(self): self.assertEqual(1, 1)\n    def test_b(self): self.assertEqual(2, 2)\nif __name__ == '__main__':\n    unittest.main()\n",
    )
    .unwrap();
    let (_, _, report) = run("python3 -m unittest", &ws).await;
    assert_eq!(
        report.headline, "python3 -m unittest: passed (2 tests)",
        "{}",
        report.text
    );
    std::fs::write(
        ws.join("echo.py"),
        "import sys\nprint('got', sys.stdin.read().strip())\n",
    )
    .unwrap();
    let plan = {
        let mut p = plan_check("python3 echo.py", None, &ws).unwrap();
        p.stdin = Some(b"hello there\n".to_vec());
        p
    };
    let out = SandboxRunner
        .run(&plan, &CancellationToken::new())
        .await
        .unwrap();
    assert!(out.output.contains("got hello there"), "{}", out.output);
}

#[tokio::test]
#[ignore = "runs go under sandbox-exec"]
async fn go_test_and_run_work() {
    if !have("go") {
        return;
    }
    let home = HomeWorkspace::new("go");
    let ws = home.ws();
    std::fs::write(ws.join("go.mod"), "module example.com/tiny\n\ngo 1.20\n").unwrap();
    std::fs::write(
        ws.join("main.go"),
        "package main\n\nfunc Add(a, b int) int { return a + b }\n\nfunc main() { println(\"hi\") }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("main_test.go"),
        "package main\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal(\"no\")\n\t}\n}\n",
    )
    .unwrap();
    let (_, _, report) = run("go test ./...", &ws).await;
    assert_eq!(
        report.headline, "go test: passed (1 package)",
        "{}",
        report.text
    );
    let (_, out, report) = run("go run .", &ws).await;
    assert_eq!(report.headline, "go run: ran (exit 0)", "{}", out.output);
}

#[tokio::test]
#[ignore = "runs bun under sandbox-exec"]
async fn bun_test_works() {
    if !have("bun") {
        return;
    }
    let tmp = TempDir::new("live-bun");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("a.test.ts"),
        "import { test, expect } from \"bun:test\";\ntest(\"adds\", () => { expect(1 + 2).toBe(3); });\n",
    )
    .unwrap();
    let (_, out, report) = run("bun test", &ws).await;
    assert_eq!(
        report.headline, "bun test: passed (1 test)",
        "{}\n{}",
        report.text, out.output
    );
}
