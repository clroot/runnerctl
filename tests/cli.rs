use assert_cmd::Command;
use serde_json::Value;

fn cmd(home: &std::path::Path) -> Command {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("runnerctl"));
    c.arg("--home").arg(home);
    c
}
#[test]
fn cli_multi_pool_offline_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    cmd(h).args(["init", "--org", "example"]).assert().success();
    for name in ["validate", "build"] {
        cmd(h)
            .args([
                "pool",
                "add",
                name,
                "--org",
                "example",
                "--auth",
                "example",
                "--labels",
                name,
                "--replicas",
                "2",
            ])
            .assert()
            .success();
    }
    cmd(h).args(["start", "--all"]).assert().success();
    cmd(h).args(["stop", "build"]).assert().success();
    cmd(h).args(["scale", "build", "3"]).assert().success();
    let out = cmd(h).args(["--json", "status"]).output().unwrap();
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["pools"][0]["intent"], "running");
    assert_eq!(value["pools"][1]["intent"], "stopped");
    assert_eq!(value["pools"][1]["replicas"], 3);
    let out = cmd(h)
        .args(["--json", "restart", "build"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["restarted"][0], "build");
    assert_eq!(value["mode"], "drain");
    let out = cmd(h).args(["--json", "status"]).output().unwrap();
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["pools"][1]["intent"], "running");
    cmd(h).args(["restart"]).assert().failure();
    cmd(h)
        .args(["restart", "build", "--all"])
        .assert()
        .failure();
    cmd(h).args(["stop", "build"]).assert().success();
    cmd(h).args(["stop"]).assert().failure();
    cmd(h).args(["start", "build", "--all"]).assert().failure();
    cmd(h).args(["scale", "build", "100"]).assert().failure();
    cmd(h).args(["config", "check"]).assert().success();
}

#[test]
fn cli_status_aligns_numeric_columns() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    cmd(h)
        .args(["init", "--org", "eduvil-dev"])
        .assert()
        .success();
    for (name, replicas) in [("validate", "2"), ("general", "12")] {
        cmd(h)
            .args([
                "pool",
                "add",
                name,
                "--org",
                "eduvil-dev",
                "--auth",
                "eduvil-dev",
                "--labels",
                name,
                "--replicas",
                replicas,
            ])
            .assert()
            .success();
    }
    cmd(h).args(["start", "--all"]).assert().success();
    let out = cmd(h).arg("status").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<_> = stdout.lines().take(3).collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    let headers: Vec<_> = lines[0].split_whitespace().collect();
    assert_eq!(
        headers,
        [
            "POOL", "SCOPE", "INTENT", "TARGET", "ACTIVE", "IDLE", "BUSY", "STARTING", "UNKNOWN",
            "DRAINING",
        ]
    );
    for (line, (name, replicas)) in lines[1..]
        .iter()
        .zip([("validate", "2"), ("general", "12")])
    {
        let cells: Vec<_> = line.split_whitespace().collect();
        assert_eq!(
            cells,
            [
                name,
                "eduvil-dev",
                "running",
                replicas,
                "0",
                "0",
                "0",
                "0",
                "0",
                "0"
            ]
        );
        let mut end = 0;
        for (column, cell) in cells.iter().enumerate() {
            end += line[end..].find(cell).unwrap() + cell.len();
            if column >= 3 {
                let header = headers[column];
                assert_eq!(
                    end,
                    lines[0].find(header).unwrap() + header.len(),
                    "{header} is not right-aligned:\n{stdout}"
                );
            }
        }
    }
}

#[test]
fn credentials_are_not_in_config_or_output() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    cmd(h).args(["init", "--org", "example"]).assert().success();
    let out = cmd(h)
        .args(["auth", "login", "--profile", "example", "--token-stdin"])
        .write_stdin("not-a-real-pat\n")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("not-a-real-pat"));
    assert!(
        !std::fs::read_to_string(h.join("config.toml"))
            .unwrap()
            .contains("not-a-real-pat")
    );
}

