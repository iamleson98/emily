//! Rebuildable build folders (`node_modules`, `target`, ...) of projects nobody has touched for
//! a while. A folder only counts when it is proven to be a build folder: a project file sits
//! next to it (or, for `target`, the folder carries Cargo's `CACHEDIR.TAG`); a virtual
//! environment also needs its own `pyvenv.cfg` and a lock or requirements file beside it,
//! because without one it cannot be rebuilt.
//!
//! Windows adds .NET's `obj` and `bin`: `obj` only with a project file (`.csproj`, `.fsproj`,
//! `.vbproj`) beside it and NuGet's own `project.assets.json` inside it; `bin` only next to such
//! an `obj`. Projects are also looked for in `~\source` (Visual Studio's folder), never in
//! `~\AppData`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::walk::{Limit, Measured, measure_many};

/// Projects untouched for this long are offered.
pub(super) const IDLE_DAYS: u64 = 60;
/// How deep below a search folder projects are looked for.
const MAX_DEPTH: usize = 6;
/// Most entries one search looks at.
const MAX_ENTRIES: usize = 500_000;
/// Most entries one project's newest file is searched in.
const MAX_PROJECT_ENTRIES: usize = 200_000;
/// Folders (below home) where projects usually live.
#[cfg(not(windows))]
const SEARCH_FOLDERS: [&str; 5] = ["Documents", "Developer", "Projects", "code", "src"];
/// Folders (below home) where projects usually live; `source` holds Visual Studio's `repos`.
#[cfg(windows)]
const SEARCH_FOLDERS: [&str; 6] = [
    "Documents",
    "Developer",
    "Projects",
    "code",
    "src",
    "source",
];
/// Names that are build output: left out of "when was this project last touched", and never
/// searched for projects.
#[cfg(not(windows))]
const BUILD_NAMES: [&str; 8] = [
    "node_modules",
    "target",
    ".next",
    "Pods",
    ".gradle",
    "build",
    ".venv",
    "venv",
];
/// Names that are build output: left out of "when was this project last touched", and never
/// searched for projects (with .NET's `bin` and `obj` on Windows).
#[cfg(windows)]
const BUILD_NAMES: [&str; 10] = [
    "node_modules",
    "target",
    ".next",
    "Pods",
    ".gradle",
    "build",
    ".venv",
    "venv",
    "bin",
    "obj",
];
/// The folder below home that holds apps' own data, never searched.
const APP_DATA: &str = if cfg!(windows) { "AppData" } else { "Library" };

/// One build folder that may go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Build {
    pub path: PathBuf,
    pub bytes: u64,
    /// The project folder it belongs to.
    pub project: PathBuf,
}

/// What a search found.
#[derive(Debug, Default)]
pub(super) struct Found {
    pub builds: Vec<Build>,
    /// The (canonical) folders that were searched.
    pub roots: Vec<PathBuf>,
    /// Virtual environments that were left alone (nothing to rebuild them from).
    pub venvs_left: usize,
    pub unreadable: Vec<PathBuf>,
    pub partial: bool,
}

/// The folders to search: the project chosen with `set_project`, if it is below home, and the
/// usual project folders. Canonical, below home, not in `~/Library` or a hidden folder, and none
/// inside another.
pub(super) fn search_roots(home: &Path, project: Option<&Path>) -> Vec<PathBuf> {
    let mut wanted: Vec<PathBuf> = Vec::new();
    if let Some(p) = project {
        wanted.push(p.to_path_buf());
    }
    wanted.extend(SEARCH_FOLDERS.iter().map(|f| home.join(f)));
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in wanted {
        let Ok(canonical) = crate::tools::platform_paths::canonicalize(&path) else {
            continue;
        };
        let Ok(rel) = canonical.strip_prefix(home) else {
            continue;
        };
        let hidden = rel
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'));
        let in_library = rel.starts_with(APP_DATA);
        if canonical.is_dir() && !rel.as_os_str().is_empty() && !hidden && !in_library {
            roots.push(canonical);
        }
    }
    roots.sort();
    roots.dedup();
    let all = roots.clone();
    roots.retain(|r| !all.iter().any(|o| o != r && r.starts_with(o)));
    roots
}

fn is_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn is_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
}

