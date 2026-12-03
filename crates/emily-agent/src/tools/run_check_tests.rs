use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::time::Duration;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::super::platform_paths::canonicalize;
use super::*;
use crate::testutil::{TempDir, test_ctx};

fn s(text: &str) -> String {
    text.to_owned()
}

/// A workspace with the files the allowlist looks for.
fn workspace(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    std::fs::create_dir_all(ws.join("node_modules/.bin")).unwrap();
    for f in [
        "main.py",
        "app.js",
        "notes.txt",
        "node_modules/.bin/vitest",
        "node_modules/.bin/jest",
        "node_modules/.bin/prettier",
        "node_modules/.bin/eslint",
        "sub/tool.py",
    ] {
        std::fs::write(ws.join(f), "x\n").unwrap();
    }
    (tmp, ws)
}

// ---- splitting ----

#[test]
fn commands_are_split_like_plain_shell_words() {
    let ok = |c: &str| split_command(c).unwrap();
    assert_eq!(ok("cargo test"), ["cargo", "test"]);
    assert_eq!(
        ok("  cargo   test  --  --nocapture "),
        ["cargo", "test", "--", "--nocapture"]
    );
    assert_eq!(ok("pytest -k 'a or b'"), ["pytest", "-k", "a or b"]);
    assert_eq!(
        ok(r#"pytest -k "a or \"b\"""#),
        ["pytest", "-k", "a or \"b\""]
    );
    assert_eq!(ok(r"pytest my\ file.py"), ["pytest", "my file.py"]);
    assert_eq!(ok("pytest ''"), ["pytest", ""]);
    assert!(ok("").is_empty());
    assert!(ok("   ").is_empty());
}

#[test]
fn unquoted_shell_characters_are_refused() {
    for bad in [
        "cargo test; rm -rf ~",
        "cargo test | tee log",
        "cargo test && echo done",
        "cargo test & ",
        "cargo test > out.txt",
        "cargo test < in.txt",
        "cargo test $HOME",
        "cargo test `id`",
        "cargo test $(id)",
        "(cargo test)",
        "pytest a;b",
    ] {
        let err = split_command(bad).unwrap_err();
        assert!(err.contains("not allowed outside quotes"), "{bad:?}: {err}");
    }
}

#[test]
fn quoted_characters_are_plain_text_and_line_breaks_never_pass() {
    // There is no shell, so inside quotes (or escaped) these are just characters.
    let ok = |c: &str| split_command(c).unwrap();
    assert_eq!(
        ok("pytest -k \"a and (b or c)\""),
        ["pytest", "-k", "a and (b or c)"]
    );
    assert_eq!(ok("pytest -k 'x|y;z$HOME'"), ["pytest", "-k", "x|y;z$HOME"]);
    assert_eq!(ok(r"pytest a\;b"), ["pytest", "a;b"]);
    assert_eq!(
        ok("go test -run \"TestA$\""),
        ["go", "test", "-run", "TestA$"]
    );
    // A command is one line, whatever the quoting.
    for bad in [
        "cargo test\nrm x",
        "cargo test\r\n",
        "pytest 'a\nb'",
        "pytest \"a\rb\"",
        "pytest a\0b",
    ] {
        let err = split_command(bad).unwrap_err();
        assert!(err.contains("one line"), "{bad:?}: {err}");
    }
    assert!(split_command("pytest 'unclosed").is_err());
    assert!(split_command("pytest \"unclosed").is_err());
    assert!(split_command("pytest trailing\\").is_err());
}

// ---- the allowlist ----

#[test]
fn allowed_commands_become_plans() {
    let (_tmp, ws) = workspace("rc-allow");
    for (command, label, program, kind) in [
        ("cargo check", "cargo check", "cargo", CheckKind::Build),
        (
            "cargo test --workspace -- --nocapture",
            "cargo test",
            "cargo",
            CheckKind::Test,
        ),
        (
            "cargo build --release",
            "cargo build",
            "cargo",
            CheckKind::Build,
        ),
        (
            "cargo clippy --all-targets -- -D warnings",
            "cargo clippy",
            "cargo",
            CheckKind::Build,
        ),
        (
            "cargo fmt --check",
            "cargo fmt --check",
            "cargo",
            CheckKind::Build,
        ),
        (
            "cargo fmt --all -- --check",
            "cargo fmt --check",
            "cargo",
            CheckKind::Build,
        ),
        ("cargo fmt", "cargo fmt", "cargo", CheckKind::Fix),
        ("cargo fmt --all", "cargo fmt", "cargo", CheckKind::Fix),
        (
            "cargo clippy --fix --allow-dirty",
            "cargo clippy --fix",
            "cargo",
            CheckKind::Fix,
        ),
        ("cargo run -- 1 2", "cargo run", "cargo", CheckKind::Run),
        ("pytest", "pytest", "pytest", CheckKind::Test),
        (
            "pytest -q tests/test_a.py -k parse",
            "pytest tests/test_a.py -k parse",
            "pytest",
            CheckKind::Test,
        ),
        (
            "python3 main.py",
            "python3 main.py",
            "python3",
            CheckKind::Run,
        ),
        (
            "python3 -u main.py 1 2",
            "python3 main.py",
            "python3",
            CheckKind::Run,
        ),
        (
            "python3 sub/tool.py",
            "python3 sub/tool.py",
            "python3",
            CheckKind::Run,
        ),
        (
            "python3 -m pytest -q",
            "python3 -m pytest",
            "python3",
            CheckKind::Test,
        ),
        (
            "python3 -m unittest discover",
            "python3 -m unittest",
            "python3",
            CheckKind::Test,
        ),
        (
            "python3 -m py_compile main.py",
            "python3 -m py_compile",
            "python3",
            CheckKind::Build,
        ),
        ("npm test", "npm test", "npm", CheckKind::Test),
        ("npm run build", "npm run build", "npm", CheckKind::Build),
        ("pnpm run lint", "pnpm run lint", "pnpm", CheckKind::Build),
        ("yarn test", "yarn test", "yarn", CheckKind::Test),
        (
            "yarn run typecheck",
            "yarn run typecheck",
            "yarn",
            CheckKind::Build,
        ),
        ("node app.js", "node app.js", "node", CheckKind::Run),
        ("node --test", "node --test", "node", CheckKind::Test),
        ("tsc --noEmit", "tsc", "tsc", CheckKind::Build),
        ("go build ./...", "go build", "go", CheckKind::Build),
        (
            "go test ./... -run TestX",
            "go test -run TestX",
            "go",
            CheckKind::Test,
        ),
        ("go vet ./...", "go vet", "go", CheckKind::Build),
        ("go run . 3", "go run", "go", CheckKind::Run),
        ("go fmt ./...", "go fmt", "go", CheckKind::Fix),
        ("gofmt -w main.go", "gofmt -w", "gofmt", CheckKind::Fix),
        ("gofmt -l .", "gofmt", "gofmt", CheckKind::Build),
        ("make test", "make test", "make", CheckKind::Test),
        ("make check -j4", "make check", "make", CheckKind::Test),
        ("make build -j 8", "make build", "make", CheckKind::Build),
        ("ruff check .", "ruff check", "ruff", CheckKind::Build),
        (
            "ruff check --fix .",
            "ruff check --fix",
            "ruff",
            CheckKind::Fix,
        ),
        (
            "ruff format --check",
            "ruff format --check",
            "ruff",
            CheckKind::Build,
        ),
        ("ruff format .", "ruff format", "ruff", CheckKind::Fix),
        ("mypy src", "mypy", "mypy", CheckKind::Build),
        ("bun test", "bun test", "bun", CheckKind::Test),
    ] {
        let plan = plan_check(command, None, &ws).unwrap_or_else(|e| panic!("{command}: {e}"));
        assert_eq!(plan.label, label, "{command}");
        assert_eq!(plan.program, program, "{command}");
        assert_eq!(plan.kind, kind, "{command}");
        assert_eq!(plan.cwd, canonicalize(&ws).unwrap());
        assert_eq!(plan.timeout, Duration::from_secs(180));
    }
    // npx runs the project's own installed copy, by path.
    let plan = plan_check("npx vitest run", None, &ws).unwrap();
    assert_eq!(plan.label, "npx vitest");
    assert!(
        Path::new(&plan.program).ends_with("node_modules/.bin/vitest"),
        "{}",
        plan.program
    );
    assert_eq!(plan.args, ["run"]);
    assert_eq!(
        plan_check("npx eslint --fix .", None, &ws).unwrap().kind,
        CheckKind::Fix
    );
    assert_eq!(
        plan_check("npx prettier --write .", None, &ws)
            .unwrap()
            .kind,
        CheckKind::Fix
    );
    assert_eq!(
        plan_check("npx prettier --check .", None, &ws)
            .unwrap()
            .kind,
        CheckKind::Build
    );
    // A quoted argument keeps its characters.
    assert_eq!(
        plan_check("pytest -k \"a and (b or c)\"", None, &ws)
            .unwrap()
            .args,
        ["-k", "a and (b or c)"]
    );
}

#[test]
fn everything_else_is_refused() {
    let (_tmp, ws) = workspace("rc-refuse");
    for bad in [
        "",
        "rm -rf target",
        "ls",
        "bash -c 'cargo test'",
        "sh run.sh",
        "curl https://example.com",
        "git status",
        "cargo install ripgrep",
        "cargo publish",
        "cargo test --config build.rustc-wrapper='x'",
        "cargo test --config=build.rustc-wrapper=x",
        "cargo test -Zunstable-options",
        "cargo +nightly test",
        "cargo",
        "python3",
        "python3 -c 'print(1)'",
        "python3 -m pip install requests",
        "python3 -m http.server",
        "python3 notes.txt",
        "python3 missing.py",
        "python3 ../outside.py",
        "python3 /etc/hosts.py",
        "pip install x",
        "npm install",
        "npm run start",
        "npm run dev",
        "npm test -- --watch",
        "npm test --script-shell=/bin/sh",
        "npm publish",
        "yarn add left-pad",
        "node -e 'x'",
        "node notes.txt",
        "npx cowsay hi",
        "npx create-react-app x",
        "go install x",
        "go get x",
        "go test -exec ./evil ./...",
        "go test --exec ./evil ./...",
        "go test --toolexec=./evil ./...",
        "go test -toolexec ./evil ./...",
        "go test -overlay x.json",
        "swift build",
        "swift test",
        "make",
        "make install",
        "make test CC=evil",
        "make test -f /tmp/Makefile",
        "mypy --install-types",
        "gofmt main.go",
        "dotnet build",
        "mvn -q test",
        "gradle test",
        "deno test",
        "bun install",
        "pytest ../other",
        "pytest /etc",
        "pytest ~/secret",
        "cargo test --manifest-path /etc/Cargo.toml",
        "cargo build --target-dir=../elsewhere",
    ] {
        assert!(
            plan_check(bad, None, &ws).is_err(),
            "{bad:?} must be refused"
        );
    }
}

#[test]
fn options_that_make_a_check_hollow_are_refused() {
    let (_tmp, ws) = workspace("rc-hollow");
    for bad in [
        "cargo test --help",
        "cargo test -h",
        "cargo test --version",
        "cargo test -V",
        "cargo test --no-run",
        "cargo test -- --list",
        "cargo test -- --help",
        "pytest --collect-only",
        "pytest --co",
        "pytest --collect",
        "pytest --help",
        "python3 -m pytest --co -q",
        "npx jest --listTests",
        "npx jest --passWithNoTests",
        "npx vitest --help",
        "ruff check --exit-zero",
        "ruff check --help",
        "go test -c",
        "go test -list .",
        "make test --dry-run",
    ] {
        assert!(
            plan_check(bad, None, &ws).is_err(),
            "{bad:?} must be refused"
        );
    }
    // Ordinary neighbours stay fine.
    for ok in [
        "cargo test --lib",
        "pytest -q --maxfail=1",
        "cargo test --no-fail-fast",
    ] {
        assert!(plan_check(ok, None, &ws).is_ok(), "{ok}");
    }
}

#[test]
fn npx_never_installs() {
    let (tmp, ws) = workspace("rc-npx");
    let bare = tmp.path().join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    let err = plan_check("npx tsc --noEmit", None, &bare).unwrap_err();
    assert!(
        err.contains("not installed") && err.contains("never installs"),
        "{err}"
    );
    // A tool installed in the project folder or above it is found.
    assert!(plan_check("npx jest", Some("sub"), &ws).is_ok());
}

// Windows virtualenvs keep their programs in `Scripts\` as `.exe` files; planning checks there
// comes with the Windows sandbox (Batch 4 of docs/plans/windows-parity.md).
#[cfg(unix)]
#[test]
fn a_virtualenv_is_preferred() {
    let (_tmp, ws) = workspace("rc-venv");
    std::fs::create_dir_all(ws.join(".venv/bin")).unwrap();
    for f in ["python3", "pytest"] {
        std::fs::write(ws.join(".venv/bin").join(f), "").unwrap();
    }
    let py = plan_check("python3 main.py", None, &ws).unwrap();
    assert!(py.program.ends_with(".venv/bin/python3"), "{}", py.program);
    let pt = plan_check("pytest -q", None, &ws).unwrap();
    assert!(pt.program.ends_with(".venv/bin/pytest"), "{}", pt.program);
    // No venv: the bare name.
    let (_t, other) = workspace("rc-novenv");
    assert_eq!(
        plan_check("pytest", None, &other).unwrap().program,
        "pytest"
    );
}

#[test]
fn labels_stay_short() {
    let (_tmp, ws) = workspace("rc-label");
    let long = format!("{}.py", "a".repeat(120));
    std::fs::write(ws.join(&long), "x").unwrap();
    let plan = plan_check(&format!("python3 {long}"), None, &ws).unwrap();
    assert!(plan.label.chars().count() <= 60, "{}", plan.label);
    assert!(plan.label.ends_with('\u{2026}'));
}

#[test]
fn the_working_folder_stays_inside_the_workspace() {
    // `tmp` is only read by the link part below, which needs unix links.
    #[cfg_attr(not(unix), allow(unused_variables))]
    let (tmp, ws) = workspace("rc-cwd");
    let plan = plan_check("cargo test", Some("sub"), &ws).unwrap();
    assert!(plan.cwd.ends_with("sub"));
    assert!(plan_check("cargo test", Some("."), &ws).is_ok());
    for bad in [
        "..",
        "../..",
        "/",
        "/etc",
        "sub/../..",
        "missing",
        "notes.txt",
    ] {
        assert!(
            plan_check("cargo test", Some(bad), &ws).is_err(),
            "cwd {bad:?} must be refused"
        );
    }
    // An absolute path to a folder inside is fine; a link out is not.
    let inside = canonicalize(&ws).unwrap().join("sub");
    assert!(plan_check("cargo test", Some(inside.to_str().unwrap()), &ws).is_ok());
    #[cfg(unix)]
    {
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("link")).unwrap();
        let err = plan_check("cargo test", Some("link"), &ws).unwrap_err();
        assert!(err.contains("inside the workspace"), "{err}");
        // A script reached through a link out of the workspace is refused too.
        std::fs::write(outside.join("evil.py"), "x").unwrap();
        std::os::unix::fs::symlink(outside.join("evil.py"), ws.join("evil.py")).unwrap();
        assert!(plan_check("python3 evil.py", None, &ws).is_err());
    }
}

