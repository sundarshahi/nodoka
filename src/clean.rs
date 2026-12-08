//! Frees disk in idle git worktrees under `clean_dirs`: coding agents make a worktree per task,
//! install 1–2 GB of dependencies into it, and leave it behind. Runs on its own thread, hourly.
//!
//! Only folders git ignores and a tool rebuilds are deleted. A whole worktree goes only when
//! nothing in it is lost: no changes, its commit is on a remote, no other ignored files.

use crate::sys;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Rebuilt by an install or the next build: a folder of this name, or ending in this path. Phone
/// app builds left 4.8 GB of CocoaPods and 2.8 GB of Android build output in two worktrees, and
/// as "other ignored files" they also kept the worktrees from ever being removed.
const CACHES: &[&str] = &[
    "node_modules",
    ".next",
    ".turbo",
    ".nuxt",
    ".svelte-kit",
    ".parcel-cache",
    ".vite",
    "ios/Pods",
    "android/app/build",
    "android/build",
    "android/app/.cxx",
    "android/.gradle",
];

/// A git-ignored folder `p` (relative to worktree `w`) a tool rebuilds. `target` only when cargo
/// marked it: the name alone could be anything.
fn is_cache(w: &Path, p: &str) -> bool {
    CACHES.iter().any(|c| p == *c || p.ends_with(&format!("/{c}")))
        || p.rsplit('/').next() == Some("target") && is_cargo_target(&w.join(p))
}

fn is_cargo_target(d: &Path) -> bool {
    fs::read_to_string(d.join("CACHEDIR.TAG")).is_ok_and(|s| s.contains("created by cargo"))
}

pub struct Rules {
    pub dirs: Vec<PathBuf>,
    /// Idle this long → delete its caches. 0: never.
    pub caches_after_s: u64,
    /// Idle this long → remove the worktree, if nothing would be lost. 0: never.
    pub worktrees_after_s: u64,
    pub dry_run: bool,
}

/// Less free than this, caches in worktrees idle an hour go, not after a day: a disk with 2.5 GB
/// left held 19 GB of node_modules in worktrees idle 6–22 hours.
pub const LOW_DISK: u64 = 25 << 30;

/// How long a worktree sits idle before its caches go, given the free disk space.
pub fn caches_after(configured: u64, free: Option<u64>) -> u64 {
    if configured > 0 && free.is_some_and(|f| f < LOW_DISK) { configured.min(3600) } else { configured }
}

/// Tool caches a nearly full disk gives back, each through the tool's own command: (tool, the
/// command printing its cache folder, the command clearing it). Go's build cache grew to 8.8 GB in
/// three days on a Mac with 18 GB free.
const TOOL_CACHES: &[(&str, &[&str], &[&str])] =
    &[("go", &["env", "GOCACHE"], &["clean", "-cache"]), ("uv", &["cache", "dir"], &["cache", "prune"])];

/// While the disk is nearly full: tool caches over 1 GB are cleared, unless that tool runs now
/// (a build reading its cache while it goes would fail). `running`: names of running programs.
pub fn tool_caches(running: &[String], dry_run: bool) -> Vec<String> {
    tool_caches_in(TOOL_CACHES, running, dry_run)
}

fn tool_caches_in(table: &[(&str, &[&str], &[&str])], running: &[String], dry_run: bool) -> Vec<String> {
    let mut out = vec![];
    for &(tool, dir_args, clean_args) in table {
        let name = Path::new(tool).file_name().and_then(|n| n.to_str()).unwrap_or(tool);
        if running.iter().any(|r| r == name) {
            continue;
        }
        let Some(dir) = run(tool, dir_args).map(|s| PathBuf::from(s.trim())).filter(|d| d.is_absolute()) else {
            continue;
        };
        let before = du(&dir);
        if before < 1 << 30 {
            continue;
        }
        if dry_run {
            out.push(format!("clean           would clear {} of {name}'s cache ({})", gb(before), dir.display()));
        } else if run(tool, clean_args).is_some() {
            // uv's prune frees nothing when all it keeps is in use: logged every 5 minutes as 0.0 GB
            let freed = before.saturating_sub(du(&dir));
            if freed >= 100 << 20 {
                out.push(format!("clean           freed {} — {name}'s cache ({})", gb(freed), dir.display()));
            }
        }
    }
    out
}

