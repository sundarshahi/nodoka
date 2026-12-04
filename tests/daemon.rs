//! End-to-end: a real daemon governing real processes. Each test uses its own NODOKA_HOME and
//! `--test <scope>`, so it only touches the fake jobs it starts — safe to run on a dev machine.

#![cfg(unix)] // ponytail: the end-to-end tests drive Unix processes; Windows runs the unit tests

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_nodoka");

struct Daemon {
    home: PathBuf,
    scope: String,
    child: Child,
}

impl Daemon {
    fn start(scope: &str, config: &str) -> Daemon {
        Daemon::start_env(scope, config, &[])
    }

    /// `env` pins what the daemon reads from the machine, e.g. NODOKA_PRESSURE or NODOKA_AVAIL_MB.
    fn start_env(scope: &str, config: &str, env: &[(&str, &str)]) -> Daemon {
        let home = std::env::temp_dir().join(format!("nodoka-it-{scope}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        // the CPU budget slices busy jobs; only the test about it turns it on (a later line wins)
        fs::write(home.join("config"), format!("agent_cpu_percent = 100\n{config}")).unwrap();
        let mut child = spawn_cmd(&home, scope);
        let child = child.envs(env.iter().copied()).spawn().unwrap();
        Daemon { home, scope: scope.into(), child }
    }

    /// Start a fake tool: `argv` is what the daemon sees, `mode` what it does.
    fn job(&self, argv: &[&str], mode: &str) -> Child {
        self.job_in(&std::env::temp_dir(), argv, mode)
    }

    fn job_in(&self, dir: &Path, argv: &[&str], mode: &str) -> Child {
        self.run(&fakejob(), dir, argv, mode)
    }

    /// A fake coding-agent session: the helper under the agent's program name (agents are found by it).
    fn agent(&self, name: &str, mode: &str) -> Child {
        let exe = self.home.join(name);
        fs::copy(fakejob(), &exe).unwrap();
        self.run(&exe, &std::env::temp_dir(), &[name], mode)
    }

    fn run(&self, exe: &Path, dir: &Path, argv: &[&str], mode: &str) -> Child {
        fake(&self.scope, exe, dir, argv, mode)
    }
}

/// A fake tool in `scope`, started with or without a daemon running.
fn fake(scope: &str, exe: &Path, dir: &Path, argv: &[&str], mode: &str) -> Child {
    {
        let mut c = Command::new(exe);
        c.current_dir(dir).arg0(argv[0]).args(&argv[1..]).env("NODOKA_TEST", scope).env("FAKEJOB", mode);
        c.env("FAKEJOB_BIN", fakejob());
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        unsafe {
            c.pre_exec(|| {
                libc::setsid(); // no controlling terminal, like a coding agent's shell
                Ok(())
            });
        }
        c.spawn().unwrap()
    }
}

impl Daemon {
    /// Stop it the normal way (SIGTERM, like an update) and start it again with the same home.
    fn restart_env(&mut self, env: &[(&str, &str)]) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
        self.child = spawn_cmd(&self.home, &self.scope).envs(env.iter().copied()).spawn().unwrap();
    }

    fn cli(&self, args: &[&str]) {
        let ok = Command::new(BIN)
            .args(args)
            .env("NODOKA_HOME", &self.home)
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "nodoka {args:?} failed");
    }

    fn status(&self) -> String {
        fs::read_to_string(self.home.join("status")).unwrap_or_default()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.home.join("log")).unwrap_or_default()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// `cargo test` builds examples, `cargo test --test daemon` doesn't: build the helper if needed.
fn fakejob() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let path = Path::new(BIN).parent().unwrap().join("examples/fakejob");
            if !path.exists() {
                let ok = Command::new(env!("CARGO"))
                    .args(["build", "--example", "fakejob"])
                    .current_dir(env!("CARGO_MANIFEST_DIR"))
                    .status()
                    .unwrap()
                    .success();
                assert!(ok, "could not build the fakejob example");
            }
            path
        })
        .clone()
}