#[cfg(unix)]
#[test]
fn an_argument_naming_a_link_out_of_the_workspace_is_refused() {
    let (tmp, ws) = workspace("rc-arglink");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("t.py"), "x").unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("out")).unwrap();
    for bad in [
        "pytest out",
        "pytest out/t.py",
        "pytest --rootdir=out",
        "cargo test --manifest-path out/Cargo.toml",
        "mypy out",
    ] {
        let err = plan_check(bad, None, &ws).unwrap_err();
        assert!(err.contains("leads outside the workspace"), "{bad}: {err}");
    }
    // A link that stays inside is fine.
    std::os::unix::fs::symlink(ws.join("sub"), ws.join("inside")).unwrap();
    assert!(plan_check("pytest inside", None, &ws).is_ok());
}

// ---- the environment ----

#[test]
fn only_known_variables_reach_a_check() {
    let vars = |names: &[&str]| -> Vec<(String, String)> {
        names.iter().map(|n| (s(n), s("v"))).collect()
    };
    let removed = [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "DEEPSEEK_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_PROFILE",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "NPM_TOKEN",
        "MY_SERVICE_KEY",
        "my_service_key",
        "DB_PASSWORD",
        "CLIENT_SECRET",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "SSH_AUTH_SOCK",
        "DYLD_INSERT_LIBRARIES",
        "LD_PRELOAD",
        "CARGO_REGISTRIES_X_TOKEN",
        "EMILY_TEST_TMP",
        "DOCKER_HOST",
        // Not secrets by name, but not on the list either.
        "SOME_UNUSUAL_THING",
        "MONKEY",
        "BASH_ENV",
        "NODE_OPTIONS",
        "PYTHONSTARTUP",
        "RUSTC_WRAPPER",
        "GIT_SSH_COMMAND",
    ];
    let kept = [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "USER",
        "SHELL",
        "TERM",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "GOPATH",
        "GOROOT",
        "NVM_DIR",
        "PYENV_ROOT",
        "VIRTUAL_ENV",
    ];
    let out = scrub_env(vars(&[&removed[..], &kept[..]].concat()));
    let names: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
    for r in removed {
        assert!(!names.contains(&r), "{r} must be removed");
    }
    for k in kept {
        assert!(names.contains(&k), "{k} must stay");
    }
}

#[test]
fn the_check_environment_is_offline_private_and_finds_the_tools() {
    let env: BTreeMap<String, String> = check_env(
        vec![
            (s("PATH"), s("/usr/bin")),
            (s("HOME"), s("/Users/me")),
            (s("TMPDIR"), s("/var/folders/real/T/")),
            (s("GITHUB_TOKEN"), s("ghp_x")),
        ],
        Path::new("/private/var/folders/x/emily-check-1"),
    )
    .into_iter()
    .collect();
    assert!(!env.contains_key("GITHUB_TOKEN"));
    assert_eq!(env["CARGO_NET_OFFLINE"], "true");
    assert_eq!(env["GOPROXY"], "off");
    assert_eq!(env["CI"], "true");
    // Temp files and caches go to the run's private folder, not the user's.
    assert_eq!(env["TMPDIR"], "/private/var/folders/x/emily-check-1/");
    assert_eq!(
        env["XDG_CACHE_HOME"],
        "/private/var/folders/x/emily-check-1/cache"
    );
    // The Go build cache is shared between runs, in Emily's own cache folder.
    assert_eq!(
        env["GOCACHE"],
        "/Users/me/Library/Caches/emily/check-go-build"
    );
    assert_eq!(env["NPM_CONFIG_USERCONFIG"], "/dev/null");
    assert_eq!(env["GIT_CONFIG_GLOBAL"], "/dev/null");
    assert_eq!(env["PIP_CONFIG_FILE"], "/dev/null");
    assert!(!env.contains_key("GOFLAGS"));
    let path = &env["PATH"];
    assert!(path.starts_with("/Users/me/.cargo/bin:"), "{path}");
    for dir in [
        "/Users/me/.pyenv/shims",
        "/Users/me/.bun/bin",
        "/Users/me/.local/bin",
        "/usr/local/go/bin",
        "/opt/homebrew/bin",
    ] {
        assert!(path.contains(dir), "{dir} in {path}");
    }
    assert!(path.ends_with(":/usr/bin"), "{path}");
}

// ---- the sandbox profile ----

fn paths() -> SandboxPaths {
    SandboxPaths {
        workspace: PathBuf::from("/Users/me/dev/proj"),
        home: PathBuf::from("/Users/me"),
        private: PathBuf::from("/private/var/folders/ab/cd/T/emily-check-1"),
    }
}