/// Whether a file with one of these names is in `dir`.
fn has_any(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|n| is_file(&dir.join(n)))
}

/// Whether the `.gitignore` of `project` has a line that ignores the folder `name`: `name`,
/// `name/`, `/name` or `/name/`.
fn gitignore_lists(project: &Path, name: &str) -> bool {
    let path = project.join(".gitignore");
    if !is_file(&path) {
        return false;
    }
    let Ok(text) = std::fs::read(&path) else {
        return false;
    };
    // A huge file is not a .gitignore worth trusting.
    if text.len() > 1024 * 1024 {
        return false;
    }
    String::from_utf8_lossy(&text).lines().any(|line| {
        let line = line.trim();
        let line = line.strip_prefix('/').unwrap_or(line);
        line.strip_suffix('/').unwrap_or(line) == name
    })
}

/// Whether `dir` holds a requirements file or a lock file for Python packages.
fn has_python_lock(dir: &Path) -> bool {
    if has_any(dir, &["poetry.lock", "Pipfile.lock", "uv.lock"]) {
        return true;
    }
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            name.starts_with("requirements") && name.ends_with(".txt") && is_file(&e.path())
        })
    })
}

/// What a build folder called `name` in the project folder `project` is, when the project
/// proves it can be rebuilt.
enum Verdict {
    Rebuildable,
    /// A virtual environment with nothing to rebuild it from.
    VenvWithoutLock,
    No,
}

fn verdict(project: &Path, name: &str) -> Verdict {
    let dir = project.join(name);
    if !is_dir(&dir) {
        return Verdict::No;
    }
    let ok = match name {
        "node_modules" | ".next" => has_any(project, &["package.json"]),
        "target" => is_file(&dir.join("CACHEDIR.TAG")) || has_any(project, &["Cargo.toml"]),
        "Pods" => has_any(project, &["Podfile.lock"]),
        ".gradle" => has_any(
            project,
            &[
                "build.gradle",
                "build.gradle.kts",
                "settings.gradle",
                "settings.gradle.kts",
            ],
        ),
        // A folder called `build` is often checked-in source: only CMake's own cache or the
        // project's `.gitignore` proves it is output.
        "build" => is_file(&dir.join("CMakeCache.txt")) || gitignore_lists(project, "build"),
        #[cfg(windows)]
        "obj" => dotnet_obj(project),
        #[cfg(windows)]
        "bin" => dotnet_obj(project),
        ".venv" | "venv" => {
            if !is_file(&dir.join("pyvenv.cfg")) {
                return Verdict::No;
            }
            return if has_python_lock(project) {
                Verdict::Rebuildable
            } else {
                Verdict::VenvWithoutLock
            };
        }
        _ => false,
    };
    if ok {
        Verdict::Rebuildable
    } else {
        Verdict::No
    }
}

/// Whether `project` is a .NET project whose `obj` folder NuGet made: a project file beside it
/// and `obj\project.assets.json` inside it.
#[cfg(windows)]
fn dotnet_obj(project: &Path) -> bool {
    let has_project_file = std::fs::read_dir(project).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            [".csproj", ".fsproj", ".vbproj"]
                .iter()
                .any(|ext| name.ends_with(ext))
                && is_file(&e.path())
        })
    });
    has_project_file && is_file(&project.join("obj").join("project.assets.json"))
}

/// The newest time a build folder, or anything directly in it, was modified or changed (a
/// changed time cannot be set back). `None` when it cannot be read or the walk was stopped.
fn build_touched(build: &Path, limit: &Limit) -> Option<SystemTime> {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut fold = |meta: &std::fs::Metadata| {
        let changed = super::meta::changed(meta);
        for t in [meta.modified().ok(), changed].into_iter().flatten() {
            newest = newest.max(t);
        }
    };
    fold(&build.symlink_metadata().ok()?);
    for entry in std::fs::read_dir(build).ok()?.flatten() {
        if limit.hit() {
            return None;
        }
        fold(&entry.path().symlink_metadata().ok()?);
    }
    Some(newest)
}