#[test]
fn daemon_socket_and_exclusive_writer() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    cmd(h).args(["init", "--org", "example"]).assert().success();
    let process = std::process::Command::new(assert_cmd::cargo::cargo_bin!("runnerctl"))
        .arg("--home")
        .arg(h)
        .arg("manager")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    struct Guard(std::process::Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _guard = Guard(process);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // On Windows the manager records its named pipe in this file instead.
    let endpoint = h.join(if cfg!(windows) {
        "manager.pipe"
    } else {
        "manager.sock"
    });
    while !endpoint.exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    cmd(h).arg("manager").assert().failure();
    let out = cmd(h).args(["--json", "status"]).output().unwrap();
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(value["manager_running"], false);
    cmd(h)
        .args([
            "pool", "add", "build", "--org", "example", "--auth", "example", "--labels", "build",
        ])
        .assert()
        .success();
    let out = cmd(h).args(["--json", "status"]).output().unwrap();
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["pools"][0]["intent"], "stopped");
}

#[test]
fn manager_before_init_does_not_block_init() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    cmd(h)
        .args(["auth", "login", "--profile", "example", "--token-stdin"])
        .write_stdin("not-a-real-pat\n")
        .assert()
        .failure();
    assert!(!h.join("state.sqlite").exists());
    cmd(h).args(["init", "--org", "example"]).assert().success();
    cmd(h).args(["config", "check"]).assert().success();
}

#[test]
fn init_accepts_an_empty_state_database() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    rusqlite::Connection::open(h.join("state.sqlite"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE state (id INTEGER PRIMARY KEY CHECK(id=1), body TEXT NOT NULL);",
        )
        .unwrap();
    cmd(h).args(["init", "--org", "example"]).assert().success();
    cmd(h).args(["init", "--org", "example"]).assert().failure();
    cmd(h).args(["start", "--all"]).assert().success();
}

#[test]
fn cli_tui_requires_a_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let out = cmd(dir.path()).arg("tui").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("needs an interactive terminal"));
}

#[test]
fn cli_force_short_flag_works_on_stop_restart_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    cmd(h).args(["init", "--org", "example"]).assert().success();
    cmd(h)
        .args([
            "pool", "add", "build", "--org", "example", "--auth", "example", "--labels", "build",
        ])
        .assert()
        .success();
    for args in [
        vec!["--json", "stop", "build", "-f"],
        vec!["--json", "restart", "build", "-f"],
        vec!["--json", "pool", "remove", "build", "-f"],
    ] {
        let out = cmd(h).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["mode"], "force", "{args:?}: {value}");
    }
}

#[test]
fn cli_pool_update_and_status_limits() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    cmd(h).args(["init", "--org", "example"]).assert().success();
    cmd(h)
        .args([
            "pool", "add", "build", "--org", "example", "--auth", "example", "--labels", "build",
        ])
        .assert()
        .success();

    let show = cmd(h).args(["pool", "show", "build"]).output().unwrap();
    assert!(show.status.success());
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("  limits: unlimited"),
        "{}",
        String::from_utf8_lossy(&show.stdout)
    );

    // Reject empty updates, conflicts, and invalid values.
    for args in [
        vec!["pool", "update", "build"],
        vec!["pool", "update", "build", "--cpus", "1", "--no-cpus"],
        vec!["pool", "update", "build", "--memory", "1g", "--no-memory"],
        vec!["pool", "update", "build", "--cpus", "0"],
        vec!["pool", "update", "build", "--memory", "5m"],
    ] {
        cmd(h).args(&args).assert().failure();
    }

    let out = cmd(h)
        .args([
            "--json", "pool", "update", "build", "--cpus", "2", "--memory", "2g",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["changed"], true);
    assert_eq!(value["cpus"], 2.0);
    assert_eq!(value["memory"], "2g");

    let status = cmd(h).args(["status", "--pool", "build"]).output().unwrap();
    assert!(status.status.success());
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("  limits: cpus 2, memory 2g"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );

    let out = cmd(h)
        .args(["--json", "pool", "update", "build", "--no-cpus"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let show = cmd(h).args(["pool", "show", "build"]).output().unwrap();
    assert!(show.status.success());
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("  limits: cpus unlimited, memory 2g"),
        "{}",
        String::from_utf8_lossy(&show.stdout)
    );

    cmd(h)
        .args(["pool", "update", "build", "--no-memory"])
        .assert()
        .success();
    let show = cmd(h).args(["pool", "show", "build"]).output().unwrap();
    assert!(show.status.success());
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("  limits: unlimited"),
        "{}",
        String::from_utf8_lossy(&show.stdout)
    );
}