#[test]
fn the_sandbox_profile_starts_from_deny_default() {
    let p = sandbox_profile(&paths());
    assert!(p.starts_with("(version 1)\n(deny default)\n"), "{p}");
    assert!(!p.contains("(allow default)"));
    for rule in [
        "(allow process-exec)",
        "(allow process-fork)",
        "(allow signal (target same-sandbox))",
        "(allow sysctl-read)",
        "(allow file-read-metadata)",
    ] {
        assert!(p.contains(rule), "{rule}");
    }
    // No network, and no rule gives it back.
    assert!(p.contains("(deny network*)"));
    assert!(!p.contains("(allow network"));
    // The channels out of the sandbox are named as denied.
    assert!(p.contains("(deny appleevent-send)"));
    assert!(p.contains("(deny job-creation)"));
    for name in [
        "com.apple.coreservices.launchservicesd",
        "com.apple.lsd.mapdb",
        "com.apple.pasteboard.1",
        "com.apple.SecurityServer",
    ] {
        let denied_at = p.rfind("(deny mach-lookup").unwrap();
        assert!(p[denied_at..].contains(name), "{name} must be refused");
        // And never in the allowed list.
        let allowed = &p[p.find("(allow mach-lookup").unwrap()..denied_at];
        let allowed = &allowed[..allowed.find("\n)\n").unwrap()];
        assert!(!allowed.contains(name), "{name} must not be allowed");
    }
}

// The profile is for macOS: its paths are joined with `/`, which Windows would write as `\`.
#[cfg(unix)]
#[test]
fn the_sandbox_profile_limits_reading_to_the_system_and_the_toolchains() {
    let p = sandbox_profile(&paths());
    // System folders readable; the home folder closed, then opened for what a build needs.
    assert!(p.contains("(subpath \"/usr\")") && p.contains("(subpath \"/System\")"));
    let close = p.find("(deny file-read* (subpath \"/Users/me\"))").unwrap();
    let open = p[close..].find("(allow file-read*").unwrap() + close;
    for allowed in [
        "(subpath \"/Users/me/dev/proj\")",
        "(subpath \"/Users/me/.cargo\")",
        "(subpath \"/Users/me/.rustup\")",
        "(subpath \"/Users/me/go\")",
        "(subpath \"/Users/me/.pyenv\")",
        "(subpath \"/Users/me/.nvm\")",
        "(subpath \"/Users/me/.npm\")",
        "(subpath \"/Users/me/.local/bin\")",
        "(subpath \"/Users/me/Library/Python\")",
        "(subpath \"/Users/me/Library/Developer/Toolchains\")",
        "(subpath \"/Users/me/Library/Caches/emily/check-go-build\")",
        "(subpath \"/private/var/folders/ab/cd/T/emily-check-1\")",
    ] {
        let at = p[open..].find(allowed).map(|i| i + open);
        assert!(at.is_some(), "{allowed} must be readable");
    }
    // Folders above the workspace: only the folder itself and the marker files tools look for.
    // Folders can be looked at by name (metadata) but not listed, the home folder included.
    assert!(!p.contains("(literal \"/Users/me/dev\")"));
    assert!(!p.contains("(literal \"/Users/me\")"));
    assert!(p.contains("(regex #\"^/Users/me/\\.local/lib/python[^/]*(/|$)\")"));
    assert!(p.contains("(literal \"/Users/me/dev/Cargo.toml\")"));
    assert!(p.contains("(literal \"/Users/me/dev/.cargo/config.toml\")"));
    assert!(!p.contains("(subpath \"/Users/me/dev\")"));
    assert!(!p.contains("(subpath \"/Users/me/Documents\")"));
    // Credentials are closed again after the toolchain folders opened.
    let creds = p.rfind("(deny file-read*\n").unwrap();
    assert!(creds > open);
    for secret in [
        ".cargo/credentials",
        ".cargo/credentials.toml",
        ".npmrc",
        ".pypirc",
        ".netrc",
        ".ssh",
        ".aws",
        ".gnupg",
        ".docker",
        ".kube",
        ".config/gh",
        ".claude",
        "Library/Keychains",
        "Library/Messages",
        "Library/Mail",
        "Library/Cookies",
        "Library/Application Support/emily",
    ] {
        assert!(
            p[creds..].contains(&format!("(subpath \"/Users/me/{secret}\")")),
            "{secret} must be unreadable"
        );
    }
}

// The profile is for macOS: its paths are joined with `/`, which Windows would write as `\`.
#[cfg(unix)]
#[test]
fn the_sandbox_profile_limits_writing_and_protects_git() {
    let p = sandbox_profile(&paths());
    let start = p.find("(allow file-write*").unwrap();
    let block = &p[start..start + p[start..].find("\n)\n").unwrap()];
    assert!(block.contains("(subpath \"/Users/me/dev/proj\")"));
    assert!(block.contains("(subpath \"/private/var/folders/ab/cd/T/emily-check-1\")"));
    assert!(block.contains("(literal \"/dev/null\")"));
    // Nothing else: not the home folder, not the user's caches, not the shared temp folder.
    assert_eq!(block.matches("(subpath").count(), 3, "{block}");
    assert!(block.contains("(subpath \"/Users/me/Library/Caches/emily/check-go-build\")"));
    assert!(!block.contains(".cache"));
    // Git data of the workspace and of any repository below it: no writes, no rename.
    let git = &p[p.find("(deny file-write*").unwrap()..];
    assert!(git.contains("(subpath \"/Users/me/dev/proj/.git\")"));
    assert!(git.contains("(regex #\"^/Users/me/dev/proj(/.*)?/\\.git(/|$)\")"));
    assert!(start < p.find("(deny file-write*").unwrap());
}

#[test]
fn quotes_in_paths_cannot_break_the_profile() {
    let mut paths = paths();
    paths.workspace = PathBuf::from("/Users/me/pro\"j) (allow network*) \\");
    let p = sandbox_profile(&paths);
    assert!(
        p.contains("(subpath \"/Users/me/pro\\\"j) (allow network*) \\\\\")"),
        "{p}"
    );
    assert!(!p.contains("\n(allow network"));
    // The regex form is escaped too.
    assert!(p.contains("pro\"j\\) \\(allow network\\*\\)"), "{p}");
}

// ---- reading results ----

fn plan_for(command: &str) -> Plan {
    let (tmp, ws) = workspace("rc-plan");
    let plan = plan_check(command, None, &ws).unwrap();
    drop(tmp);
    plan
}

fn exit(code: i32, output: &str) -> RunOutput {
    RunOutput {
        end: End::Exit(Some(code)),
        output: output.to_owned(),
    }
}

fn headline(command: &str, code: i32, output: &str) -> String {
    build_report(&plan_for(command), &exit(code, output)).headline
}

fn outcome(command: &str, code: i32, output: &str) -> CheckOutcome {
    build_report(&plan_for(command), &exit(code, output)).outcome
}

const CARGO_OK: &str = "running 40 tests\ntest result: ok. 40 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n\nrunning 14 tests\ntest result: ok. 14 passed; 0 failed; 0 ignored\n\nrunning 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored\n";
const CARGO_FAIL: &str = "running 52 tests\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n\ntest result: FAILED. 50 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n\nerror: test failed, to rerun pass `--lib`\n";
const CARGO_COMPILE: &str = "   Compiling x v0.1.0\nerror[E0425]: cannot find value `y` in this scope\n --> src/lib.rs:3:5\n\nerror: could not compile `x` (lib) due to 1 previous error\n";

#[test]
fn cargo_results() {
    assert_eq!(
        headline("cargo test", 0, CARGO_OK),
        "cargo test: passed (54 tests)"
    );
    assert_eq!(
        headline("cargo test", 101, CARGO_FAIL),
        "cargo test: failed (2 of 52 tests failed)"
    );
    assert_eq!(
        headline("cargo test", 101, CARGO_COMPILE),
        "cargo test: failed to compile"
    );
    assert_eq!(
        headline("cargo build", 101, CARGO_COMPILE),
        "cargo build: failed to compile"
    );
    assert_eq!(
        headline("cargo check", 0, "Finished dev\n"),
        "cargo check: passed"
    );
    assert_eq!(headline("cargo build", 0, ""), "cargo build: passed");
    assert_eq!(
        headline(
            "cargo clippy",
            101,
            "warning: x\nerror: could not compile `x`\n"
        ),
        "cargo clippy: failed to compile"
    );
    assert_eq!(
        headline("cargo clippy", 101, "error: this could be better\n"),
        "cargo clippy: failed (clippy reported problems)"
    );
    assert_eq!(
        headline("cargo fmt --check", 1, "Diff in src/a.rs:1:\n"),
        "cargo fmt --check: failed (formatting differs)"
    );
    assert_eq!(
        headline(
            "cargo test",
            0,
            "test result: ok. 1 passed; 0 failed; 0 ignored\n"
        ),
        "cargo test: passed (1 test)"
    );
    assert_eq!(
        headline("cargo test", 2, "no summary here"),
        "cargo test: failed (exit code 2)"
    );
}

#[test]
fn a_test_run_with_no_tests_is_never_passed() {
    // Exit 0, nothing (or zero tests) parsed.
    for (command, label, out) in [
        ("cargo test", "cargo test", "no summary here"),
        (
            "cargo test",
            "cargo test",
            "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored\n",
        ),
        ("pytest", "pytest", "no summary"),
        ("pytest", "pytest", "=== no tests ran in 0.01s ===\n"),
        (
            "python3 -m unittest",
            "python3 -m unittest",
            "Ran 0 tests in 0.000s\n\nOK\n",
        ),
        ("npm test", "npm test", "> x@1 test\n> echo ok\nok\n"),
        ("npm test", "npm test", "Tests:       0 passed, 0 total\n"),
        (
            "go test ./...",
            "go test",
            "?   \texample.com/c\t[no test files]\n",
        ),
        (
            "go test ./...",
            "go test",
            "ok  \texample.com/a\t0.1s [no tests to run]\n",
        ),
        ("bun test", "bun test", "nothing\n"),
    ] {
        assert_eq!(
            headline(command, 0, out),
            format!("{label}: ran, no tests were run"),
            "{command}: {out}"
        );
        assert_eq!(outcome(command, 0, out), CheckOutcome::NoTests, "{command}");
    }
    // pytest says exit 5 when it finds nothing.
    assert_eq!(
        headline("pytest", 5, "collected 0 items\n"),
        "pytest: not run (no tests found)"
    );
    assert_eq!(outcome("pytest", 5, ""), CheckOutcome::NoTests);
}