/// A test database nothing has written to for this long is idle.
pub const TEST_DB_IDLE_S: u64 = 3 * 86400;

/// A database a test run made: "test" is a word of its name (crm_test, crm_test-3, crm_test_r2,
/// crm_test6), so not hrms_pentest2.
fn is_test_db(name: &str) -> bool {
    name.split(['_', '-']).any(|w| w.strip_prefix("test").is_some_and(|r| r.chars().all(|c| c.is_ascii_digit())))
}

/// While the disk is nearly full: the local Postgres's test databases nothing wrote to for three
/// days. Agents make one per worktree and test worker and never drop them: 614 databases, 36 GB, on
/// one Mac. A test run makes its database again; one in use refuses to drop and stays. Its age is
/// read from its files, so a server whose data folder isn't on this machine is left alone.
pub fn test_databases(now: u64, dry_run: bool) -> Vec<String> {
    let psql = |sql: &str| run("psql", &["-X", "-At", "-d", "postgres", "-c", sql]);
    let (Some(dir), Some(rows)) = (
        psql("show data_directory"),
        psql("select oid || '|' || datname from pg_database where datallowconn and not datistemplate"),
    ) else {
        return vec![];
    };
    let dbs: Vec<(String, String)> =
        rows.lines().filter_map(|l| l.split_once('|')).map(|(o, n)| (o.into(), n.into())).collect();
    let gone: Vec<u64> = idle_test_dbs(&dbs, &Path::new(dir.trim()).join("base"), now)
        .into_iter()
        .filter(|(name, _)| dry_run || psql(&format!("DROP DATABASE \"{}\"", name.replace('"', "\"\""))).is_some())
        .map(|(_, size)| size)
        .collect();
    let verb = if dry_run { "would free" } else { "freed" };
    let size: u64 = gone.iter().sum();
    if size < 100 << 20 {
        return vec![];
    }
    vec![format!("clean           {verb} {} — {} test databases unused for 3 days", gb(size), gone.len())]
}

/// (name, bytes) of the test databases among `dbs` (oid, name) whose folder in `base` nothing wrote
/// to for TEST_DB_IDLE_S.
fn idle_test_dbs(dbs: &[(String, String)], base: &Path, now: u64) -> Vec<(String, u64)> {
    dbs.iter()
        .filter(|(_, name)| is_test_db(name))
        .filter_map(|(oid, name)| {
            let d = base.join(oid);
            let last = newest(&d, 1);
            (last > 0 && now.saturating_sub(last) >= TEST_DB_IDLE_S).then(|| (name.clone(), du(&d)))
        })
        .collect()
}

/// While the disk is nearly full: container images no container uses, made over a day ago (one
/// just built for the next run stays); a run pulls or builds them again. 34 unused images held
/// 4.6 GB. Goes to the current docker context; an engine that isn't running is left alone.
pub fn container_images(dry_run: bool) -> Vec<String> {
    if dry_run {
        return vec![];
    }
    let out = run("docker", &["image", "prune", "--all", "--force", "--filter", "until=24h"]).unwrap_or_default();
    let freed = out.lines().find_map(|l| l.strip_prefix("Total reclaimed space: ")).map(str::trim);
    freed
        .filter(|s| *s != "0B")
        .map(|s| format!("clean           freed {s} — unused container images"))
        .into_iter()
        .collect()
}

/// A build folder nothing has written to for this long is idle.
pub const CARGO_IDLE_S: u64 = 3600;