/// The newest modification time of anything in `project` except its build folders. `None` when
/// the walk was too big or was stopped: such a project is not offered.
fn newest_source(project: &Path, limit: &Limit) -> Option<SystemTime> {
    let mut newest = project.symlink_metadata().ok()?.modified().ok()?;
    let mut stack = vec![project.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).ok()?.flatten() {
            seen += 1;
            if seen > MAX_PROJECT_ENTRIES || limit.hit() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.path().symlink_metadata().ok()?;
            if meta.is_dir() && BUILD_NAMES.contains(&name.as_str()) {
                continue;
            }
            if let Ok(t) = meta.modified() {
                newest = newest.max(t);
            }
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(entry.path());
            }
        }
    }
    Some(newest)
}

/// Search `roots` for idle projects' build folders and measure them.
pub(super) fn find(roots: Vec<PathBuf>, idle: Duration, now: SystemTime, limit: &Limit) -> Found {
    let mut found = Found {
        roots: roots.clone(),
        ..Found::default()
    };
    let mut candidates: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen = 0usize;
    'roots: for root in roots {
        let mut stack = vec![(root, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                found.unreadable.push(dir);
                continue;
            };
            let mut here = Vec::new();
            let mut subdirs = Vec::new();
            for entry in entries.flatten() {
                seen += 1;
                if seen > MAX_ENTRIES || limit.hit() {
                    found.partial = true;
                    break 'roots;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if BUILD_NAMES.contains(&name.as_str()) {
                    here.push(name);
                } else if !name.starts_with('.') && is_dir(&entry.path()) {
                    subdirs.push(entry.path());
                }
            }
            let mut rebuildable = Vec::new();
            for name in &here {
                match verdict(&dir, name) {
                    Verdict::Rebuildable => rebuildable.push(dir.join(name)),
                    Verdict::VenvWithoutLock => found.venvs_left += 1,
                    Verdict::No => {}
                }
            }
            if !rebuildable.is_empty() {
                // Nothing in the project, and nothing in or on its build folders, may be recent:
                // a fresh install or build in an old project means someone is using it.
                let old_enough = |t: SystemTime| now.duration_since(t).is_ok_and(|age| age > idle);
                let idle_enough = newest_source(&dir, limit).is_some_and(old_enough)
                    && rebuildable
                        .iter()
                        .all(|b| build_touched(b, limit).is_some_and(old_enough));
                if idle_enough {
                    candidates.extend(rebuildable.into_iter().map(|b| (b, dir.clone())));
                }
            }
            if depth < MAX_DEPTH {
                stack.extend(subdirs.into_iter().map(|d| (d, depth + 1)));
            }
        }
    }
    let paths: Vec<PathBuf> = candidates.iter().map(|(b, _)| b.clone()).collect();
    let mut seen_paths = std::collections::HashSet::new();
    for ((path, project), m) in candidates
        .into_iter()
        .zip(measure_many(&paths, None, limit))
    {
        if seen_paths.insert(path.clone()) {
            let Measured {
                bytes,
                unreadable,
                partial,
            } = m;
            found.unreadable.extend(unreadable);
            found.partial |= partial;
            found.builds.push(Build {
                path,
                bytes,
                project,
            });
        }
    }
    found.builds.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::fs::{File, FileTimes};
    use std::time::Instant;

    fn limit() -> Limit {
        Limit {
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: Default::default(),
        }
    }

    /// The clock of these tests: 200 days ahead, so that what the tests create (whose changed
    /// time is now and cannot be set back) is old, unless a test marks it as recent.
    fn late() -> SystemTime {
        SystemTime::now() + Duration::from_secs(200 * 24 * 3600)
    }

    /// Mark a path as touched one day before [`late`].
    fn recent(path: &Path) {
        let t = late() - Duration::from_secs(24 * 3600);
        File::open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(t).set_accessed(t))
            .unwrap();
    }

    fn idle() -> Duration {
        Duration::from_secs(IDLE_DAYS * 24 * 3600)
    }

    fn put(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![1u8; bytes]).unwrap();
    }

    fn age_tree(dir: &Path, days: u64) {
        let t = SystemTime::now() - Duration::from_secs(days * 24 * 3600);
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.path().is_dir() {
                age_tree(&entry.path(), days);
            }
            File::open(entry.path())
                .unwrap()
                .set_times(FileTimes::new().set_modified(t).set_accessed(t))
                .unwrap();
        }
        File::open(dir)
            .unwrap()
            .set_times(FileTimes::new().set_modified(t).set_accessed(t))
            .unwrap();
    }

    fn names(found: &Found, home: &Path) -> Vec<String> {
        found
            .builds
            .iter()
            .map(|b| {
                b.path
                    .strip_prefix(home)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn only_proven_build_folders_of_idle_projects_are_found() {
        let tmp = TempDir::new("care-projects");
        let home = tmp.path().canonicalize().unwrap();
        // An old node project and an old Rust project.
        put(&home.join("Developer/web/package.json"), 10);
        put(&home.join("Developer/web/node_modules/x/index.js"), 50_000);
        put(&home.join("Developer/web/.next/cache"), 10_000);
        put(&home.join("Developer/rs/Cargo.toml"), 10);
        put(&home.join("Developer/rs/target/debug/a.o"), 50_000);
        // `build` and `target` with nothing that proves them.
        put(&home.join("Developer/misc/build/out.bin"), 50_000);
        put(&home.join("Developer/misc/target/keep.txt"), 50_000);
        // node_modules without package.json.
        put(&home.join("Developer/odd/node_modules/y.js"), 50_000);
        // Python: with and without a lock.
        put(&home.join("Developer/py/requirements.txt"), 10);
        put(&home.join("Developer/py/.venv/pyvenv.cfg"), 10);
        put(&home.join("Developer/py/.venv/lib/z.py"), 50_000);
        put(&home.join("Developer/py2/venv/pyvenv.cfg"), 10);
        put(&home.join("Developer/py3/requirements.txt"), 10);
        put(&home.join("Developer/py3/venv/lib/not-a-venv.py"), 50_000);
        // A recent project.
        put(&home.join("Developer/fresh/package.json"), 10);
        put(&home.join("Developer/fresh/node_modules/x.js"), 50_000);
        // Touched a day ago (by the clock of this test).
        for f in ["package.json", "node_modules/x.js", "node_modules", ""] {
            recent(&home.join("Developer/fresh").join(f));
        }
        for old in ["web", "rs", "misc", "odd", "py", "py2", "py3"] {
            age_tree(&home.join("Developer").join(old), 90);
        }
        let roots = search_roots(&home, None);
        assert_eq!(roots, vec![home.join("Developer")]);
        let found = find(
            roots,
            Duration::from_secs(IDLE_DAYS * 24 * 3600),
            late(),
            &limit(),
        );
        let got = names(&found, &home);
        assert_eq!(
            got,
            [
                "Developer/py/.venv",
                "Developer/rs/target",
                "Developer/web/.next",
                "Developer/web/node_modules"
            ],
            "{got:?}"
        );
        assert_eq!(found.venvs_left, 1, "the environment without a lock file");
        assert!(found.builds.iter().all(|b| b.bytes > 0));
    }

    #[test]
    fn a_folder_called_build_needs_proof_that_it_is_output() {
        let tmp = TempDir::new("care-projects-build");
        let home = tmp.path().canonicalize().unwrap();
        // Checked-in source called `build`, next to a manifest: not output.
        put(&home.join("code/tracked/package.json"), 10);
        put(&home.join("code/tracked/build/scripts/make.js"), 5_000);
        // The same, listed in .gitignore in each of its spellings.
        for (name, line) in [
            ("a", "build"),
            ("b", "build/"),
            ("c", "/build"),
            ("d", "/build/"),
        ] {
            put(&home.join(format!("code/{name}/package.json")), 10);
            put(&home.join(format!("code/{name}/.gitignore")), 10);
            std::fs::write(
                home.join(format!("code/{name}/.gitignore")),
                format!("# output\nnode_modules/\n{line}\n"),
            )
            .unwrap();
            put(&home.join(format!("code/{name}/build/out.js")), 5_000);
        }
        // `builds` or `rebuild` in .gitignore is not `build`.
        put(&home.join("code/e/package.json"), 10);
        std::fs::write(
            home.join("code/e/.gitignore"),
            "builds\nrebuild/\n/build-old\n",
        )
        .unwrap();
        put(&home.join("code/e/build/out.js"), 5_000);
        // CMake's own cache proves it.
        put(&home.join("code/cmake/CMakeLists.txt"), 10);
        put(&home.join("code/cmake/build/CMakeCache.txt"), 10);
        put(&home.join("code/cmake/build/obj.o"), 5_000);
        // A CMake project whose `build` has no cache: not proven.
        put(&home.join("code/nocache/CMakeLists.txt"), 10);
        put(&home.join("code/nocache/build/hand-written.cmake"), 5_000);
        age_tree(&home.join("code"), 90);
        let found = find(search_roots(&home, None), idle(), late(), &limit());
        assert_eq!(
            names(&found, &home),
            [
                "code/a/build",
                "code/b/build",
                "code/c/build",
                "code/cmake/build",
                "code/d/build"
            ]
        );
    }

    #[test]
    fn pods_need_a_lock_file_not_just_a_podfile() {
        let tmp = TempDir::new("care-projects-pods");
        let home = tmp.path().canonicalize().unwrap();
        put(&home.join("src/a/Podfile"), 10);
        put(&home.join("src/a/Pods/x/y.h"), 5_000);
        put(&home.join("src/b/Podfile"), 10);
        put(&home.join("src/b/Podfile.lock"), 10);
        put(&home.join("src/b/Pods/x/y.h"), 5_000);
        age_tree(&home.join("src"), 90);
        let found = find(search_roots(&home, None), idle(), late(), &limit());
        assert_eq!(names(&found, &home), ["src/b/Pods"]);
    }

    #[test]
    fn a_fresh_install_in_an_old_project_means_it_is_in_use() {
        let tmp = TempDir::new("care-projects-fresh-install");
        let home = tmp.path().canonicalize().unwrap();
        for name in ["old", "dir_touched", "child_touched", "deep_untouched"] {
            put(&home.join(format!("code/{name}/package.json")), 10);
            put(&home.join(format!("code/{name}/src/index.js")), 10);
            put(
                &home.join(format!("code/{name}/node_modules/dep/index.js")),
                5_000,
            );
        }
        age_tree(&home.join("code"), 90);
        // `npm install` touched the folder itself.
        recent(&home.join("code/dir_touched/node_modules"));
        // ... or something directly in it.
        recent(&home.join("code/child_touched/node_modules/dep"));
        // Something deeper in it does not count (only the folder and its children are looked at).
        recent(&home.join("code/deep_untouched/node_modules/dep/index.js"));
        let found = find(search_roots(&home, None), idle(), late(), &limit());
        assert_eq!(
            names(&found, &home),
            ["code/deep_untouched/node_modules", "code/old/node_modules"]
        );
    }

    #[test]
    fn one_recent_file_keeps_the_whole_project() {
        let tmp = TempDir::new("care-projects-recent");
        let home = tmp.path().canonicalize().unwrap();
        put(&home.join("code/app/package.json"), 10);
        put(&home.join("code/app/node_modules/x.js"), 1000);
        put(&home.join("code/app/src/old.js"), 10);
        age_tree(&home.join("code/app"), 200);
        // The build folder is touched constantly; the sources are old: still idle.
        let found = find(
            search_roots(&home, None),
            Duration::from_secs(IDLE_DAYS * 24 * 3600),
            late(),
            &limit(),
        );
        assert_eq!(found.builds.len(), 1);
        // Someone edits a source file.
        put(&home.join("code/app/src/new.js"), 10);
        recent(&home.join("code/app/src/new.js"));
        let found = find(
            search_roots(&home, None),
            Duration::from_secs(IDLE_DAYS * 24 * 3600),
            late(),
            &limit(),
        );
        assert!(found.builds.is_empty(), "{:?}", found.builds);
    }

    #[test]
    fn depth_is_limited_and_links_and_hidden_places_are_not_entered() {
        let tmp = TempDir::new("care-projects-depth");
        let home = tmp.path().canonicalize().unwrap();
        put(&home.join("src/a/b/c/d/e/f/package.json"), 10);
        put(&home.join("src/a/b/c/d/e/f/node_modules/x"), 10);
        put(&home.join("src/a/b/c/d/e/package.json"), 10);
        put(&home.join("src/a/b/c/d/e/node_modules/x"), 10);
        put(&home.join("src/a/b/c/d/e/f/g/package.json"), 10);
        put(&home.join("src/a/b/c/d/e/f/g/node_modules/x"), 10);
        put(&home.join("src/.hidden/p/package.json"), 10);
        put(&home.join("src/.hidden/p/node_modules/x"), 10);
        let outside = home.join("elsewhere/p");
        put(&outside.join("package.json"), 10);
        put(&outside.join("node_modules/x"), 10);
        std::os::unix::fs::symlink(&outside, home.join("src/link")).unwrap();
        age_tree(&home.join("src"), 100);
        age_tree(&home.join("elsewhere"), 100);
        let found = find(
            search_roots(&home, None),
            Duration::from_secs(IDLE_DAYS * 24 * 3600),
            late(),
            &limit(),
        );
        // Six levels down is found, seven is not; nothing through the link or in hidden folders.
        assert_eq!(
            names(&found, &home),
            ["src/a/b/c/d/e/f/node_modules", "src/a/b/c/d/e/node_modules"]
        );
    }

    #[test]
    fn search_folders_stay_inside_home_and_away_from_library() {
        let tmp = TempDir::new("care-projects-roots");
        let home = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join("Documents/work")).unwrap();
        std::fs::create_dir_all(home.join("Library/Developer")).unwrap();
        std::fs::create_dir_all(home.join(".hidden")).unwrap();
        let outside = tmp.path().join("../care-roots-outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside = outside.canonicalize().unwrap();
        std::os::unix::fs::symlink(&outside, home.join("Developer")).unwrap();
        let roots = search_roots(&home, Some(&home.join("Documents/work")));
        let _ = std::fs::remove_dir_all(&outside);
        // The project folder is inside Documents, which is searched anyway.
        assert_eq!(roots, vec![home.join("Documents")]);
        let none = search_roots(&home, Some(&home.join("Library/Developer")));
        assert_eq!(none, vec![home.join("Documents")]);
        let hidden = search_roots(&home, Some(&home.join(".hidden")));
        assert_eq!(hidden, vec![home.join("Documents")]);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::time::Instant;

    fn limit() -> Limit {
        Limit {
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: Default::default(),
        }
    }

    /// 200 days ahead: what the test creates now is old.
    fn late() -> SystemTime {
        SystemTime::now() + Duration::from_secs(200 * 24 * 3600)
    }

    fn put(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![1u8; bytes]).unwrap();
    }

    #[test]
    fn dotnet_bin_and_obj_need_nugets_proof_and_appdata_is_never_searched() {
        let tmp = TempDir::new("care-projects-win");
        let home = crate::tools::platform_paths::canonicalize(tmp.path()).unwrap();
        let repos = home.join("source").join("repos");
        // A .NET project NuGet restored: obj holds project.assets.json.
        put(&repos.join("App").join("App.csproj"), 10);
        put(
            &repos.join("App").join("obj").join("project.assets.json"),
            1_000,
        );
        put(
            &repos.join("App").join("bin").join("Debug").join("App.dll"),
            50_000,
        );
        // A `bin` of scripts next to a project file, without NuGet's proof: kept.
        put(&repos.join("Tools").join("Tools.csproj"), 10);
        put(&repos.join("Tools").join("bin").join("deploy.ps1"), 50_000);
        // A node project.
        put(&repos.join("web").join("package.json"), 10);
        put(
            &repos
                .join("web")
                .join("node_modules")
                .join("x")
                .join("i.js"),
            50_000,
        );
        // Projects in AppData are apps' own data.
        put(
            &home
                .join("AppData")
                .join("Local")
                .join("p")
                .join("package.json"),
            10,
        );
        let roots = search_roots(&home, Some(&home.join("AppData").join("Local")));
        assert_eq!(roots, vec![home.join("source")]);
        let found = find(
            roots,
            Duration::from_secs(IDLE_DAYS * 24 * 3600),
            late(),
            &limit(),
        );
        let mut names: Vec<String> = found
            .builds
            .iter()
            .map(|b| {
                b.path
                    .strip_prefix(&repos)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["App\\bin", "App\\obj", "web\\node_modules"]);
        // Measured by file size.
        let web = found
            .builds
            .iter()
            .find(|b| b.path.ends_with("node_modules"))
            .unwrap();
        assert_eq!(web.bytes, 50_000);
        // Something new in the project keeps everything (created now, clock now).
        let now = find(
            vec![home.join("source")],
            Duration::from_secs(IDLE_DAYS * 24 * 3600),
            SystemTime::now(),
            &limit(),
        );
        assert!(now.builds.is_empty());
    }
}