#[test]
fn pytest_results() {
    assert_eq!(
        headline(
            "pytest",
            0,
            "....\n===== 52 passed, 1 skipped in 1.23s =====\n"
        ),
        "pytest: passed (52 tests)"
    );
    assert_eq!(
        headline(
            "pytest -q",
            1,
            "FAILED t.py::a\n=== 2 failed, 52 passed in 1.5s ===\n"
        ),
        "pytest: failed (2 of 54 tests failed)"
    );
    assert_eq!(
        headline("pytest", 1, "52 passed, 1 error in 1.5s\n"),
        "pytest: failed (1 error)"
    );
    assert_eq!(
        headline("pytest", 2, "=== 1 failed, 3 errors in 0.5s ===\n"),
        "pytest: failed (1 of 1 test failed, 3 errors)"
    );
}

#[test]
fn unittest_results() {
    let ok = "....\n----------------------------------------------------------------------\nRan 4 tests in 0.001s\n\nOK\n";
    assert_eq!(
        headline("python3 -m unittest", 0, ok),
        "python3 -m unittest: passed (4 tests)"
    );
    let bad = "F.E.\n======================================================================\nFAIL: test_a (t.T)\nTraceback\nAssertionError\n\n----------------------------------------------------------------------\nRan 4 tests in 0.002s\n\nFAILED (failures=1, errors=1)\n";
    assert_eq!(
        headline("python3 -m unittest", 1, bad),
        "python3 -m unittest: failed (1 of 3 tests failed, 1 error)"
    );
    assert_eq!(
        parse_unittest(bad),
        Some(Counts {
            passed: 2,
            failed: 1,
            errors: 1
        })
    );
}

#[test]
fn javascript_results() {
    let jest = "Test Suites: 1 failed, 2 passed, 3 total\nTests:       1 failed, 5 passed, 6 total\nTime: 1s\n";
    assert_eq!(
        headline("npm test", 1, jest),
        "npm test: failed (1 of 6 tests failed)"
    );
    assert_eq!(
        headline("npm test", 0, "Tests:       6 passed, 6 total\n"),
        "npm test: passed (6 tests)"
    );
    let vitest = " Test Files  1 failed | 1 passed (2)\n      Tests  2 failed | 52 passed (54)\n";
    assert_eq!(
        headline("npx vitest run", 1, vitest),
        "npx vitest: failed (2 of 54 tests failed)"
    );
    assert_eq!(
        headline("yarn test", 0, "      Tests  54 passed (54)\n"),
        "yarn test: passed (54 tests)"
    );
    assert_eq!(
        headline("npm test", 1, "  5 passing (1s)\n  1 failing\n"),
        "npm test: failed (1 of 6 tests failed)"
    );
    assert_eq!(
        headline("node --test", 0, "# tests 7\n# pass 7\n# fail 0\n"),
        "node --test: passed (7 tests)"
    );
    assert_eq!(
        headline(
            "bun test",
            0,
            "bun test v1\n\n 5 pass\n 0 fail\nRan 5 tests across 1 file.\n"
        ),
        "bun test: passed (5 tests)"
    );
    assert_eq!(
        headline("bun test", 1, " 4 pass\n 1 fail\n"),
        "bun test: failed (1 of 5 tests failed)"
    );
    assert_eq!(
        headline("npm run build", 0, "built in 2s\n"),
        "npm run build: passed"
    );
    assert_eq!(
        headline("npm run build", 1, "oops\n"),
        "npm run build: failed (exit code 1)"
    );
}

#[test]
fn go_results() {
    let ok = "ok  \texample.com/a\t0.1s\nok  \texample.com/b\t0.2s\n?   \texample.com/c\t[no test files]\n";
    assert_eq!(
        headline("go test ./...", 0, ok),
        "go test: passed (2 packages)"
    );
    let fail = "--- FAIL: TestA (0.00s)\n    a_test.go:5: boom\n--- FAIL: TestB (0.00s)\nFAIL\nFAIL\texample.com/a\t0.1s\n";
    assert_eq!(
        headline("go test ./...", 1, fail),
        "go test: failed (2 tests failed)"
    );
    assert_eq!(
        headline(
            "go test ./...",
            1,
            "# example.com/a\nx.go:1:1: syntax error\nFAIL\texample.com/a [build failed]\n"
        ),
        "go test: failed to compile"
    );
    assert_eq!(headline("go build ./...", 0, ""), "go build: passed");
}

#[test]
fn running_a_program_proves_nothing_about_it() {
    assert_eq!(
        headline("python3 main.py", 0, "hello\n"),
        "python3 main.py: ran (exit 0)"
    );
    assert_eq!(outcome("python3 main.py", 0, ""), CheckOutcome::Ran);
    assert_eq!(
        headline("python3 main.py", 1, "Traceback\n"),
        "python3 main.py: ran (exit 1)"
    );
    assert_eq!(
        outcome("python3 main.py", 1, "Traceback\n"),
        CheckOutcome::Failed
    );
    assert_eq!(headline("go run .", 0, "x\n"), "go run: ran (exit 0)");
    assert_eq!(headline("cargo run", 0, "x\n"), "cargo run: ran (exit 0)");
    assert_eq!(
        headline("cargo run", 101, CARGO_COMPILE),
        "cargo run: failed to compile"
    );
    // A formatter is not a check.
    assert_eq!(headline("cargo fmt", 0, ""), "cargo fmt: done");
    assert_eq!(outcome("cargo fmt", 0, ""), CheckOutcome::Ran);
    assert_eq!(
        headline("cargo fmt", 1, "error: x\n"),
        "cargo fmt: failed (exit code 1)"
    );
    // `make test` may run anything: only a recognised summary says more than the exit status.
    assert_eq!(
        headline("make test", 0, ""),
        "make test: exit 0, no test results recognised"
    );
    assert_eq!(outcome("make test", 0, ""), CheckOutcome::Ran);
    assert_eq!(
        headline("make test", 0, "test result: ok. 4 passed; 0 failed;\n"),
        "make test: passed (4 tests)"
    );
    assert_eq!(
        headline("make test", 0, "=== 5 passed in 0.1s ===\n"),
        "make test: passed (5 tests)"
    );
    assert_eq!(headline("make build", 0, ""), "make build: passed");
    let signal = RunOutput {
        end: End::Exit(None),
        output: String::new(),
    };
    assert_eq!(
        build_report(&plan_for("make test"), &signal).headline,
        "make test: failed (stopped by a signal)"
    );
}

#[test]
fn a_timeout_is_not_a_pass_or_a_fail_count() {
    let run = RunOutput {
        end: End::TimedOut,
        output: "test result: ok. 3 passed; 0 failed;\n".into(),
    };
    let mut plan = plan_for("cargo test");
    let report = build_report(&plan, &run);
    assert_eq!(report.headline, "cargo test: timed out after 180 s");
    assert_eq!(report.outcome, CheckOutcome::TimedOut);
    plan.timeout = Duration::from_secs(600);
    assert_eq!(
        build_report(&plan, &run).headline,
        "cargo test: timed out after 600 s"
    );
}

#[test]
fn missing_dependencies_are_said_plainly() {
    let out = "error: failed to get `serde` as a dependency of package `x v0.1.0`\n\nCaused by:\n  attempting to make an HTTP request, but --offline was specified\n";
    let report = build_report(&plan_for("cargo build"), &exit(101, out));
    assert_eq!(
        report.headline,
        "cargo build: failed (dependencies need downloading)"
    );
    assert!(
        report
            .text
            .contains("Dependencies need downloading; ask the user to allow a fetch"),
        "{}",
        report.text
    );
    for other in [
        "go: example.com/x@v1: module lookup disabled by GOPROXY=off\n",
        "npm ERR! code ENOTFOUND\n",
        "curl: Could not resolve host: x\n",
        "Could not transfer artifact org:x:pom:1 from/to central\n",
    ] {
        assert!(needs_fetch(other), "{other}");
    }
    assert!(!needs_fetch("assertion failed: left == right\n"));
    // Tests that ran and failed are reported as test failures, even with a network word around.
    let mixed = "dial tcp 1.2.3.4:80: refused\ntest result: FAILED. 3 passed; 1 failed;\n";
    assert_eq!(
        headline("cargo test", 101, mixed),
        "cargo test: failed (1 of 4 tests failed)"
    );
}

#[test]
fn a_block_by_the_sandbox_is_not_a_code_failure() {
    for out in [
        "thread 'main' panicked: Os { code: 1, kind: PermissionDenied, message: \"Operation not permitted\" }\n",
        "PermissionError: [Errno 1] Operation not permitted: '/Users/me/x'\n",
        "error: failed to bind: Operation not permitted (os error 1)\n",
    ] {
        let report = build_report(&plan_for("cargo test"), &exit(101, out));
        assert_eq!(report.outcome, CheckOutcome::Blocked, "{out}");
        assert_eq!(
            report.headline,
            "cargo test: blocked by the sandbox (not shown to be a code failure)"
        );
        assert!(
            report.text.contains("sandbox stopped something"),
            "{}",
            report.text
        );
    }
    // A plain permission error is the code's own.
    assert_eq!(
        headline(
            "python3 main.py",
            1,
            "PermissionError: [Errno 13] Permission denied\n"
        ),
        "python3 main.py: ran (exit 1)"
    );
    assert!(CheckOutcome::Blocked.is_problem());
}

#[test]
fn ansi_colours_do_not_hide_the_summary() {
    let out = "\u{1b}[32mtest result: ok. 3 passed; 0 failed;\u{1b}[0m\n";
    assert_eq!(
        headline("cargo test", 0, out),
        "cargo test: passed (3 tests)"
    );
}

