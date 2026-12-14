//! Runtime leases protect even a clean, already merged worktree, including
//! when a session started after the UI's last status snapshot. Only the
//! session holding one may remove its worktree, from inside it, and a lease
//! its exited Cindy stopped refreshing no longer counts.

use multibox_core::git;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn sh(dir: &Path, args: &[&str]) -> String {
    git::output(dir, args).unwrap_or_else(|err| panic!("git {args:?}: {err}"))
}

struct Fixture {
    _temp: TempDir,
    main: PathBuf,
    task: PathBuf,
    app_data: PathBuf,
    lease: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let main = temp.path().join("main");
        let task = temp.path().join("task");
        let app_data = temp.path().join("app-data");
        fs::create_dir(&main).unwrap();
        sh(&main, &["init", "-q", "-b", "trunk"]);
        sh(&main, &["config", "user.email", "test@example.com"]);
        sh(&main, &["config", "user.name", "test"]);
        fs::write(main.join("README.md"), "initial\n").unwrap();
        sh(&main, &["add", "."]);
        sh(&main, &["commit", "-qm", "initial"]);
        sh(
            &main,
            &["worktree", "add", "-qb", "task", task.to_str().unwrap()],
        );
        let lease = app_data
            .join("CindyGlobal-dev2-dev/worktree-runtime-leases")
            .join(format!("{}-{}.json", std::process::id(), "a".repeat(64)));
        fs::create_dir_all(lease.parent().unwrap()).unwrap();
        Self {
            _temp: temp,
            main,
            task,
            app_data,
            lease,
        }
    }

    /// A lease held by this test process, which starts every command it runs.
    fn occupy(&self) {
        self.occupy_as(std::process::id(), None);
    }

    fn occupy_as(&self, pid: u32, heartbeat_ms: Option<u64>) {
        let mut lease = json!({ "version": 1, "pid": pid, "path": self.task });
        if let Some(heartbeat) = heartbeat_ms {
            lease["heartbeatMs"] = heartbeat.into();
        }
        fs::write(&self.lease, lease.to_string()).unwrap();
    }

    /// Ages the lease as if its owner had stopped refreshing it an hour ago.
    fn age_lease(&self) {
        fs::File::options()
            .write(true)
            .open(&self.lease)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.main, args)
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        // The child has its own profile environment; parallel tests and the
        // real Cindy profile are never changed.
        let mut command = Command::new(env!("CARGO_BIN_EXE_git-multibox"));
        command
            .current_dir(dir)
            .args(args)
            .env("APPDATA", &self.app_data)
            .env("XDG_CONFIG_HOME", &self.app_data)
            .env(
                "XDT_USER_DATA_DIR",
                self.app_data.join("CindyGlobal-dev2-dev"),
            )
            .env_remove("CINDY_HOST_DATA_DIR");
        #[cfg(target_os = "macos")]
        command.env("HOME", &self.app_data);
        command.output().unwrap()
    }

    fn assert_refused(&self, args: &[&str]) {
        self.assert_refused_in(&self.main, args, "Cindy session");
    }

    fn assert_refused_in(&self, dir: &Path, args: &[&str], reason: &str) {
        let before = sh(&self.main, &["rev-parse", "HEAD"]);
        let output = self.run_in(dir, args);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {error}");
        assert!(error.contains(reason), "{args:?}: {error}");
        assert!(self.task.join("README.md").is_file());
        assert_eq!(sh(&self.main, &["rev-parse", "HEAD"]), before);
        assert!(
            !sh(&self.main, &["branch", "--list", "task"])
                .trim()
                .is_empty()
        );
        assert!(
            git::worktrees(&self.main)
                .unwrap()
                .iter()
                .any(|entry| entry.path.file_name() == Some("task".as_ref()))
        );
        assert!(
            !self
                .task
                .parent()
                .unwrap()
                .read_dir()
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".multibox-trash-"))
        );
    }

    fn assert_removed(&self, output: &Output) {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!self.task.exists());
        assert!(
            !git::worktrees(&self.main)
                .unwrap()
                .iter()
                .any(|entry| entry.path.file_name() == Some("task".as_ref()))
        );
    }
}