/// While the disk is nearly full: cargo's build folders (marked by the CACHEDIR.TAG cargo writes)
/// over 100 MB that no build has written to for an hour, no cargo holds and no cargo runs in. Found
/// in the cache folders `roots` or one level down (CARGO_TARGET_DIR builds: ten under ~/.cache/bughunt,
/// 10 GB, filled a disk to 361 MB and the Mac froze), and as `target` of each folder in `places` a
/// cargo build ran in, or of a folder above it up to its repository: a project's own 12 GB debug
/// build folder refilled a disk overnight. The next build there rebuilds it. `building`: where
/// cargo and rustc run now.
pub fn cargo_targets(
    roots: &[PathBuf],
    places: &[PathBuf],
    building: &[PathBuf],
    now: u64,
    dry_run: bool,
) -> Vec<String> {
    let mut found = vec![];
    for d in roots.iter().filter_map(|r| fs::read_dir(r).ok()).flatten().flatten().map(|e| e.path()) {
        if is_cargo_target(&d) {
            found.push(d);
        } else if let Ok(inner) = fs::read_dir(&d) {
            found.extend(inner.flatten().map(|e| e.path()).filter(|p| is_cargo_target(p)));
        }
    }
    for p in places {
        for a in p.ancestors().take(5) {
            if is_cargo_target(&a.join("target")) {
                found.push(a.join("target"));
            }
            if a.join(".git").exists() {
                break;
            }
        }
    }
    found.sort();
    found.dedup();
    let mut out = vec![];
    for t in found {
        let project = t.parent().unwrap_or(&t);
        if building.iter().any(|b| b.starts_with(project) || b.starts_with(&t)) || locked(&t) {
            continue;
        }
        let verb = if dry_run { "would free" } else { "freed" };
        if now.saturating_sub(newest(&t, 4)) < CARGO_IDLE_S {
            let size = leftover_objects(&t, dry_run);
            if size >= 100 << 20 {
                out.push(format!(
                    "clean           {verb} {} — interrupted builds' leftovers in {}",
                    gb(size),
                    t.display()
                ));
            }
            continue;
        }
        let size = du(&t);
        if size < 100 << 20 || !dry_run && fs::remove_dir_all(&t).is_err() {
            continue;
        }
        out.push(format!("clean           {verb} {} — cargo build folder {}", gb(size), t.display()));
    }
    out
}

/// rustc writes each piece of a crate to `<profile>/deps/*.rcgu.o` and deletes it once linked, so
/// with no build running any left there are from builds that were stopped: 39,245 of them, 9.3 GB,
/// in one project's build folder in two hours of agents' builds being cut off. Bytes removed.
fn leftover_objects(t: &Path, dry_run: bool) -> u64 {
    let profiles = fs::read_dir(t).into_iter().flatten().flatten().map(|e| e.path());
    let deps = profiles.flat_map(|p| {
        let inner = fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path().join("deps"));
        std::iter::once(p.join("deps")).chain(inner)
    });
    let objects = deps.flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten());
    objects
        .filter(|e| e.file_name().to_string_lossy().ends_with(".rcgu.o"))
        .filter_map(|e| Some((e.metadata().ok()?.len(), e.path())))
        .filter(|(_, p)| dry_run || fs::remove_file(p).is_ok())
        .map(|(n, _)| n)
        .sum()
}

/// Latest change (epoch seconds) to `d` or anything `depth` levels inside: cargo writes its outputs
/// to `target/<profile>/deps`, `.fingerprint` and `incremental`, or one level deeper for a target triple.
fn newest(d: &Path, depth: u32) -> u64 {
    let own = fs::symlink_metadata(d)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    if depth == 0 {
        return own;
    }
    let inner = fs::read_dir(d).into_iter().flatten().flatten();
    inner
        .map(|e| newest(&e.path(), if e.file_type().is_ok_and(|t| t.is_dir()) { depth - 1 } else { 0 }))
        .fold(own, u64::max)
}

/// A cargo build holds `<profile>/.cargo-lock` while it runs, also one started from elsewhere with
/// CARGO_TARGET_DIR that hasn't written anything yet.
#[cfg(unix)]
fn locked(t: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let profiles = fs::read_dir(t).into_iter().flatten().flatten().map(|e| e.path());
    let locks = profiles.flat_map(|p| {
        let inner = fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path().join(".cargo-lock"));
        std::iter::once(p.join(".cargo-lock")).chain(inner)
    });
    locks.filter_map(|l| fs::File::open(l).ok()).any(|f| {
        // released when `f` closes
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) != 0 }
    })
}

// ponytail: Windows goes by the hour without writes; check its lock when someone cleans there
#[cfg(not(unix))]
fn locked(_: &Path) -> bool {
    false
}