#[test]
fn long_output_keeps_the_tail_and_the_first_errors() {
    let mut out =
        String::from("start\nerror[E0308]: mismatched types\nthread 'main' panicked at x.rs\n");
    out.push_str(&"noise line of build output\n".repeat(400));
    out.push_str("the very end\n");
    let shaped = shape_output(&out);
    assert!(
        shaped.starts_with(
            "[first error lines]\nerror[E0308]: mismatched types\nthread 'main' panicked"
        ),
        "{shaped}"
    );
    assert!(shaped.ends_with("the very end"));
    assert!(shaped.chars().count() < OUTPUT_TAIL_CHARS + 1200);
    let many = format!(
        "{}{}",
        "error: something failed here\n".repeat(200),
        "x".repeat(OUTPUT_TAIL_CHARS + 1000)
    );
    let shaped = shape_output(&many);
    let head = shaped.split("[output cut").next().unwrap();
    assert!(head.chars().count() <= 1030, "{}", head.chars().count());
    assert_eq!(shape_output("hello\n"), "hello");
    let tail_only = format!("{}error: in the tail\n", "x\n".repeat(OUTPUT_TAIL_CHARS));
    assert!(shape_output(&tail_only).starts_with("[output cut"));
    let wide = "\u{e9}".repeat(OUTPUT_TAIL_CHARS + 2000);
    assert_eq!(
        shape_output(&wide)
            .chars()
            .filter(|c| *c == '\u{e9}')
            .count(),
        OUTPUT_TAIL_CHARS
    );
}

#[test]
fn a_failing_run_shows_what_failed_even_when_the_output_is_long() {
    // cargo: the failures section, from the middle of a long log.
    let mut log = String::from("running 3 tests\n");
    log.push_str(&"test noise ... ok\n".repeat(300));
    log.push_str("\nfailures:\n\n---- tests::parse stdout ----\nthread 'tests::parse' panicked at src/lib.rs:9:\nassertion `left == right` failed\n  left: 1\n right: 2\n\nfailures:\n    tests::parse\n\ntest result: FAILED. 2 passed; 1 failed;\n");
    log.push_str(&"trailing noise line\n".repeat(400));
    let report = build_report(&plan_for("cargo test"), &exit(101, &log));
    assert!(report.cut);
    assert!(report.text.contains("[failures]"), "{}", report.text);
    assert!(report.text.contains("assertion `left == right` failed"));
    assert!(
        report.text.chars().count() < 7800,
        "{}",
        report.text.chars().count()
    );
    // pytest: the FAILURES section.
    let mut py = String::from("collected 5 items\n");
    py.push_str(&"..... noise\n".repeat(500));
    py.push_str("=================================== FAILURES ===================================\n_____ test_a _____\n\n    def test_a():\n>       assert 1 == 2\nE       assert 1 == 2\n\nt.py:3: AssertionError\n=========================== short test summary info ============================\nFAILED t.py::test_a\n");
    py.push_str(&"padding line\n".repeat(600));
    py.push_str("=== 1 failed, 4 passed in 0.5s ===\n");
    let report = build_report(&plan_for("pytest"), &exit(1, &py));
    assert!(
        report.text.contains("[failures]") && report.text.contains("assert 1 == 2"),
        "{}",
        report.text
    );
    // go and jest.
    let go = format!(
        "--- FAIL: TestA (0.00s)\n    a_test.go:5: boom\n{}FAIL\n",
        "ok noise\n".repeat(900)
    );
    assert!(
        failure_section(Parser::GoTest, &go)
            .unwrap()
            .contains("a_test.go:5: boom")
    );
    let jest = format!(
        "\u{25cf} suite > case\n\n  expect(received).toBe(expected)\n\n{}",
        "log line\n".repeat(10)
    );
    assert!(
        failure_section(Parser::Js, &jest)
            .unwrap()
            .contains("expect(received)")
    );
    // Nothing found: no section.
    assert!(failure_section(Parser::Plain, "x").is_none());
}

#[test]
fn the_report_starts_with_the_headline() {
    let report = build_report(&plan_for("cargo test"), &exit(0, CARGO_OK));
    assert!(
        report
            .text
            .starts_with("cargo test: passed (54 tests)\n[output]\n"),
        "{}",
        report.text
    );
    assert_eq!(report.outcome, CheckOutcome::Passed);
    assert_eq!(report.tests, 54);
    assert!(!report.cut);
    let silent = build_report(&plan_for("make test"), &exit(0, ""));
    assert!(silent.text.ends_with("(no output)"), "{}", silent.text);
}

// ---- the log and the last line ----

fn report(headline: &str, outcome: CheckOutcome, kind: CheckKind) -> CheckReport {
    CheckReport {
        headline: headline.to_owned(),
        text: headline.to_owned(),
        outcome,
        kind,
        tests: u64::from(outcome == CheckOutcome::Passed),
        full_log: format!("full log of {headline}"),
        cut: false,
        scoped: false,
    }
}

fn passed(h: &str) -> CheckReport {
    CheckReport {
        tests: 3,
        ..report(h, CheckOutcome::Passed, CheckKind::Test)
    }
}

#[test]
fn code_is_what_the_last_line_is_about() {
    for code in [
        "main.rs",
        "src/app.py",
        "x/y.TS",
        "page.html",
        "style.css",
        "q.sql",
        "nb.ipynb",
        "ci.yml",
        "conf.yaml",
        "Dockerfile",
        "CMakeLists.txt",
        "requirements.txt",
        "Cargo.toml",
        "package.json",
        "build.sh",
        "a.go",
    ] {
        assert!(is_code_path(code), "{code}");
    }
    for other in [
        "notes.md",
        "report.pdf",
        "data.csv",
        "image.png",
        "README",
        "x.docx",
    ] {
        assert!(!is_code_path(other), "{other}");
    }
}

#[test]
fn a_check_only_covers_what_was_written_before_it() {
    let log = CheckLog::default();
    assert_eq!(log.state(), CheckState::NoCode);
    log.note_write("notes.md");
    assert_eq!(log.state(), CheckState::NoCode);
    assert_eq!(log.state().line(), None);
    log.note_write("main.py");
    assert_eq!(log.state(), CheckState::NotRun);
    assert_eq!(log.state().line().as_deref(), Some("Checks: not run"));
    log.note_check(
        "pytest @ ",
        &report(
            "pytest: failed (1 of 2 tests failed)",
            CheckOutcome::Failed,
            CheckKind::Test,
        ),
    );
    assert_eq!(
        log.state().line().as_deref(),
        Some("Checks: pytest: failed (1 of 2 tests failed)")
    );
    assert!(!log.state().verified() && log.state().problem());
    log.note_check("pytest @ ", &passed("pytest: passed (2 tests)"));
    assert!(log.state().verified() && !log.state().problem());
    // Any later write, even of a document, leaves the check stale.
    log.note_write("README.md");
    assert!(!log.state().verified());
    assert_eq!(
        log.state().line().as_deref(),
        Some("Checks: not run on the final version (earlier: pytest: passed (2 tests))")
    );
}

#[test]
fn the_latest_result_of_each_check_counts_and_every_one_is_listed() {
    let log = CheckLog::default();
    log.note_write("lib.rs");
    log.note_check("cargo test @ ", &passed("cargo test: passed (3 tests)"));
    log.note_check(
        "cargo clippy @ ",
        &report(
            "cargo clippy: failed (clippy reported problems)",
            CheckOutcome::Failed,
            CheckKind::Build,
        ),
    );
    // One passing check does not hide a failing one.
    let state = log.state();
    assert!(!state.verified() && state.problem());
    assert_eq!(
        state.line().as_deref(),
        Some(
            "Checks: cargo test: passed (3 tests); cargo clippy: failed (clippy reported problems)"
        )
    );
    // The same check run again replaces its old result.
    log.note_check(
        "cargo clippy @ ",
        &report(
            "cargo clippy: passed",
            CheckOutcome::Passed,
            CheckKind::Build,
        ),
    );
    let state = log.state();
    assert!(state.verified());
    assert_eq!(
        state.line().as_deref(),
        Some("Checks: cargo test: passed (3 tests); cargo clippy: passed")
    );
    // The same command in another folder is another check.
    log.note_check(
        "cargo test @ sub",
        &report(
            "cargo test: failed (1 of 2 tests failed)",
            CheckOutcome::Failed,
            CheckKind::Test,
        ),
    );
    assert!(log.state().problem());
    // A check that passed before the last write is not listed as current.
    log.note_write("sub/x.rs");
    log.note_check("cargo test @ ", &passed("cargo test: passed (3 tests)"));
    assert_eq!(
        log.state().line().as_deref(),
        Some("Checks: cargo test: passed (3 tests)")
    );
}

#[test]
fn only_a_real_pass_verifies_the_code() {
    for (outcome, kind, verified, problem) in [
        (CheckOutcome::Passed, CheckKind::Test, true, false),
        // A build says the code compiles, not that it works: the model's words stay out.
        (CheckOutcome::Passed, CheckKind::Build, false, false),
        (CheckOutcome::NoTests, CheckKind::Test, false, false),
        (CheckOutcome::Ran, CheckKind::Run, false, false),
        (CheckOutcome::Failed, CheckKind::Run, false, true),
        (CheckOutcome::TimedOut, CheckKind::Test, false, true),
        (CheckOutcome::Blocked, CheckKind::Test, false, true),
    ] {
        let log = CheckLog::default();
        log.note_write("a.rs");
        log.note_check("x @ ", &report("x: y", outcome, kind));
        let state = log.state();
        assert_eq!(
            (state.verified(), state.problem()),
            (verified, problem),
            "{outcome:?}"
        );
    }
}

#[test]
fn a_formatter_is_a_write_and_not_a_check() {
    let log = CheckLog::default();
    log.note_write("a.rs");
    log.note_check("cargo test @ ", &passed("cargo test: passed (1 test)"));
    assert!(log.state().verified());
    // `cargo fmt` rewrote files after the test run.
    log.note_code_write();
    log.note_check(
        "cargo fmt @ ",
        &report("cargo fmt: done", CheckOutcome::Ran, CheckKind::Fix),
    );
    assert!(!log.state().verified());
    assert_eq!(
        log.state().line().as_deref(),
        Some("Checks: not run on the final version (earlier: cargo test: passed (1 test))")
    );
    // Formatting alone writes code too.
    let log = CheckLog::default();
    log.note_check(
        "cargo fmt @ ",
        &report("cargo fmt: done", CheckOutcome::Ran, CheckKind::Fix),
    );
    log.note_code_write();
    assert_eq!(log.state(), CheckState::NotRun);
}