/// A process that keeps running in `dir`, holding it as its working directory.
fn keep_running_in(dir: &Path, seconds: u32) -> Child {
    let mut command = if cfg!(windows) {
        let mut ping = Command::new("ping");
        ping.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"]);
        ping
    } else {
        let mut sleep = Command::new("sleep");
        sleep.arg(seconds.to_string());
        sleep
    };
    command
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// The pid of a process that has already exited.
fn exited_pid() -> u32 {
    let mut child = Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[cfg(windows)]
fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn clean_merged_worktree_cannot_be_removed_while_cindy_uses_it() {
    let fixture = Fixture::new();
    assert!(sh(&fixture.task, &["status", "--porcelain"]).is_empty());
    fixture.occupy();
    fixture.assert_refused(&["remove", "--wait", "../task"]);
    fixture.assert_refused(&["finish", "--wait", "../task"]);
    // Stopping one task releases its lease; normal cleanup works again.
    fs::remove_file(&fixture.lease).unwrap();
    let output = fixture.run(&["finish", "--wait", "../task"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.task.exists());
    assert!(
        sh(&fixture.main, &["branch", "--list", "task"])
            .trim()
            .is_empty()
    );
}

#[test]
fn force_cannot_discard_an_active_sessions_worktree() {
    let fixture = Fixture::new();
    fs::write(fixture.task.join("README.md"), "agent is editing\n").unwrap();
    fixture.occupy();
    fixture.assert_refused(&["remove", "--force", "--wait", "../task"]);
    assert_eq!(
        fs::read_to_string(fixture.task.join("README.md")).unwrap(),
        "agent is editing\n"
    );
    sh(&fixture.main, &["worktree", "lock", "../task"]);
    fixture.assert_refused(&["remove", "-f", "-f", "--wait", "../task"]);
}

#[test]
fn finish_refuses_before_merging_an_active_sessions_branch() {
    let fixture = Fixture::new();
    fs::write(fixture.task.join("feature"), "new commit\n").unwrap();
    sh(&fixture.task, &["add", "."]);
    sh(&fixture.task, &["commit", "-qm", "feature"]);
    fixture.occupy();
    fixture.assert_refused(&["finish", "--wait", "../task"]);
    assert!(!fixture.main.join("feature").exists());
}

#[test]
fn the_session_holding_a_worktree_removes_it_from_inside() {
    let fixture = Fixture::new();
    fixture.occupy();
    // Its lease does not stand in for --force.
    fs::write(fixture.task.join("notes"), "unsaved\n").unwrap();
    fixture.assert_refused_in(&fixture.task, &["remove", "--wait", "."], "--force");
    fs::remove_file(fixture.task.join("notes")).unwrap();
    let output = fixture.run_in(&fixture.task, &["remove", "--wait", "."]);
    fixture.assert_removed(&output);
    assert!(
        !sh(&fixture.main, &["branch", "--list", "task"])
            .trim()
            .is_empty()
    );
}

#[test]
fn another_session_cannot_remove_the_worktree_even_from_inside() {
    let fixture = Fixture::new();
    let mut other = keep_running_in(&std::env::temp_dir(), 60);
    fixture.occupy_as(other.id(), Some(1_000));
    fixture.age_lease();
    fixture.assert_refused_in(&fixture.task, &["remove", "--wait", "."], "Cindy session");
    other.kill().unwrap();
    other.wait().unwrap();
}

#[test]
fn an_exited_cindys_lease_stops_protecting_once_it_misses_two_heartbeats() {
    let fixture = Fixture::new();
    fixture.occupy_as(exited_pid(), Some(1_000));
    // A detached child may still work there until the lease goes stale.
    fixture.assert_refused(&["remove", "--wait", "../task"]);
    // Without a heartbeat there is no telling when that would be.
    fixture.occupy_as(exited_pid(), None);
    fixture.age_lease();
    fixture.assert_refused(&["remove", "--wait", "../task"]);
    fixture.occupy_as(exited_pid(), Some(1_000));
    fixture.age_lease();
    fixture.assert_removed(&fixture.run(&["remove", "--wait", "../task"]));
}

#[cfg(windows)]
#[test]
fn past_a_stale_lease_a_worktree_held_open_is_left_untouched() {
    let fixture = Fixture::new();
    fixture.occupy_as(exited_pid(), Some(1_000));
    fixture.age_lease();
    let mut holder = keep_running_in(&fixture.task, 60);
    fixture.assert_refused_in(
        &fixture.main,
        &["remove", "--wait", "../task"],
        "nothing was removed",
    );
    holder.kill().unwrap();
    holder.wait().unwrap();
}

/// On Windows the `git` that runs multibox keeps the worktree it was started
/// in from moving, so the removal finishes once that command has exited.
#[cfg(windows)]
#[test]
fn removing_ones_own_worktree_finishes_after_the_command_running_there_exits() {
    let fixture = Fixture::new();
    fixture.occupy();
    let mut holder = keep_running_in(&fixture.task, 2);
    let output = fixture.run_in(&fixture.task, &["remove", "--json", "."]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("\"afterExit\":true"), "{stdout}");
    holder.wait().unwrap();
    eventually("the handed-over removal", || !fixture.task.exists());
    eventually("the background purge", || {
        !fixture
            .main
            .parent()
            .unwrap()
            .read_dir()
            .unwrap()
            .any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".multibox-trash-")
            })
    });
    fixture.assert_removed(&output);
}