fn spawn_daemon(home: &Path, scope: &str) -> Child {
    spawn_cmd(home, scope).spawn().unwrap()
}

fn spawn_cmd(home: &Path, scope: &str) -> Command {
    let mut c = Command::new(BIN);
    c.args(["daemon", "--test", scope])
        .env("NODOKA_HOME", home)
        .env("NODOKA_PRESSURE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

struct Job(Child);
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0.id() as i32, libc::SIGCONT) };
        for c in children(self.0.id() as i32) {
            unsafe { libc::kill(c, libc::SIGKILL) };
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
fn state(pid: i32) -> Option<char> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    s[s.rfind(')')? + 1..].split_whitespace().next()?.chars().next()
}

#[cfg(target_os = "linux")]
fn children(pid: i32) -> Vec<i32> {
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&p| {
            fs::read_to_string(format!("/proc/{p}/stat"))
                .ok()
                .and_then(|s| s[s.rfind(')')? + 1..].split_whitespace().nth(1)?.parse::<i32>().ok())
                == Some(pid)
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn state(pid: i32) -> Option<char> {
    let out = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().chars().next()
}

#[cfg(target_os = "macos")]
fn children(pid: i32) -> Vec<i32> {
    let out = Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect()
}

fn stopped(pid: i32) -> bool {
    state(pid) == Some('T')
}

fn eventually(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    f()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

const NEXT_BUILD: &[&str] = &["node", "/app/node_modules/next/dist/bin/next", "build"];

#[test]
fn a_fake_jobs_busy_child_stops_when_the_job_is_killed() {
    // A leftover busy child once spun two cores for 36 hours after its job was killed.
    let mut job = Command::new(fakejob()).env("FAKEJOB", "burn").stdout(Stdio::null()).spawn().unwrap();
    let pid = job.id() as i32;
    let mut kids = Vec::new();
    assert!(
        eventually(5, || {
            kids = children(pid);
            !kids.is_empty()
        }),
        "no busy child started"
    );
    job.kill().unwrap();
    job.wait().unwrap();
    let gone = |c: i32| unsafe { libc::kill(c, 0) } != 0;
    let ok = eventually(5, || kids.iter().all(|&c| gone(c)));
    kids.iter().for_each(|&c| unsafe {
        libc::kill(c, libc::SIGKILL);
    });
    assert!(ok, "the busy child outlived its job");
}

#[test]
fn agent_work_over_its_cpu_share_runs_in_slices_but_tests_never_do() {
    let d = Daemon::start("share", "agent_cpu_percent = 1\nheavy_jobs = 4\n");
    let build = Job(d.job(&["go", "build", "./..."], "burn"));
    let test = Job(d.job(&["node", "/x/node_modules/vitest/vitest.mjs", "run"], "burn"));
    let (b, t) = (build.0.id() as i32, test.0.id() as i32);
    assert!(eventually(10, || d.log().contains("share cpu")), "never held back:\n{}", d.log());
    let (mut b_stopped, mut b_ran, mut t_stopped) = (false, false, false);
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        (b_stopped, b_ran, t_stopped) = (b_stopped || stopped(b), b_ran || !stopped(b), t_stopped || stopped(t));
        std::thread::sleep(Duration::from_millis(20));
    }
    let ledger = fs::read_to_string(d.home.join("paused")).unwrap_or_default();
    assert!(b_stopped && b_ran, "the build should run in slices (stopped: {b_stopped}, ran: {b_ran})");
    assert!(!t_stopped, "a test run was paused");
    assert!(ledger.lines().any(|l| l.starts_with(&format!("{b} "))), "slices must be in the crash ledger: {ledger}");
    assert!(d.status().contains("agent work held to"), "{}", d.status());
}

#[test]
fn a_busy_process_left_without_a_parent_gets_lower_priority() {
    let d = Daemon::start("leftover", "leftover_busy_seconds = 3\n");
    // `sh` exits right away, leaving the busy job with no parent (it gives up on its own after 60s)
    let out = Command::new("sh")
        .args(["-c", r#""$1" >/dev/null 2>&1 & echo $!"#, "sh", fakejob().to_str().unwrap()])
        .env("NODOKA_TEST", "leftover")
        .env("FAKEJOB", "leftover")
        .output()
        .unwrap();
    let orphan: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    let parented = Job(d.job(&["node", "worker.js"], "burn")); // just as busy, but its parent is alive
    let nice = |p: i32| unsafe { libc::getpriority(libc::PRIO_PROCESS as _, p as libc::id_t) };
    // judged by the log: a real nodoka on this machine may have lowered this test run's priority already
    let flagged = eventually(25, || d.log().contains(&format!("leftover pid {orphan} ")));
    // the status file is rewritten at the end of the tick that logged it
    let listed = eventually(3, || d.status().contains(&format!("{orphan}  leftover busy")));
    let (log, status, orphan_nice) = (d.log(), d.status(), nice(orphan));
    unsafe { libc::kill(orphan, libc::SIGKILL) };
    assert!(flagged, "the leftover wasn't noticed; log:\n{log}");
    assert!(orphan_nice >= 10, "the leftover kept its priority ({orphan_nice})");
    assert!(listed, "{status}");
    assert!(!log.contains(&format!("pid {} ", parented.0.id())), "a busy process whose parent is alive was touched");
}

#[test]
fn test_helpers_stop_when_the_test_run_that_started_them_dies() {
    // `sh` stands in for a killed `cargo test`: it starts a test daemon and a busy job, then exits.
    let home = std::env::temp_dir().join(format!("nodoka-orphan-{}", std::process::id()));
    let out = Command::new("sh")
        .args([
            "-c",
            r#""$1" daemon --test orphan >/dev/null 2>&1 & echo $!; FAKEJOB=burn "$2" >/dev/null 2>&1 & echo $!; sleep 1"#,
            "sh",
        ])
        .args([BIN, fakejob().to_str().unwrap()])
        .env("NODOKA_HOME", &home)
        .output()
        .unwrap();
    let mut pids: Vec<i32> =
        String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect();
    assert_eq!(pids.len(), 2, "could not start the helpers");
    pids.extend(children(pids[1])); // the busy child too, so even a failing run leaves nothing behind
    let gone = |p: i32| unsafe { libc::kill(p, 0) } != 0;
    let ok = eventually(5, || pids.iter().all(|&p| gone(p)));
    let alive: Vec<i32> = pids.iter().copied().filter(|&p| !gone(p)).collect();
    pids.iter().for_each(|&p| unsafe {
        libc::kill(p, libc::SIGKILL);
    });
    let _ = fs::remove_dir_all(&home);
    assert!(ok, "test helpers outlived the test run that started them: {alive:?} of [daemon, job, children] {pids:?}");
}

#[test]
fn extra_builds_wait_their_turn_then_run() {
    let d = Daemon::start("queue", "heavy_jobs = 1\nmax_wait_seconds = 300\n");
    let a = Job(d.job(NEXT_BUILD, "burn"));
    let a_pid = a.0.id() as i32;
    assert!(
        eventually(10, || d.status().contains(&a_pid.to_string())),
        "daemon never saw the first build:\n{}",
        d.status()
    );
    let b = Job(d.job(&["ruby", "bin/rails", "assets:precompile"], "burn"));
    let b_pid = b.0.id() as i32;
    assert!(eventually(10, || stopped(b_pid)), "second build was not queued:\n{}\n{}", d.status(), d.log());
    assert!(!stopped(a_pid), "the first build must keep running");
    assert!(eventually(5, || children(b_pid).iter().all(|&c| stopped(c))), "the queued build's worker kept running");
    // the status is written at the end of the second the pause happened in
    assert!(eventually(3, || d.status().contains("waiting for a slot")), "{}", d.status());
    drop(a); // first build finishes → the queued one starts
    assert!(eventually(10, || !stopped(b_pid)), "queued build never started:\n{}", d.log());
    // the build and its worker are resumed one after the other: give the worker its moment
    assert!(eventually(5, || children(b_pid).iter().all(|&c| !stopped(c))), "the worker stayed paused");
}

#[test]
fn idle_server_sleeps_and_the_next_request_wakes_it() {
    let d = Daemon::start("idle", "idle_sleep_seconds = 2\n");
    let port = free_port();
    let s = Job(
        // opens its port 2s after starting: nodoka's first look finds no port (missed on a slow CI runner)
        d.job(
            &["node", "/app/node_modules/vite/bin/vite.js", "--port", &port.to_string()],
            &format!("serve:{port}:2000"),
        ),
    );
    let pid = s.0.id() as i32;
    assert!(eventually(15, || stopped(pid)), "idle server never went to sleep:\n{}\n{}", d.status(), d.log());
    let started = Instant::now();
    let mut conn =
        TcpStream::connect(("127.0.0.1", port)).expect("the kernel accepts the connection while the server sleeps");
    conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    conn.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    let mut reply = String::new();
    conn.read_to_string(&mut reply).expect("the sleeping server woke up and answered");
    assert_eq!(reply, "ok\n");
    assert!(started.elapsed() < Duration::from_secs(5), "wake took {:?}", started.elapsed());
    assert!(!stopped(pid));
}

#[test]
fn saving_a_project_file_wakes_a_sleeping_server_but_dependency_changes_dont() {
    let d = Daemon::start("edit", "idle_sleep_seconds = 2\n");
    let project = d.home.join("app");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(project.join("node_modules/react")).unwrap();
    let port = free_port();
    let argv = ["node", "/app/node_modules/vite/bin/vite.js", "--port", &port.to_string()];
    let s = Job(d.job_in(&project, &argv, &format!("serve:{port}")));
    let pid = s.0.id() as i32;
    assert!(eventually(15, || stopped(pid)), "idle server never went to sleep:\n{}", d.log());
    std::thread::sleep(Duration::from_secs(1));
    fs::write(project.join("node_modules/react/index.js"), "x").unwrap();
    std::thread::sleep(Duration::from_secs(3));
    assert!(!d.log().contains("resume"), "a change inside node_modules woke the server:\n{}", d.log());
    let saved = Instant::now();
    fs::write(project.join("src/App.tsx"), "export default 1").unwrap();
    assert!(eventually(5, || !stopped(pid)), "saving a source file did not wake the server:\n{}", d.log());
    assert!(saved.elapsed() < Duration::from_secs(3), "wake took {:?}", saved.elapsed());
}

#[test]
fn a_watcher_without_a_port_never_sleeps() {
    let d = Daemon::start("watcher", "idle_sleep_seconds = 1\n");
    let w = Job(d.job(&["node", "/app/node_modules/typescript/bin/tsc", "--watch"], "idle"));
    let pid = w.0.id() as i32;
    assert!(eventually(10, || d.status().contains(&pid.to_string())));
    std::thread::sleep(Duration::from_secs(4));
    assert!(!stopped(pid), "nothing could wake a watcher with no port, so it must stay awake");
}

#[test]
fn a_crashed_daemon_resumes_what_it_paused_on_restart() {
    let mut d = Daemon::start("crash", "heavy_jobs = 1\nmax_wait_seconds = 300\n");
    let a = Job(d.job(NEXT_BUILD, "burn"));
    assert!(eventually(10, || d.status().contains(&a.0.id().to_string())));
    let b = Job(d.job(&["go", "build", "./..."], "burn"));
    let b_pid = b.0.id() as i32;
    assert!(eventually(10, || stopped(b_pid)));
    unsafe { libc::kill(d.child.id() as i32, libc::SIGKILL) };
    let _ = d.child.wait();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(stopped(b_pid), "a killed daemon can't resume anything by itself");
    d.child = spawn_daemon(&d.home, &d.scope);
    // on restart it first resumes everything in its ledger; the job is then queued again only
    // because the first build still runs — so check it ran at least once in between
    assert!(eventually(10, || d.log().matches("started:").count() == 2), "{}", d.log());
    drop(a);
    assert!(eventually(10, || !stopped(b_pid)), "{}", d.log());
}

#[test]
fn turning_nodoka_off_resumes_everything() {
    let d = Daemon::start("off", "heavy_jobs = 1\nmax_wait_seconds = 300\n");
    let a = Job(d.job(NEXT_BUILD, "burn"));
    assert!(eventually(10, || d.status().contains(&a.0.id().to_string())));
    let b = Job(d.job(&["cargo", "build", "--release"], "burn"));
    let b_pid = b.0.id() as i32;
    assert!(eventually(10, || stopped(b_pid)));
    d.cli(&["off"]);
    assert!(eventually(10, || !stopped(b_pid)), "{}", d.log());
    assert!(eventually(10, || d.status().contains("off")));
    d.cli(&["on"]);
}

#[test]
fn unknown_programs_are_never_touched() {
    let d = Daemon::start("unknown", "heavy_jobs = 1\nidle_sleep_seconds = 1\n");
    let a = Job(d.job(NEXT_BUILD, "burn"));
    assert!(eventually(10, || d.status().contains(&a.0.id().to_string())));
    let port = free_port();
    let u = Job(d.job(&["node", "my-app.js"], &format!("serve:{port}")));
    std::thread::sleep(Duration::from_secs(5));
    assert!(!stopped(u.0.id() as i32));
    assert!(!d.status().contains(&u.0.id().to_string()));
}

#[test]
fn a_type_check_that_needed_more_memory_than_is_free_waits_before_it_starts_next_time() {
    // memory is short (warn) and 50 MB is free; the fake type check holds 200 MB
    let d = Daemon::start_env("memwait", "", &[("NODOKA_PRESSURE", "2"), ("NODOKA_AVAIL_MB", "50")]);
    let base = std::env::temp_dir().join(format!("nodoka-memwait-{}", std::process::id()));
    let (here, there) = (base.join("here"), base.join("there"));
    fs::create_dir_all(&here).unwrap();
    fs::create_dir_all(&there).unwrap();
    let tsc = ["node", "/app/node_modules/typescript/bin/tsc", "--noEmit"];
    let mem_mb = |pid: u32| -> u64 {
        let status = d.status();
        let Some(line) = status.lines().find(|l| l.trim_start().starts_with(&format!("{pid} "))) else { return 0 };
        let w: Vec<&str> = line.split_whitespace().collect();
        w.windows(2).find(|p| p[1] == "MB" || p[1] == "GB").map_or(0, |p| {
            let v: f64 = p[0].parse().unwrap_or(0.0);
            (if p[1] == "GB" { v * 1024.0 } else { v }) as u64
        })
    };

    // first run here: nothing to go on, so it runs; nodoka notes it needed ~200 MB
    let first = Job(d.job_in(&here, &tsc, "hold:200"));
    let pid = first.0.id();
    assert!(eventually(15, || mem_mb(pid) >= 150), "the first run never showed its memory:\n{}", d.status());
    assert!(!stopped(pid as i32), "a run with no record must not wait");
    drop(first);
    assert!(eventually(5, || mem_mb(pid) == 0 && !d.status().contains(&format!("{pid} "))));

    // next run here: it waits before it starts, while it holds next to nothing
    let second = Job(d.job_in(&here, &tsc, "hold:200"));
    let pid2 = second.0.id() as i32;
    assert!(eventually(8, || stopped(pid2) && d.status().contains("waiting for memory")), "{}", d.status());
    assert!(d.log().contains("last time"), "{}", d.log());

    // the same program in a new folder (an agent's new worktree) needs about the same: it waits too
    let other = Job(d.job_in(&there, &tsc, "idle"));
    let pid3 = other.0.id() as i32;
    assert!(eventually(8, || stopped(pid3)), "a new worktree's type check started unchecked:\n{}", d.status());
    // a program never seen anywhere has nothing to go on: it runs
    let fresh = Job(d.job_in(&there, &["node", "/app/node_modules/vite/bin/vite.js", "build"], "idle"));
    std::thread::sleep(Duration::from_secs(3));
    assert!(!stopped(fresh.0.id() as i32), "never seen: it runs");
    drop((second, other, fresh));
    let _ = fs::remove_dir_all(&base);
}

/// Scheduling state that shows the slow lane: macOS's scheduler priority (31 normal, 4 background),
/// Linux's disk-priority class (0 default, 3 idle).
#[cfg(target_os = "macos")]
fn lane(pid: i32) -> i32 {
    let out = Command::new("ps").args(["-o", "pri=", "-p", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(-1)
}
#[cfg(target_os = "macos")]
const SLOW: i32 = 4;

#[cfg(target_os = "linux")]
fn lane(pid: i32) -> i32 {
    (unsafe { libc::syscall(libc::SYS_ioprio_get, 1 as libc::c_long, pid as libc::c_long) } >> 13) as i32
}
#[cfg(target_os = "linux")]
const SLOW: i32 = 3;

#[test]
fn critical_memory_puts_a_busy_build_in_the_slow_lane_without_pausing_it() {
    // already running when memory goes critical: a build that starts at critical waits before it starts
    let argv = ["node", "/app/node_modules/next/dist/bin/next", "build"];
    let build = Job(fake("slowlane", &fakejob(), &std::env::temp_dir(), &argv, "burn"));
    std::thread::sleep(Duration::from_millis(300));
    let d = Daemon::start_env("slowlane", "", &[("NODOKA_PRESSURE", "4")]);
    let pid = build.0.id() as i32;
    let worker = || children(pid).first().copied();
    let slowed = eventually(15, || lane(pid) == SLOW && worker().is_some_and(|w| lane(w) == SLOW));
    assert!(slowed, "not slowed: {} {:?}\n{}", lane(pid), worker().map(lane), d.log());
    for _ in 0..6 {
        assert!(!stopped(pid), "a build is never paused for memory by default");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(d.status().contains("running, slow lane"), "{}", d.status());
    let ledger = fs::read_to_string(d.home.join("paused")).unwrap_or_default();
    assert!(ledger.contains(&format!("{pid} ")), "not in the crash ledger: {ledger}");
    // stopping the helper gives the build its full speed back
    unsafe { libc::kill(d.child.id() as i32, libc::SIGTERM) };
    assert!(eventually(5, || lane(pid) != SLOW), "still slow after the helper stopped");
}

#[test]
fn an_agents_test_run_that_sits_idle_is_asked_to_exit_but_an_idle_browser_is_not() {
    let d = Daemon::start("hungtest", "stop_idle_tests_seconds = 3");
    let mut jest = Job(d.job(&["node", "/app/node_modules/.bin/jest", "--silent"], "idle"));
    let mut browser = Job(d.job(&["/opt/chrome/chrome-headless-shell", "--headless", "--no-sandbox"], "idle"));
    let exited = eventually(15, || jest.0.try_wait().ok().flatten().is_some());
    assert!(exited, "the idle test run is still running:\n{}", d.log());
    assert!(d.log().contains("stop "), "{}", d.log());
    std::thread::sleep(Duration::from_secs(2));
    assert!(browser.0.try_wait().unwrap().is_none(), "the idle browser was stopped:\n{}", d.log());
}

#[test]
fn an_agents_test_run_waits_at_the_gate_while_two_run_and_memory_is_short() {
    let d = Daemon::start_env("gate", "max_wait_seconds = 60", &[("NODOKA_PRESSURE", "4")]);
    let run = |n| ["node", "/app/node_modules/.bin/vitest", "run", n];
    let a = Job(d.job(&run("a"), "idle"));
    let _b = Job(d.job(&run("b"), "idle"));
    let c = Job(d.job(&run("c"), "idle"));
    // what the Node and Ruby startup hook does once the helper says memory is short
    let short = eventually(10, || fs::read_to_string(d.home.join("pressure")).is_ok_and(|s| s.trim() == "4"));
    assert!(short, "the hooks aren't told memory is short:\n{}", d.log());
    let gate = d.home.join("gate");
    fs::create_dir_all(&gate).unwrap();
    let (file, stray) = (gate.join(c.0.id().to_string()), gate.join("999999"));
    fs::write(&file, "").unwrap();
    fs::write(&stray, "").unwrap();
    assert!(eventually(10, || d.status().contains("waiting for a test slot")), "{}\n{}", d.status(), d.log());
    std::thread::sleep(Duration::from_secs(3));
    assert!(file.exists(), "let go while two test runs were going:\n{}", d.log());
    assert!(!stray.exists(), "a gate file no test run holds is left behind");
    assert!(!stopped(c.0.id() as i32), "a waiting test run is never paused");
    drop(a); // one finishes: the waiting one goes
    assert!(eventually(10, || !file.exists()), "still waiting after a test run finished:\n{}", d.log());
    assert!(d.log().contains("for a test slot"), "{}", d.log());
}

#[test]
fn a_freezing_machine_pauses_even_a_slowed_build() {
    // already running when the freeze starts: a build that starts while memory is critical waits
    // before it starts instead
    let argv = ["node", "/app/node_modules/next/dist/bin/next", "build"];
    let build = Job(fake("freeze", &fakejob(), &std::env::temp_dir(), &argv, "burn"));
    std::thread::sleep(Duration::from_millis(300));
    let env = [("NODOKA_PRESSURE", "4"), ("NODOKA_FREEZING", "1")];
    let d = Daemon::start_env("freeze", "", &env);
    let pid = build.0.id() as i32;
    let paused = eventually(20, || d.status().contains("paused: low memory"));
    assert!(paused, "not paused for memory:\n{}\n{}", d.status(), d.log());
    assert!(stopped(pid));
}

#[test]
fn memory_full_with_no_build_running_names_the_biggest_apps_once() {
    let d = Daemon::start_env("fullmem", "notify_after_seconds = 2", &[("NODOKA_PRESSURE", "4")]);
    let mut app = Job(d.job(&["bigapp"], "hold:400"));
    let mut build = Job(d.job(NEXT_BUILD, "burn"));
    std::thread::sleep(Duration::from_secs(6));
    assert!(!d.log().contains("memory is full"), "a build is running: nodoka handles that\n{}", d.log());
    build.0.kill().ok();
    build.0.wait().ok();
    let noticed = eventually(20, || d.log().contains("notice          memory is full:"));
    assert!(noticed, "no notice:\n{}", d.log());
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(d.log().matches("memory is full").count(), 1, "at most once an hour:\n{}", d.log());
    app.0.kill().ok();
}

#[test]
fn an_agent_session_idle_too_long_is_closed_while_memory_is_short_but_a_working_one_is_not() {
    let d = Daemon::start_env("agents", "close_idle_agents_after_seconds = 3", &[("NODOKA_PRESSURE", "2")]);
    let mut idle = Job(d.agent("claude", "idle"));
    let mut working = Job(d.agent("codex", "burn"));
    let closed = eventually(20, || idle.0.try_wait().ok().flatten().is_some());
    assert!(closed, "the idle session is still running:\n{}", d.log());
    assert!(d.log().contains(&format!("agent session pid {}", idle.0.id())), "{}", d.log());
    std::thread::sleep(Duration::from_secs(6));
    assert!(working.0.try_wait().unwrap().is_none(), "the working session was closed:\n{}", d.log());
    assert!(!d.log().contains(&format!("agent session pid {}", working.0.id())), "{}", d.log());
}

#[test]
fn heavy_work_no_rule_knows_is_found_when_an_agent_starts_it() {
    let d = Daemon::start_env(
        "norule",
        "",
        &[("NODOKA_PRESSURE", "4"), ("NODOKA_HEAVY_WINDOW", "6"), ("NODOKA_HEAVY_CORES", "0.3")],
    );
    let _agent = Job(d.agent("claude", "agent"));
    let found = eventually(40, || d.log().contains("found           build pid"));
    assert!(found, "the busy java wasn't found:\n{}", d.log());
    let log = d.log();
    assert!(log.contains("tiles.jar"), "{log}");
    assert!(!log.contains("light.py"), "an idle program is left alone:\n{log}");
    let slowed = eventually(15, || d.log().contains("slow lane       build pid"));
    assert!(slowed, "found work is handled like a build:\n{}", d.log());
    assert!(!d.log().contains("pause "), "it was already running: never queued like a new start\n{}", d.log());
}

#[test]
fn an_idle_agent_session_with_a_wait_loop_left_under_it_is_still_closed() {
    let d = Daemon::start_env("agentloop", "close_idle_agents_after_seconds = 3", &[("NODOKA_PRESSURE", "2")]);
    let mut idle = Job(d.agent("claude", "waitloop"));
    let closed = eventually(25, || idle.0.try_wait().ok().flatten().is_some());
    assert!(closed, "a new `sleep` every second kept it looking busy:\n{}", d.log());
}

#[test]
fn a_long_agent_test_run_is_judged_by_its_real_age_after_nodoka_restarts() {
    let argv = ["node", "/app/node_modules/.bin/jest", "--maxWorkers=4"];
    let mut jest = Job(fake("longtest", &fakejob(), &std::env::temp_dir(), &argv, "burn"));
    std::thread::sleep(Duration::from_secs(6));
    let d = Daemon::start_env("longtest", "stop_long_tests_seconds = 5", &[("NODOKA_PRESSURE", "4")]);
    let stopped = eventually(3, || jest.0.try_wait().ok().flatten().is_some());
    assert!(stopped, "a 6 s old run counted as new:\n{}", d.log());
}

#[test]
fn a_build_paused_for_memory_stays_paused_across_a_restart() {
    let argv = ["node", "/app/node_modules/next/dist/bin/next", "build"];
    let build = Job(fake("restart", &fakejob(), &std::env::temp_dir(), &argv, "burn"));
    let other =
        Job(fake("restart", &fakejob(), &std::env::temp_dir(), &["node", "/app/node_modules/.bin/vite"], "burn"));
    std::thread::sleep(Duration::from_millis(300));
    let freeze = [("NODOKA_PRESSURE", "4"), ("NODOKA_FREEZING", "1")];
    let mut d = Daemon::start_env("restart", "", &freeze);
    let pid = build.0.id() as i32;
    assert!(eventually(20, || d.status().contains("paused: low memory")), "{}\n{}", d.status(), d.log());
    // memory calm again, but no room for it yet: the new helper must take it over, not let it go
    d.restart_env(&[("NODOKA_PRESSURE", "1"), ("NODOKA_AVAIL_MB", "0")]);
    std::thread::sleep(Duration::from_secs(3));
    assert!(stopped(pid), "the restart resumed it:\n{}", d.log());
    assert!(d.status().contains("paused: low memory"), "not taken over:\n{}\n{}", d.status(), d.log());
    assert!(!stopped(other.0.id() as i32), "a dev server is never held");
}

#[test]
fn output_into_a_reader_that_stopped_reading_ends_quietly() {
    let mut c = Command::new(BIN).arg("help").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(c.stdout.take()); // like `| head` that already quit
    let out = c.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "{err}");
}