fn run(tool: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(tool).args(args).env("PATH", tool_path()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Where developer tools live: the helper starts at login with launchd's PATH (/usr/bin:/bin:…),
/// which has no Homebrew, so `go` and `uv` were never found and their caches never cleared.
fn tool_path() -> String {
    tool_path_from(&std::env::var("PATH").unwrap_or_default(), &std::env::var("HOME").unwrap_or_default())
}

fn tool_path_from(path: &str, home: &str) -> String {
    let mut dirs: Vec<String> = path.split(':').map(str::to_string).collect();
    for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/local/go/bin"] {
        dirs.push(d.into());
    }
    for d in ["go/bin", ".local/bin", ".cargo/bin"] {
        dirs.push(format!("{home}/{d}"));
    }
    dirs.retain(|d| !d.is_empty());
    dirs.join(":")
}

/// One pass. `in_use`: folders a running process works in or names on its command line.
/// Returns log lines.
pub fn pass(r: &Rules, in_use: &[String], now: u64) -> Vec<String> {
    let mut out = vec![];
    for dir in &r.dirs {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for w in entries.flatten().map(|e| e.path()) {
            let Some(gitdir) = linked_gitdir(&w) else { continue };
            let idle = now.saturating_sub(last_git_activity(&gitdir));
            let busy = in_use.iter().any(|u| Path::new(u).starts_with(&w));
            if busy || r.caches_after_s == 0 || idle < r.caches_after_s {
                continue;
            }
            let (caches, others) = ignored(&w);
            for c in &caches {
                let p = w.join(c);
                let size = du(&p);
                if size == 0 {
                    continue;
                }
                if !r.dry_run && fs::remove_dir_all(&p).is_err() {
                    continue;
                }
                let verb = if r.dry_run { "would free" } else { "freed" };
                out.push(format!(
                    "clean           {verb} {} in {} — {c} (idle {}h)",
                    gb(size),
                    w.display(),
                    idle / 3600
                ));
            }
            if r.worktrees_after_s == 0 || idle < r.worktrees_after_s {
                continue;
            }
            if let Some(why) = keep_reason(&w, &others) {
                if r.dry_run {
                    out.push(format!("clean           keeps worktree {}: {why}", w.display()));
                }
                continue;
            }
            let size = du(&w);
            if r.dry_run {
                out.push(format!("clean           would remove worktree {} ({})", w.display(), gb(size)));
            } else if remove_worktree(&w, &gitdir) {
                out.push(format!(
                    "clean           removed worktree {} ({}, idle {} days; its commit is on a remote)",
                    w.display(),
                    gb(size),
                    idle / 86400
                ));
            }
        }
    }
    out
}

/// The path as git recorded it: Windows can hand out 8.3 short names (C:\\Users\\RUNNER~1), and
/// git doesn't match those to its worktree list.
fn real(w: &Path) -> String {
    let p = fs::canonicalize(w).map_or_else(|_| w.display().to_string(), |p| p.display().to_string());
    p.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(p)
}

/// `git worktree remove`, run from outside the worktree: Windows can't delete a folder that is
/// any program's current folder, git's own included.
fn remove_worktree(w: &Path, gitdir: &Path) -> bool {
    let common =
        fs::read_to_string(gitdir.join("commondir")).map_or_else(|_| gitdir.join("../.."), |c| gitdir.join(c.trim()));
    let Some(outside) = w.parent() else { return false };
    let o = Command::new("git")
        .arg("--git-dir")
        .arg(&common)
        .args(["worktree", "remove", &real(w)])
        .current_dir(outside)
        .output();
    o.is_ok_and(|o| o.status.success())
}

/// The gitdir of a linked worktree (a `.git` file, not a folder: never a main checkout).
fn linked_gitdir(w: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(w.join(".git")).ok()?;
    let gitdir = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
    gitdir.is_dir().then_some(gitdir)
}

/// Last checkout, commit, `git status` or add in this worktree (seconds since the epoch).
fn last_git_activity(gitdir: &Path) -> u64 {
    ["index", "HEAD", "logs/HEAD"]
        .iter()
        .filter_map(|f| fs::metadata(gitdir.join(f)).ok()?.modified().ok())
        .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .max()
        .unwrap_or(u64::MAX) // unknown: never idle
}

/// Ignored paths, split into rebuildable caches and everything else (`.env`, build output…).
fn ignored(w: &Path) -> (Vec<String>, Vec<String>) {
    let out = git(w, &["status", "--porcelain", "--ignored=matching"]).unwrap_or_default();
    // `--untracked-files=no` would hide ignored files too: a worktree with a .env looked empty
    out.lines()
        .filter_map(|l| l.strip_prefix("!! "))
        .map(|p| p.trim_end_matches('/').to_string())
        .partition(|p| is_cache(w, p))
}

fn keep_reason(w: &Path, others: &[String]) -> Option<String> {
    if let Some(f) = others.first() {
        return Some(format!("ignored files would be lost ({f})"));
    }
    match git(w, &["status", "--porcelain"]) {
        None => return Some("git status failed".into()),
        Some(s) if !s.trim().is_empty() => return Some("uncommitted changes".into()),
        _ => {}
    }
    let on_remote = git(w, &["for-each-ref", "--contains", "HEAD", "--count=1", "refs/remotes"]);
    if on_remote.is_none_or(|s| s.trim().is_empty()) {
        return Some("its commit isn't on a remote".into());
    }
    None
}

fn git(w: &Path, args: &[&str]) -> Option<String> {
    let o = Command::new("git").arg("-C").arg(w).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Bytes on disk under `p`, symlinks not followed.
fn du(p: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else { return 0 };
    if !m.is_dir() {
        return m.len();
    }
    fs::read_dir(p).map_or(0, |es| es.flatten().map(|e| du(&e.path())).sum())
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
}

/// Working folders and command-line paths of this user's processes.
pub fn in_use() -> Vec<String> {
    let mut seen = HashSet::new();
    for p in sys::procs(sys::uid()) {
        if let Some(c) = sys::cwd(p.pid) {
            seen.insert(c.to_string_lossy().into_owned());
        }
        if let Some((argv, _)) = sys::args_env(p.pid) {
            seen.extend(argv.into_iter().filter(|a| Path::new(a).is_absolute()));
        }
    }
    seen.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) {
        let o = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    #[test]
    fn tools_are_found_where_homebrew_and_go_put_them_even_from_a_bare_login_path() {
        let p = tool_path_from("/usr/bin:/bin:/usr/sbin:/sbin", "/Users/me"); // launchd's
        assert!(p.starts_with("/usr/bin:/bin:"), "{p}");
        assert!(p.split(':').any(|d| d == "/opt/homebrew/bin"), "{p}");
        assert!(p.split(':').any(|d| d == "/Users/me/go/bin"), "{p}");
    }

    #[cfg(unix)]
    #[test]
    fn a_nearly_full_disk_clears_a_big_tool_cache_with_the_tools_own_command_unless_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("nodoka-toolcache-{}", std::process::id()));
        let cache = base.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::File::create(cache.join("blob")).unwrap().set_len(2 << 30).unwrap(); // sparse: no real disk used
        let tool = base.join("gofake");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in env) echo {};; clean) rm -f {}/*;; esac\n",
            cache.display(),
            cache.display()
        );
        fs::write(&tool, script).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let t = tool.to_str().unwrap();
        let table: &[(&str, &[&str], &[&str])] = &[(t, &["env", "GOCACHE"], &["clean", "-cache"])];

        assert!(tool_caches_in(table, &["gofake".into()], false).is_empty(), "never while the tool runs");
        assert!(cache.join("blob").exists());
        let dry = tool_caches_in(table, &[], true);
        assert!(dry[0].contains("would clear 2.0 GB") && cache.join("blob").exists(), "{dry:?}");
        let freed_nothing: &[(&str, &[&str], &[&str])] = &[(t, &["env", "GOCACHE"], &["env", "GOCACHE"])];
        assert!(tool_caches_in(freed_nothing, &[], false).is_empty(), "nothing freed: nothing logged");
        let out = tool_caches_in(table, &[], false);
        assert!(out[0].contains("freed 2.0 GB — gofake's cache"), "{out:?}");
        assert!(!cache.join("blob").exists());
        assert!(tool_caches_in(table, &[], false).is_empty(), "under 1 GB: left alone");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_nearly_full_disk_clears_cargo_build_folders_in_the_cache_folders() {
        let root = std::env::temp_dir().join(format!("nodoka-cargo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let tag =
            "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
        let make = |rel: &str, tag: &str, bytes: u64| {
            let d = root.join(rel);
            fs::create_dir_all(d.join("debug")).unwrap();
            fs::write(d.join("CACHEDIR.TAG"), tag).unwrap();
            fs::File::create(d.join("debug/blob")).unwrap().set_len(bytes).unwrap(); // sparse
            d
        };
        let deep = make("tool/target-agent", tag, 2 << 30);
        let top = make("app-target", tag, 1 << 30);
        let small = make("tiny-target", tag, 1 << 20);
        let models = make("hub", "Signature: 8a477f597d28d172789f06886806bc55\n", 2 << 30);
        let roots = [root.clone(), root.join("missing")];
        let now = crate::sys::now();
        let later = now + CARGO_IDLE_S + 60;

        assert!(cargo_targets(&roots, &[], &[], now, false).is_empty(), "built under an hour ago: kept");
        let dry = cargo_targets(&roots, &[], &[], later, true);
        assert_eq!(dry.len(), 2, "{dry:?}");
        assert!(deep.exists() && top.exists());
        let out = cargo_targets(&roots, &[], &[], later, false);
        assert!(out.iter().any(|l| l.contains("freed 2.0 GB") && l.contains("target-agent")), "{out:?}");
        assert!(!deep.exists() && !top.exists(), "{out:?}");
        assert!(root.join("tool").exists(), "only the build folder goes");
        assert!(small.exists(), "under 100 MB: left alone");
        assert!(models.exists(), "a cache another tool marked is not cargo's");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_nearly_full_disk_clears_an_idle_projects_cargo_build_folder_but_never_one_in_use() {
        let root = std::env::temp_dir().join(format!("nodoka-cargoproj-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = |name: &str| {
            let p = root.join(name);
            fs::create_dir_all(p.join(".git")).unwrap();
            fs::create_dir_all(p.join("crates/core")).unwrap();
            fs::create_dir_all(p.join("target/debug/deps")).unwrap();
            fs::write(
                p.join("target/CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55\n# created by cargo.\n",
            )
            .unwrap();
            fs::File::create(p.join("target/debug/deps/libx.rlib")).unwrap().set_len(1 << 30).unwrap();
            fs::write(p.join("target/debug/.cargo-lock"), "").unwrap();
            p
        };
        let (idle, building, held) = (project("idle"), project("building"), project("held"));
        // where cargo ran: a workspace member, so the build folder is one level up
        let places: Vec<PathBuf> = [&idle, &building, &held].iter().map(|p| p.join("crates/core")).collect();
        let later = crate::sys::now() + CARGO_IDLE_S + 60;
        #[cfg(unix)]
        let lock = {
            use std::os::fd::AsRawFd;
            let f = fs::File::open(held.join("target/debug/.cargo-lock")).unwrap();
            assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
            f
        };
        let out = cargo_targets(&[], &places, &[building.join("crates/core")], later, false);
        assert!(!idle.join("target").exists(), "{out:?}");
        assert!(out.iter().any(|l| l.contains("freed 1.0 GB")), "{out:?}");
        assert!(idle.join("crates/core").exists(), "only the build folder goes");
        assert!(building.join("target").exists(), "cargo runs in that project");
        #[cfg(unix)]
        {
            assert!(held.join("target").exists(), "a build holds its lock");
            drop(lock);
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn only_test_databases_unused_for_three_days_are_picked() {
        for n in ["nepal_crm_test", "crm_test-3", "crm_test_r2", "crm_test6", "test", "backend_test_attest"] {
            assert!(is_test_db(n), "{n}");
        }
        for n in ["hrms_pentest2", "hrms_development", "latest_data", "contest", "postgres", "testing_db"] {
            assert!(!is_test_db(n), "{n}");
        }
        let base = std::env::temp_dir().join(format!("nodoka-testdbs-{}", std::process::id()));
        for oid in ["1", "2", "3"] {
            fs::create_dir_all(base.join(oid)).unwrap();
            fs::File::create(base.join(oid).join("16384")).unwrap().set_len(8 << 20).unwrap();
        }
        let later = crate::sys::now() + TEST_DB_IDLE_S + 60;
        let recent = std::time::UNIX_EPOCH + std::time::Duration::from_secs(later);
        fs::File::options().write(true).open(base.join("2/16384")).unwrap().set_modified(recent).unwrap();
        let dbs: Vec<(String, String)> =
            [("1", "app_test-1"), ("2", "app_test-2"), ("3", "app_development"), ("4", "app_test-4")]
                .iter()
                .map(|(o, n)| (o.to_string(), n.to_string()))
                .collect();
        let picked = idle_test_dbs(&dbs, &base, later);
        let names: Vec<&str> = picked.iter().map(|(n, _)| n.as_str()).collect();
        // 2 was just written to, 3 isn't a test database, 4's folder isn't here (another server)
        assert_eq!(names, ["app_test-1"]);
        assert!(picked[0].1 >= 8 << 20, "{picked:?}");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_recent_build_folder_loses_only_stopped_builds_leftovers_and_only_with_no_build_running() {
        let root = std::env::temp_dir().join(format!("nodoka-leftovers-{}", std::process::id()));
        let project = |name: &str| {
            let p = root.join(name);
            let deps = p.join("target/debug/deps");
            fs::create_dir_all(p.join(".git")).unwrap();
            fs::create_dir_all(&deps).unwrap();
            fs::write(
                p.join("target/CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55\n# created by cargo.\n",
            )
            .unwrap();
            fs::File::create(deps.join("libx.rlib")).unwrap().set_len(1 << 30).unwrap();
            fs::File::create(deps.join("x-0123456789abcdef.x.a1b2c3-cgu.0.rcgu.o"))
                .unwrap()
                .set_len(200 << 20)
                .unwrap();
            p
        };
        let (stopped, building) = (project("stopped"), project("building"));
        let o = |p: &Path| p.join("target/debug/deps/x-0123456789abcdef.x.a1b2c3-cgu.0.rcgu.o");
        let places = [stopped.clone(), building.clone()];
        let out = cargo_targets(&[], &places, std::slice::from_ref(&building), crate::sys::now(), false);
        assert!(!o(&stopped).exists(), "{out:?}");
        assert!(stopped.join("target/debug/deps/libx.rlib").exists(), "a recent build's output stays");
        assert!(out.iter().any(|l| l.contains("freed 0.2 GB — interrupted builds' leftovers")), "{out:?}");
        assert!(o(&building).exists(), "a running build's pieces stay");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_nearly_full_disk_clears_caches_after_an_hour_idle_not_a_day() {
        let day = 24 * 3600;
        assert_eq!(caches_after(day, Some(30 << 30)), day, "room left: the usual wait");
        assert_eq!(caches_after(day, Some(2 << 30)), 3600);
        assert_eq!(caches_after(600, Some(2 << 30)), 600, "never later than configured");
        assert_eq!(caches_after(0, Some(2 << 30)), 0, "off stays off");
        assert_eq!(caches_after(day, None), day, "unknown: the usual wait");
        assert!(sys::disk_free(&std::env::temp_dir()).is_some_and(|f| f > 0), "free space is readable here");
    }

    #[test]
    fn a_worktree_is_in_use_when_a_path_inside_it_is_whatever_the_separator() {
        let w = std::env::temp_dir().join("trees").join("app");
        let inside = w.join("src").to_string_lossy().replace('\\', "/");
        assert!(Path::new(&inside).starts_with(&w));
        assert!(
            !Path::new(&format!("{}-two/src", w.display())).starts_with(&w),
            "a sibling with a longer name isn't it"
        );
    }

    #[test]
    fn idle_worktrees_lose_their_caches_and_go_only_when_nothing_is_lost() {
        let base = std::env::temp_dir().join(format!("nodoka-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (repo, trees) = (base.join("repo"), base.join("trees"));
        fs::create_dir_all(&trees).unwrap();
        git_ok(&base, &["init", "-q", "--bare", "remote.git"]);
        git_ok(&base, &["init", "-q", "-b", "main", "repo"]);
        for kv in [["user.email", "t@t"], ["user.name", "t"], ["commit.gpgsign", "false"]] {
            git_ok(&repo, &["config", kv[0], kv[1]]);
        }
        fs::write(repo.join(".gitignore"), "node_modules/\n.env\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-qm", "one"]);
        git_ok(&repo, &["remote", "add", "origin", "../remote.git"]);
        git_ok(&repo, &["push", "-q", "origin", "main"]);
        // pushed: goes; unpushed commit: stays; has .env: stays; in use: untouched
        for name in ["pushed", "unpushed", "has-env", "in-use"] {
            git_ok(&repo, &["worktree", "add", "-q", &format!("../trees/{name}"), "-b", name, "main"]);
            let w = trees.join(name);
            fs::create_dir_all(w.join("node_modules/pkg")).unwrap();
            fs::write(w.join("node_modules/pkg/i.js"), "code").unwrap();
            match name {
                "unpushed" => {
                    fs::write(w.join("a"), "x").unwrap();
                    git_ok(&w, &["add", "a"]);
                    git_ok(&w, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "two"]);
                }
                "has-env" => fs::write(w.join(".env"), "SECRET=1").unwrap(),
                _ => {}
            }
        }
        let in_use = vec![trees.join("in-use").join("src").to_string_lossy().into_owned()];
        let rules =
            |dry_run| Rules { dirs: vec![trees.clone()], caches_after_s: 3600, worktrees_after_s: 86400, dry_run };
        let now = sys::now();

        assert!(pass(&rules(false), &in_use, now).is_empty(), "nothing is idle yet");
        let log = pass(&rules(true), &in_use, now + 2 * 86400);
        assert!(trees.join("pushed/node_modules").exists(), "a dry run deletes nothing: {log:?}");
        assert!(log.iter().any(|l| l.contains("would remove worktree") && l.contains("pushed")), "{log:?}");

        let log = pass(&rules(false), &in_use, now + 2 * 86400).join("\n");
        assert!(!trees.join("pushed").exists(), "clean, on the remote: removed\n{log}");
        for kept in ["unpushed", "has-env"] {
            assert!(trees.join(kept).join("a").exists() || trees.join(kept).exists(), "{kept} kept\n{log}");
            assert!(!trees.join(kept).join("node_modules").exists(), "{kept}: caches freed\n{log}");
        }
        assert!(trees.join("has-env/.env").exists(), "ignored files are never deleted");
        assert!(trees.join("in-use/node_modules/pkg/i.js").exists(), "in use: untouched");
        assert!(repo.join(".gitignore").exists(), "the main checkout is never touched");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_app_and_rust_build_output_counts_as_a_cache_but_other_build_folders_dont() {
        let base = std::env::temp_dir().join(format!("nodoka-mobile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (repo, trees) = (base.join("repo"), base.join("trees"));
        fs::create_dir_all(&trees).unwrap();
        git_ok(&base, &["init", "-q", "--bare", "remote.git"]);
        git_ok(&base, &["init", "-q", "-b", "main", "repo"]);
        for kv in [["user.email", "t@t"], ["user.name", "t"], ["commit.gpgsign", "false"]] {
            git_ok(&repo, &["config", kv[0], kv[1]]);
        }
        fs::write(repo.join(".gitignore"), "Pods/\nbuild/\n.cxx/\n.gradle/\ntarget/\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-qm", "one"]);
        git_ok(&repo, &["remote", "add", "origin", "../remote.git"]);
        git_ok(&repo, &["push", "-q", "origin", "main"]);
        let tag =
            "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
        for name in ["app", "other"] {
            git_ok(&repo, &["worktree", "add", "-q", &format!("../trees/{name}"), "-b", name, "main"]);
        }
        let app = trees.join("app");
        for d in ["ios/Pods/A", "android/app/build/out", "android/app/.cxx/x", "android/.gradle/8", "target/debug"] {
            fs::create_dir_all(app.join(d)).unwrap();
            fs::write(app.join(d).join("f"), "x").unwrap();
        }
        fs::write(app.join("target/CACHEDIR.TAG"), tag).unwrap();
        let other = trees.join("other");
        fs::create_dir_all(other.join("build")).unwrap();
        fs::write(other.join("build/report.pdf"), "x").unwrap();
        fs::create_dir_all(other.join("target")).unwrap();
        fs::write(other.join("target/notes"), "x").unwrap();

        let rules = Rules { dirs: vec![trees.clone()], caches_after_s: 3600, worktrees_after_s: 0, dry_run: false };
        let log = pass(&rules, &[], sys::now() + 2 * 86400).join("\n");
        for d in ["ios/Pods", "android/app/build", "android/app/.cxx", "android/.gradle", "target"] {
            assert!(!app.join(d).exists(), "{d} freed\n{log}");
        }
        assert!(other.join("build/report.pdf").exists(), "a build folder outside android/ is kept\n{log}");
        assert!(other.join("target/notes").exists(), "a target folder cargo didn't make is kept\n{log}");

        let rules = Rules { worktrees_after_s: 86400, ..rules };
        let log = pass(&rules, &[], sys::now() + 2 * 86400).join("\n");
        assert!(!app.exists(), "nothing left to lose: removed\n{log}");
        assert!(other.exists(), "its own ignored files keep it\n{log}");
        let _ = fs::remove_dir_all(&base);
    }
}