#[test]
fn check_outputs_are_kept_for_reading() {
    let log = CheckLog::default();
    let n1 = log.note_check("a @ ", &passed("a: passed"));
    let n2 = log.note_check("b @ ", &passed("b: passed"));
    assert_eq!(log.log(None).unwrap().0, n2);
    assert_eq!(log.log(Some(n1)).unwrap().2, "full log of a: passed");
    assert!(log.log(Some(999)).is_none());
    for i in 0..10 {
        log.note_check("c @ ", &passed(&format!("c: {i}")));
    }
    assert!(log.log(Some(n1)).is_none(), "old logs are dropped");
}

#[test]
fn the_models_checks_statements_are_removed_in_any_form() {
    for said in [
        "I wrote it.\nChecks: all good",
        "I wrote it.\nchecks: all good",
        "I wrote it.\n**Checks:** all good",
        "I wrote it.\n- Checks: all good",
        "I wrote it.\n* **Check:** passed",
        "I wrote it.\n> CHECKS : fine",
        "I wrote it.\n## Checks: x",
        "I wrote it. Checks: all good",
    ] {
        assert_eq!(strip_checks_lines(said), "I wrote it.", "{said:?}");
    }
    // Words that merely contain the name stay.
    assert_eq!(
        strip_checks_lines("I added input checks: they reject empty text."),
        "I added input checks: they reject empty text."
    );
}

#[test]
fn the_summary_is_sealed_by_code() {
    let files = "I created calc.py in your workspace folder.";
    // No code: the model's words stay.
    let none = CheckLog::default();
    assert_eq!(
        seal_summary("I wrote the report.\nChecks: all good", &none.state(), "x"),
        Sealed {
            summary: "I wrote the report.".into(),
            detail: None
        }
    );
    // Code, never checked: code's words, the model's go to the notification.
    let log = CheckLog::default();
    log.note_write("calc.py");
    let sealed = seal_summary(
        "It works and all tests pass. Checks: 99 passed",
        &log.state(),
        files,
    );
    assert_eq!(sealed.summary, format!("{files}\nChecks: not run"));
    assert_eq!(
        sealed.detail.as_deref(),
        Some("It works and all tests pass.")
    );
    // Only ran: not verified either.
    log.note_check(
        "python3 calc.py @ ",
        &report(
            "python3 calc.py: ran (exit 0)",
            CheckOutcome::Ran,
            CheckKind::Run,
        ),
    );
    let sealed = seal_summary("Runs fine.", &log.state(), files);
    assert_eq!(
        sealed.summary,
        format!("{files}\nChecks: python3 calc.py: ran (exit 0)")
    );
    assert!(sealed.detail.is_some());
    // A failing check: same, the failure stands.
    log.note_check(
        "pytest @ ",
        &report(
            "pytest: failed (1 of 2 tests failed)",
            CheckOutcome::Failed,
            CheckKind::Test,
        ),
    );
    let sealed = seal_summary("All tests pass.", &log.state(), files);
    assert!(
        sealed
            .summary
            .ends_with("pytest: failed (1 of 2 tests failed)"),
        "{sealed:?}"
    );
    assert!(!sealed.summary.contains("All tests pass"));
    // Verified: the model's words stay, minus claims, so the line is the only statement.
    let log = CheckLog::default();
    log.note_write("calc.py");
    log.note_check("pytest @ ", &passed("pytest: passed (3 tests)"));
    let sealed = seal_summary(
        "I wrote calc.py with three tests. All tests pass. It handles fractions.",
        &log.state(),
        files,
    );
    assert_eq!(
        sealed.summary,
        "I wrote calc.py with three tests. It handles fractions.\nChecks: pytest: passed (3 tests)"
    );
    assert_eq!(sealed.detail, None);
    // Only claims were said: the code's own words fill in.
    let sealed = seal_summary("All tests pass.", &log.state(), files);
    assert_eq!(
        sealed.summary,
        format!("{files}\nChecks: pytest: passed (3 tests)")
    );
    // Same text from code: no detail.
    let log = CheckLog::default();
    log.note_write("a.py");
    assert_eq!(seal_summary(files, &log.state(), files).detail, None);
}

#[test]
fn claims_are_stripped_sentence_by_sentence() {
    for (said, kept) in [
        (
            "I wrote calc.py. All tests pass. It handles fractions.",
            "I wrote calc.py. It handles fractions.",
        ),
        ("I wrote calc.py and the tests pass!", ""),
        (
            "It builds successfully. I wrote calc.py.",
            "I wrote calc.py.",
        ),
        (
            "Everything works. The file is calc.py.",
            "The file is calc.py.",
        ),
        ("It works. I fixed a.py.", "I fixed a.py."),
        ("The code compiles without errors.", ""),
        ("The program runs correctly.", ""),
        (
            "I could not run the tests, so I cannot say they pass.",
            "I could not run the tests, so I cannot say they pass.",
        ),
        ("The tests did not pass.", "The tests did not pass."),
        (
            "I wrote test_calc.py with five tests.",
            "I wrote test_calc.py with five tests.",
        ),
    ] {
        assert_eq!(strip_claims(said), kept, "{said}");
    }
}

#[test]
fn the_checks_line_is_split_off_the_end() {
    assert_eq!(
        split_checks_line("I wrote it.\nChecks: cargo test: passed (3 tests)"),
        ("I wrote it.", Some("Checks: cargo test: passed (3 tests)"))
    );
    assert_eq!(
        split_checks_line("Checks: not run"),
        ("", Some("Checks: not run"))
    );
    assert_eq!(split_checks_line("I wrote it.\n"), ("I wrote it.", None));
    assert_eq!(
        split_checks_line("Checks: x\nand then more"),
        ("Checks: x\nand then more", None)
    );
}

// ---- the tool ----

#[tokio::test]
async fn the_tool_runs_a_plan_and_tells_the_log() {
    let (_tmp, ws) = workspace("rc-tool");
    let runner = FakeRunner::exit(0, CARGO_OK);
    let log = CheckLog::default();
    log.note_write("lib.rs");
    let tool = RunCheck::new(runner.clone(), log.clone());
    let out = tool
        .call(
            json!({"command": "cargo test", "cwd": "sub", "timeout_secs": 400, "stdin": "abc"}),
            &test_ctx(&ws),
        )
        .await
        .unwrap();
    assert!(out.starts_with("cargo test: passed (54 tests)\n"), "{out}");
    assert!(log.state().verified());
    {
        let plans = runner.plans.lock().unwrap();
        assert_eq!(plans.len(), 1);
        assert!(plans[0].cwd.ends_with("sub"));
        assert_eq!(plans[0].timeout, Duration::from_secs(400));
        assert_eq!(plans[0].stdin.as_deref(), Some(&b"abc"[..]));
    }
    // The time limit is clamped, and the input has a size limit.
    tool.call(
        json!({"command": "cargo test", "timeout_secs": 99999}),
        &test_ctx(&ws),
    )
    .await
    .unwrap();
    assert_eq!(
        runner.plans.lock().unwrap()[1].timeout,
        Duration::from_secs(MAX_TIMEOUT_SECS)
    );
    let big = "x".repeat(MAX_STDIN_BYTES + 1);
    assert!(
        tool.call(
            json!({"command": "python3 main.py", "stdin": big}),
            &test_ctx(&ws)
        )
        .await
        .is_err()
    );

    // A failing check is a result, not an error, and counts as run.
    let runner = FakeRunner::exit(101, CARGO_FAIL);
    let log = CheckLog::default();
    log.note_write("lib.rs");
    let tool = RunCheck::new(runner, log.clone());
    let out = tool
        .call(json!({"command": "cargo test"}), &test_ctx(&ws))
        .await
        .unwrap();
    assert!(
        out.starts_with("cargo test: failed (2 of 52 tests failed)\n"),
        "{out}"
    );
    assert!(log.state().problem());
}

#[tokio::test]
async fn running_tests_that_ran_nothing_does_not_verify() {
    let (_tmp, ws) = workspace("rc-notests");
    let log = CheckLog::default();
    log.note_write("lib.rs");
    let tool = RunCheck::new(
        FakeRunner::exit(0, "running 0 tests\ntest result: ok. 0 passed; 0 failed;\n"),
        log.clone(),
    );
    let out = tool
        .call(json!({"command": "cargo test"}), &test_ctx(&ws))
        .await
        .unwrap();
    assert!(
        out.starts_with("cargo test: ran, no tests were run\n"),
        "{out}"
    );
    assert!(!log.state().verified());
}

#[tokio::test]
async fn a_formatter_counts_as_a_write_and_long_output_can_be_read_back() {
    let (_tmp, ws) = workspace("rc-fix");
    let log = CheckLog::default();
    log.note_write("lib.rs");
    log.note_check("cargo test @ ", &passed("cargo test: passed (1 test)"));
    let tool = RunCheck::new(FakeRunner::exit(0, ""), log.clone());
    tool.call(json!({"command": "cargo fmt"}), &test_ctx(&ws))
        .await
        .unwrap();
    assert!(
        matches!(log.state(), CheckState::Stale(_)),
        "{:?}",
        log.state()
    );
    // Long output: the result points at check_log.
    let long = format!("{}\nend\n", "line\n".repeat(OUTPUT_TAIL_CHARS));
    let tool = RunCheck::new(FakeRunner::exit(0, &long), log.clone());
    let out = tool
        .call(json!({"command": "go build ./..."}), &test_ctx(&ws))
        .await
        .unwrap();
    assert!(out.contains("check_log with n="), "{out}");
}

#[tokio::test]
async fn a_refused_or_impossible_check_is_an_error_and_never_counts_as_run() {
    let (_tmp, ws) = workspace("rc-refused");
    let log = CheckLog::default();
    log.note_write("lib.rs");
    let runner = FakeRunner::exit(0, "");
    let tool = RunCheck::new(runner.clone(), log.clone());
    let ctx = test_ctx(&ws);
    for bad in [
        json!({"command": "rm -rf ."}),
        json!({"command": "cargo test; id"}),
        json!({"command": "cargo test", "cwd": ".."}),
        json!({"command": "cargo test --no-run"}),
        json!({}),
    ] {
        assert!(tool.call(bad.clone(), &ctx).await.is_err(), "{bad}");
    }
    assert!(runner.plans.lock().unwrap().is_empty(), "nothing was run");
    let tool = RunCheck::new(FakeRunner::refusing("no sandbox"), log.clone());
    let err = tool
        .call(json!({"command": "cargo test"}), &ctx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no sandbox"));
    assert_eq!(log.state(), CheckState::NotRun);
}

#[test]
fn the_tool_is_not_sensitive_and_asks_for_a_command() {
    let tool = RunCheck::new(FakeRunner::exit(0, ""), CheckLog::default());
    let spec = tool.spec();
    assert_eq!(spec.name, "run_check");
    assert_eq!(spec.input_schema["required"], json!(["command"]));
    assert!(spec.description.contains("no internet"));
    assert!(tool.timeout() > Duration::from_secs(MAX_TIMEOUT_SECS));
    assert!(!tool.sensitive());
}

#[test]
fn the_project_check_is_picked_from_the_files() {
    let tmp = TempDir::new("rc-detect");
    let d = |name: &str| {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    assert_eq!(detect_check_command(&d("empty")), None);
    let rust = d("rust");
    std::fs::write(rust.join("Cargo.toml"), "").unwrap();
    assert_eq!(detect_check_command(&rust), Some("cargo test"));
    let node = d("node");
    std::fs::write(node.join("package.json"), r#"{"scripts":{"test":"jest"}}"#).unwrap();
    assert_eq!(detect_check_command(&node), Some("npm test"));
    let placeholder = d("node-none");
    std::fs::write(
        placeholder.join("package.json"),
        r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
    )
    .unwrap();
    assert_eq!(detect_check_command(&placeholder), None);
    let noscript = d("node-build");
    std::fs::write(
        noscript.join("package.json"),
        r#"{"scripts":{"build":"tsc"}}"#,
    )
    .unwrap();
    assert_eq!(detect_check_command(&noscript), None);
    let go = d("go");
    std::fs::write(go.join("go.mod"), "module x\n").unwrap();
    assert_eq!(detect_check_command(&go), Some("go test ./..."));
    let py = d("py");
    std::fs::write(py.join("pyproject.toml"), "").unwrap();
    assert_eq!(detect_check_command(&py), Some("pytest"));
    let ini = d("ini");
    std::fs::write(ini.join("pytest.ini"), "").unwrap();
    assert_eq!(detect_check_command(&ini), Some("pytest"));
    let (_t, ws) = workspace("rc-detect-ws");
    for c in ["cargo test", "npm test", "go test ./...", "pytest"] {
        assert!(plan_check(c, None, &ws).is_ok(), "{c}");
    }
}

// ---- running processes ----

#[cfg(unix)]
fn sh(script: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c").arg(script);
    cmd
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
async fn read_pid(path: &Path) -> i32 {
    for _ in 0..150 {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the helper never started");
}

#[cfg(unix)]
async fn dies(pid: i32) -> bool {
    for _ in 0..150 {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[cfg(unix)]
#[tokio::test]
async fn output_exit_status_and_input_are_handled() {
    let run = run_process(
        sh("echo out; echo err >&2; exit 3"),
        Duration::from_secs(10),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(run.end, End::Exit(Some(3)));
    assert!(
        run.output.contains("out") && run.output.contains("err"),
        "{}",
        run.output
    );
    // Long output keeps its start and its end.
    let run = run_process(
        sh("echo first-line; i=0; while [ $i -lt 40000 ]; do echo 'padding padding padding padding padding'; i=$((i+1)); done; echo last-line"),
        Duration::from_secs(60),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(run.output.starts_with("first-line"));
    assert!(run.output.trim_end().ends_with("last-line"));
    assert!(run.output.len() < 1_500_000);
    // Input reaches the program and then ends.
    let run = run_process_with(
        sh("read a; read b; echo \"got $a and $b\"; cat"),
        Duration::from_secs(10),
        &CancellationToken::new(),
        Some(b"one\ntwo\nrest of it\n".to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(run.end, End::Exit(Some(0)));
    assert!(run.output.contains("got one and two"), "{}", run.output);
    assert!(run.output.contains("rest of it"), "{}", run.output);
}

#[cfg(unix)]
#[tokio::test]
async fn the_timeout_kills_the_whole_process_group() {
    let tmp = TempDir::new("rc-timeout");
    let pidfile = tmp.path().join("pid");
    let started = std::time::Instant::now();
    let run = run_process(
        sh(&format!(
            "sleep 60 & echo $! > '{}'; wait",
            pidfile.display()
        )),
        Duration::from_millis(600),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(run.end, End::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(20));
    let pid = read_pid(&pidfile).await;
    assert!(dies(pid).await, "the grandchild {pid} survived the timeout");
    let mut cmd = tokio::process::Command::new("/bin/sleep");
    cmd.arg("60");
    let run = run_process(cmd, Duration::from_millis(300), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(run.end, End::TimedOut);
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_kills_the_group_and_leftovers_do_not_survive_a_normal_end() {
    let tmp = TempDir::new("rc-cancel");
    let pidfile = tmp.path().join("pid");
    let cancel = CancellationToken::new();
    let (c, pf) = (cancel.clone(), pidfile.clone());
    tokio::spawn(async move {
        read_pid(&pf).await;
        c.cancel();
    });
    let run = run_process(
        sh(&format!(
            "sleep 60 & echo $! > '{}'; wait",
            pidfile.display()
        )),
        Duration::from_secs(60),
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(run.end, End::Cancelled);
    assert!(dies(read_pid(&pidfile).await).await);

    let pidfile = tmp.path().join("pid2");
    let run = run_process(
        sh(&format!(
            "sleep 60 >/dev/null 2>&1 & echo $! > '{}'",
            pidfile.display()
        )),
        Duration::from_secs(10),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(run.end, End::Exit(Some(0)));
    assert!(
        dies(read_pid(&pidfile).await).await,
        "a leftover helper survived"
    );
}

#[test]
fn the_process_table_is_read_and_descendants_are_found() {
    let table = parse_ps(
        "  1     0 Wed Dec  2 20:00:00 2026\n 10     1 Wed Dec  2 20:00:01 2026\n 20    10 Wed Dec  2 20:00:02 2026\n 30    20 Wed Dec  2 20:00:03 2026\n 40     1 Wed Dec  2 20:00:04 2026\n bad line\n",
    );
    assert_eq!(table.len(), 5);
    assert_eq!(table[2].start, "Wed Dec 2 20:00:02 2026");
    let roots: std::collections::HashSet<u32> = [10].into();
    let mut found: Vec<u32> = descendants(&table, &roots).iter().map(|p| p.pid).collect();
    found.sort();
    assert_eq!(found, [20, 30]);
    // A recorded process whose parent is gone stays recorded as a root of its own.
    let roots: std::collections::HashSet<u32> = [10, 30].into();
    let found: Vec<u32> = descendants(&table, &roots).iter().map(|p| p.pid).collect();
    assert_eq!(found, [20]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_daemon_that_leaves_the_process_group_is_still_stopped() {
    let tmp = TempDir::new("rc-daemon");
    let pidfile = tmp.path().join("pid");
    let script = tmp.path().join("daemon.py");
    // Starts a program in a session of its own (so killing the group does not reach it) and
    // lets the parent live a little, so the process tree is seen.
    std::fs::write(
        &script,
        format!(
            "import os, sys, time\npid = os.fork()\nif pid == 0:\n    os.setsid()\n    open({:?}, 'w').write(str(os.getpid()))\n    os.execvp('sleep', ['sleep', '60'])\ntime.sleep(1.5)\n",
            pidfile.display().to_string()
        ),
    )
    .unwrap();
    let mut cmd = tokio::process::Command::new("python3");
    cmd.arg(&script);
    let Ok(run) = run_process(cmd, Duration::from_secs(20), &CancellationToken::new()).await else {
        return;
    };
    if run.end != End::Exit(Some(0)) {
        // No usable python3 here.
        return;
    }
    let pid = read_pid(&pidfile).await;
    assert!(dies(pid).await, "the daemon {pid} survived");
}

#[tokio::test]
async fn a_program_that_cannot_start_is_an_error() {
    let cmd = tokio::process::Command::new("/definitely/not/here");
    let err = run_process(cmd, Duration::from_secs(1), &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.contains("could not start"), "{err}");
}

#[test]
fn services_that_could_leak_are_not_allowed() {
    let p = sandbox_profile(&paths());
    let allowed = &p[p.find("(allow mach-lookup").unwrap()..];
    let allowed = &allowed[..allowed.find("\n)\n").unwrap()];
    for name in [
        "com.apple.dnssd.service",
        "com.apple.trustd.agent",
        "com.apple.mobileassetd.v2",
        "com.apple.analyticsd",
        "com.apple.runningboard",
        "com.apple.cfprefsd.daemon",
        "com.apple.cfprefsd.agent",
    ] {
        assert!(!allowed.contains(name), "{name} must not be allowed");
    }
}

#[test]
fn only_passing_tests_let_the_models_words_through() {
    let files = "I created calc.py in your workspace folder.";
    // A build that passed, or a program that ran: the code's own words.
    for (kind, outcome) in [
        (CheckKind::Build, CheckOutcome::Passed),
        (CheckKind::Run, CheckOutcome::Ran),
        (CheckKind::Test, CheckOutcome::NoTests),
    ] {
        let log = CheckLog::default();
        log.note_write("calc.py");
        log.note_check("x @ ", &report("x: y", outcome, kind));
        let sealed = seal_summary("It handles fractions.", &log.state(), files);
        assert!(sealed.summary.starts_with(files), "{kind:?} {sealed:?}");
        assert_eq!(sealed.detail.as_deref(), Some("It handles fractions."));
    }
    // Tests that ran and passed over the whole suite: the model's words, minus claims.
    let log = CheckLog::default();
    log.note_write("calc.py");
    log.note_check("pytest @ ", &passed("pytest: passed (3 tests)"));
    let sealed = seal_summary("It handles fractions. All tests pass.", &log.state(), files);
    assert_eq!(
        sealed.summary,
        "It handles fractions.\nChecks: pytest: passed (3 tests)"
    );
}

// ---- scope: a part of the work is not the whole ----

#[test]
fn a_run_of_one_test_is_its_own_check_and_never_verifies_the_suite() {
    let (_tmp, ws) = workspace("rc-scope");
    let full = plan_check("cargo test", None, &ws).unwrap();
    let one = plan_check("cargo test one_ok", None, &ws).unwrap();
    assert!(!full.scoped && one.scoped);
    assert_ne!(full.key, one.key);
    assert_eq!(one.label, "cargo test one_ok");
    for (command, scoped) in [
        ("cargo test --workspace -- --nocapture", false),
        ("cargo test --lib", true),
        ("cargo test --doc", true),
        ("cargo test --test=name", true),
        ("cargo test --test name", true),
        ("cargo test --workspace --exclude x", true),
        ("cargo test -- --ignored", true),
        ("cargo test -- --skip=x", true),
        ("cargo test --release --no-fail-fast -- --nocapture", false),
        ("cargo test -- --test-threads 1", true),
        ("pytest -m slow", true),
        ("pytest --lf", true),
        ("pytest --deselect a::b", true),
        ("pytest --ignore tests/x", true),
        ("pytest -q --tb=short --color=no", false),
        ("go test -run TestX ./...", true),
        ("go test -short ./...", true),
        ("go test -race -count=1 ./...", false),
        ("npx jest -t name", true),
        ("npx jest --onlyChanged", true),
        ("npx jest --testPathPattern x", true),
        ("npx jest --ci", false),
        ("make test -j4", false),
        ("cargo test -p emily-agent", true),
        ("cargo test -- some_test", true),
        ("pytest -q", false),
        ("pytest tests/test_a.py", true),
        ("pytest -k parse", true),
        ("go test ./...", false),
        ("go test ./pkg", true),
        ("npm test", false),
        ("npm run test -- --grep x", true),
        ("python3 -m unittest discover", false),
        ("python3 -m unittest tests.test_a", true),
        ("make test -j 4", false),
    ] {
        let plan = plan_check(command, None, &ws).unwrap();
        assert_eq!(plan.scoped, scoped, "{command}");
    }
    // Labels show what was selected, capped.
    let long = plan_check(&format!("pytest {}", "t".repeat(100)), None, &ws).unwrap();
    assert!(long.label.chars().count() <= 60, "{}", long.label);

    let log = CheckLog::default();
    log.note_write("lib.rs");
    let failing =
        |p: &Plan| build_report(p, &exit(101, "test result: FAILED. 3 passed; 1 failed;\n"));
    let passing = |p: &Plan| build_report(p, &exit(0, "test result: ok. 1 passed; 0 failed;\n"));
    // The whole suite failed; one test passed afterwards: the failure is not erased, and the
    // job is not verified.
    log.note_check(&full.key, &failing(&full));
    log.note_check(&one.key, &passing(&one));
    let state = log.state();
    assert!(state.problem() && !state.verified());
    assert_eq!(
        state.line().as_deref(),
        Some(
            "Checks: cargo test: failed (1 of 4 tests failed); cargo test one_ok: passed (1 test)"
        )
    );
    // Only a pass of one test does not verify.
    let log = CheckLog::default();
    log.note_write("lib.rs");
    log.note_check(&one.key, &passing(&one));
    assert!(!log.state().problem() && !log.state().verified());
    // The full command passing after the last write does.
    log.note_check(&full.key, &passing(&full));
    assert!(log.state().verified());
}

#[test]
fn more_hollow_ways_to_check_nothing_are_refused() {
    let (_tmp, ws) = workspace("rc-hollow2");
    for bad in [
        "go build -n ./...",
        "go test -n",
        "npm test --if-present",
        "npm run build --ignore-scripts",
        "npm run lint --ignore-scripts",
        "tsc --showConfig",
        "tsc --init",
        "tsc -v",
        "tsc --listFiles",
        "ruff check --show-settings",
        "ruff check --show-files",
        "ruff check --print-config",
        "mypy --show-settings",
        "npx jest --init",
        "npx eslint --print-config x.js",
        "npx prettier .",
        "npx prettier x.js",
        "python3 -m py_compile",
        "python3 -m py_compile -q",
    ] {
        assert!(
            plan_check(bad, None, &ws).is_err(),
            "{bad:?} must be refused"
        );
    }
    for ok in [
        "npx prettier --check .",
        "npx prettier --write .",
        "python3 -m py_compile main.py",
        "pytest -v",
        "pytest -vv -n auto",
        "go test -v ./...",
        "go build ./...",
    ] {
        assert!(plan_check(ok, None, &ws).is_ok(), "{ok}");
    }
}

#[test]
fn gofmt_passes_only_when_it_lists_nothing() {
    assert_eq!(headline("gofmt -l .", 0, ""), "gofmt: passed");
    assert_eq!(
        headline("gofmt -l .", 0, "main.go\nutil.go\n"),
        "gofmt: failed (formatting differs)"
    );
    assert_eq!(
        outcome("gofmt -d main.go", 0, "diff -u x\n"),
        CheckOutcome::Failed
    );
}

#[test]
fn a_formatter_only_changes_files_it_is_not_a_check() {
    let log = CheckLog::default();
    log.note_code_write();
    assert_eq!(log.state(), CheckState::NotRun);
}

// ---- the code fingerprint ----

#[test]
fn code_rewritten_after_a_check_makes_the_check_stale_whatever_did_it() {
    let tmp = TempDir::new("rc-fp");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join("target")).unwrap();
    std::fs::write(ws.join("src/a.rs"), "fn a() {}\n").unwrap();
    let log = CheckLog::with_workspace(&ws);
    log.note_write("src/a.rs");
    log.note_check("cargo test @ ", &passed("cargo test: passed (3 tests)"));
    assert!(log.state().verified());
    // Build output and notes are not code: they change nothing.
    std::fs::write(ws.join("target/out.rs"), "x").unwrap();
    std::fs::write(ws.join("notes.md"), "x").unwrap();
    assert!(log.state().verified());
    // Code rewritten by something the log never heard of (a test run, a build script).
    std::fs::write(ws.join("src/a.rs"), "fn a() { /* changed */ }\n").unwrap();
    let state = log.state();
    assert!(!state.verified(), "{state:?}");
    assert!(matches!(state, CheckState::Stale(_)), "{state:?}");
    // A new file counts too.
    let log = CheckLog::with_workspace(&ws);
    log.note_write("src/a.rs");
    log.note_check("cargo test @ ", &passed("cargo test: passed (3 tests)"));
    std::fs::write(ws.join("src/b.rs"), "fn b() {}\n").unwrap();
    assert!(!log.state().verified());
}

// ---- killing only what is still the same process ----

#[cfg(unix)]
#[tokio::test]
async fn a_recorded_pid_is_killed_only_while_it_is_the_same_process() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let real_start = super::super::sandbox::parse_ps(&String::from_utf8_lossy(
        &std::process::Command::new("/bin/ps")
            .args(["-axo", "pid=,ppid=,lstart="])
            .output()
            .unwrap()
            .stdout,
    ))
    .into_iter()
    .find(|p| p.pid == pid)
    .unwrap()
    .start;
    // The number now belongs to something started at another time: it is left alone.
    let other: super::super::sandbox::Seen = Arc::new(Mutex::new(HashMap::from([(
        pid,
        "Mon Jan 1 00:00:00 2001".to_owned(),
    )])));
    super::super::sandbox::kill_recorded(&other);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        pid_alive(pid as i32),
        "a process with another start time was killed"
    );
    // The same process is stopped.
    let same: super::super::sandbox::Seen =
        Arc::new(Mutex::new(HashMap::from([(pid, real_start)])));
    super::super::sandbox::kill_recorded(&same);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("the same process must have been killed")
        .unwrap();
    assert!(!status.success());
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_a_run_stops_what_it_started() {
    let tmp = TempDir::new("rc-drop");
    let pidfile = tmp.path().join("pid");
    let cancel = CancellationToken::new();
    // The caller gives up (as when a job is cancelled): the future is dropped mid-run.
    let run = run_process(
        sh(&format!(
            "sleep 60 & echo $! > '{}'; wait",
            pidfile.display()
        )),
        Duration::from_secs(60),
        &cancel,
    );
    let _ = tokio::time::timeout(Duration::from_millis(700), run).await;
    assert!(
        dies(read_pid(&pidfile).await).await,
        "a dropped run left its helper running"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn whatever_carries_the_private_folder_is_swept() {
    let tmp = TempDir::new("rc-sweep");
    let private = tmp.path().join("emily-check-sweep-test");
    std::fs::create_dir_all(&private).unwrap();
    // A process that escaped its parents still has the private folder in its environment.
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("60")
        .env("TMPDIR", &private)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    // `ps` may not list another process's environment in every setup: only claim what it shows.
    let listed = std::process::Command::new("/bin/ps")
        .args(["-axEww", "-o", "pid=,command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(private.to_str().unwrap()))
        .unwrap_or(false);
    super::super::sandbox::sweep_private(&private);
    if listed {
        assert!(
            dies(pid as i32).await,
            "a process carrying the private folder survived"
        );
    }
    let _ = child.kill().await;
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn without_the_mac_sandbox_nothing_runs() {
    let (_tmp, ws) = workspace("rc-nosandbox");
    let plan = plan_check("cargo test", None, &ws).unwrap();
    let err = SandboxRunner
        .run(&plan, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.contains("sandbox"), "{err}");
}

#[cfg(target_os = "macos")]
#[path = "run_check_live_tests.rs"]
mod live;
