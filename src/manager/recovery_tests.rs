use super::*;
use serde_json::{Value, json};
use std::process::Command;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command as TokioCommand,
    task::JoinHandle,
};

pub(super) struct DockerCleanup {
    pub(super) manager_id: String,
}

impl Drop for DockerCleanup {
    fn drop(&mut self) {
        let Ok(output) = Command::new(Cli::current().program)
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label=io.runnerctl.manager={}", self.manager_id),
            ])
            .output()
        else {
            return;
        };
        for id in String::from_utf8_lossy(&output.stdout).split_whitespace() {
            let _ = Command::new(Cli::current().program)
                .args(["rm", "-f", id])
                .output();
        }
        for id in volumes(&self.manager_id) {
            let _ = Command::new(Cli::current().program)
                .args(["volume", "rm", &id])
                .output();
        }
    }
}

/// The Docker volumes of this manager's runners.
fn volumes(manager_id: &str) -> Vec<String> {
    let filter = format!("label=io.runnerctl.manager={manager_id}");
    Command::new(Cli::current().program)
        .args(["volume", "ls", "-q", "--filter", &filter])
        .output()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

struct ServerCleanup(Option<JoinHandle<()>>);

impl Drop for ServerCleanup {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

async fn github_connection(mut stream: TcpStream, live_id: String, refuse_delete: bool) {
    let mut reader = BufReader::new(&mut stream);
    let mut first = String::new();
    if reader.read_line(&mut first).await.is_err() {
        return;
    }
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.is_err() || line.is_empty() || line == "\r\n" {
            break;
        }
    }
    let (status, body) = if first.contains("registration-token") {
        ("201 Created", json!({"token":"short-lived-test-token"}))
    } else if first.starts_with("DELETE") && refuse_delete {
        (
            "422 Unprocessable Entity",
            json!({"message": "Bad request - Runner is still running a job"}),
        )
    } else if first.starts_with("DELETE") {
        ("204 No Content", Value::Null)
    } else {
        (
            "200 OK",
            json!({
                "total_count": 1,
                "runners": [{
                    "id": 9001,
                    "name": live_id,
                    "status": "online",
                    "busy": true
                }]
            }),
        )
    };
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = reader.get_mut().write_all(response.as_bytes()).await;
}

async fn github_server(live_id: String) -> (String, ServerCleanup) {
    github_server_with(live_id, false).await
}

/// Lists `live_id` as a registered runner; `refuse_delete` makes GitHub reject its removal.
async fn github_server_with(live_id: String, refuse_delete: bool) -> (String, ServerCleanup) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let live_id = live_id.clone();
            tokio::spawn(github_connection(stream, live_id, refuse_delete));
        }
    });
    (base, ServerCleanup(Some(task)))
}

async fn docker_command(args: Vec<String>) -> anyhow::Result<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        TokioCommand::new(Cli::current().program)
            .args(&args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("test Docker command timed out")??;
    anyhow::ensure!(
        output.status.success(),
        "docker command failed: {}",
        args.join(" ")
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn controlled_container(
    paths: &Paths,
    manager_id: &str,
    run: &Run,
    script: &str,
) -> anyhow::Result<()> {
    let bootstrap = match run.storage {
        Storage::Bind => {
            let directory = paths.home.join("runs").join(&run.id);
            config::secure_dir(&directory)?;
            format!("{}:/run/runnerctl:Z", directory.display())
        }
        Storage::Volume => {
            docker_command(vec![
                "volume".into(),
                "create".into(),
                "--label".into(),
                format!("io.runnerctl.manager={manager_id}"),
                run.id.clone(),
            ])
            .await?;
            format!("{}:/run/runnerctl", run.id)
        }
    };
    docker_command(vec![
        "create".into(),
        "--name".into(),
        run.id.clone(),
        "--restart=no".into(),
        "--init".into(),
        "--network".into(),
        "none".into(),
        "--label".into(),
        format!("io.runnerctl.manager={manager_id}"),
        "--label".into(),
        format!("io.runnerctl.pool={}", run.pool_id),
        "--label".into(),
        format!("io.runnerctl.run={}", run.id),
        "--volume".into(),
        bootstrap,
        "--entrypoint".into(),
        "/bin/sh".into(),
        run.pool.image.clone(),
        "-c".into(),
        format!(
            "mkdir -p /home/runner/actions-runner/_diag && \
             echo test > /home/runner/actions-runner/_diag/test.log; {script}"
        ),
    ])
    .await?;
    Ok(())
}

async fn start_container(id: &str) -> anyhow::Result<()> {
    docker_command(vec!["start".into(), id.into()]).await?;
    Ok(())
}

async fn exit_container(id: &str) -> anyhow::Result<()> {
    start_container(id).await?;
    // Copying the runner runtime into a bind mount can take longer than one command may.
    let mut result = Ok(String::new());
    for _ in 0..6 {
        result = docker_command(vec!["wait".into(), id.into()]).await;
        if result.is_ok() {
            break;
        }
    }
    result.map(|_| ())
}

fn fixture() -> anyhow::Result<(tempfile::TempDir, Engine)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths::new(dir.path().to_owned())?;
    paths.prepare()?;
    let credential = paths.home.join("credentials/test");
    config::atomic_write(&credential, b"test-pat")?;

    let mut config = Config::default();
    config.manager.max_runners = 8;
    config.manager.max_parallel_creates = 2;
    config.auth.insert(
        "team".into(),
        config::Auth {
            credential: format!("file:{}", credential.display()),
            app: None,
        },
    );
    config.pools.push(config::Pool {
        name: "recovery".into(),
        organization: "test-org".into(),
        repository: None,
        auth: "team".into(),
        labels: vec!["recovery".into()],
        runner_group: "Default".into(),
        replicas: 3,
        image: "local/runnerctl-test:1".into(),
        docker_socket: false,
        network: None,
        allow_privilege_escalation: false,
        cpus: None,
        memory: None,
        env: Default::default(),
    });
    config::atomic_write(&paths.config(), toml::to_string(&config)?.as_bytes())?;
    Ok((dir, Engine::open(paths)?))
}

fn test_run(e: &Engine, id: &str, phase: &str) -> Run {
    let pool = e.state.config.pools[0].clone();
    let pool_state = &e.state.pools[&pool.name];
    Run {
        id: id.into(),
        pool_id: pool_state.id.clone(),
        pool,
        generation: pool_state.generation,
        created_at: now(),
        phase: phase.into(),
        remote_id: None,
        retiring: false,
        force: false,
        completed_job: false,
        log_saved: false,
        storage: Cli::current().storage,
    }
}

fn run_labels(containers: &[Value]) -> Vec<String> {
    containers
        .iter()
        .filter_map(|container| {
            container["Config"]["Labels"]["io.runnerctl.run"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker and the local/runnerctl-test:1 image; see tests/README.md"]
async fn docker_root_owned_workspace_is_removed_after_job_completion() {
    let (_dir, mut e) = fixture().unwrap();
    let manager_id = e.state.manager_id.clone();
    let id = format!("rc-{}-workspace", &manager_id[..8]);
    let (base, _server) = github_server("unrelated-runner".into()).await;
    e.github = Github::testing(base);
    let _cleanup = DockerCleanup {
        manager_id: manager_id.clone(),
    };
    e.state.config.pools[0].docker_socket = true;
    let run = test_run(&e, &id, "starting");
    e.state.runs.insert(id.clone(), run.clone());
    e.save().unwrap();
    let directory = e.paths.home.join("runs").join(&id);
    Docker::create(&manager_id, &run, &e.paths, "test-token")
        .await
        .unwrap();
    exit_container(&id).await.unwrap();
    // Docker Desktop and OrbStack file sharing map container files to the host user.
    #[cfg(target_os = "linux")]
    if run.storage == Storage::Bind {
        use std::os::unix::fs::MetadataExt;
        let workspace = directory.join("runtime/_work/root-owned");
        assert_eq!(fs::metadata(&workspace).unwrap().uid(), 0);
    }
    assert!(Docker::completed(&run, &e.paths).await.unwrap());
    if run.storage == Storage::Volume {
        assert!(!directory.exists(), "volume runs leave the home alone");
        assert_eq!(
            volumes(&manager_id),
            vec![id.clone(), format!("{id}-runtime")]
        );
    }
    e.tick().await.unwrap();
    assert!(!e.state.runs.contains_key(&id));
    assert!(
        !directory.exists(),
        "completed workspaces must not leak on the host"
    );
    assert!(volumes(&manager_id).is_empty());
    assert!(Docker::list(&manager_id).await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires Docker and the local/runnerctl-test-base:1 image; see tests/README.md"]
async fn docker_socket_runner_shares_its_workspace_with_sibling_containers() {
    let (_dir, mut e) = fixture().unwrap();
    let manager_id = e.state.manager_id.clone();
    let _cleanup = DockerCleanup {
        manager_id: manager_id.clone(),
    };
    let image = "local/runnerctl-test-base:1";
    if Cli::current().storage == Storage::Volume {
        Docker::shares_volume(image).await.unwrap();
    }
    e.state.config.pools[0].docker_socket = true;
    e.state.config.pools[0].image = image.into();
    let run = test_run(&e, &format!("rc-{}-socket", &manager_id[..8]), "starting");
    Docker::create(&manager_id, &run, &e.paths, "test-token")
        .await
        .unwrap();
    // The real runner refuses to start unless it can read each directory above its own.
    // Replace the GitHub runner with the script that tests/docker-socket.sh runs in it.
    let mut archive = tar::Builder::new(Vec::new());
    for (name, body) in [
        (
            "config.sh",
            "#!/usr/bin/env bash\nset -eu\ntest \"$(id -u)\" != 0\ntest ! -e /run/runnerctl/token\n[[ \" $* \" == *\" --token test-token \"* ]]\n",
        ),
        (
            "run.sh",
            "#!/usr/bin/env bash\nset -eu\ntest \"$PWD\" = \"$RUNNER_ROOT\"\nd=\"$PWD\"; while test \"$d\" != /; do ls \"$d\" >/dev/null; d=\"$(dirname \"$d\")\"; done\nmkdir -p _work/job _diag\necho diag > _diag/test.log\necho in > _work/job/input\ndocker run --rm --network none --user 0 --entrypoint /bin/sh -v \"$RUNNER_ROOT/_work/job:/job\" local/runnerctl-test-base:1 -c 'cat /job/input && echo out > /job/output'\ntest \"$(cat _work/job/output)\" = out\nbash \"$ACTIONS_RUNNER_HOOK_JOB_COMPLETED\"\n",
        ),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(body.len() as u64);
        archive
            .append_data(&mut header, name, body.as_bytes())
            .unwrap();
    }
    let file = e.paths.home.join("runner.tar");
    fs::write(&file, archive.into_inner().unwrap()).unwrap();
    let status = Command::new(Cli::current().program)
        .args([
            "cp",
            "-",
            &format!("{}:/home/runner/actions-runner", run.id),
        ])
        .stdin(fs::File::open(&file).unwrap())
        .status()
        .unwrap();
    assert!(status.success());
    exit_container(&run.id).await.unwrap();
    let logs = Docker::logs(&run.id).await.unwrap();
    assert!(Docker::completed(&run, &e.paths).await.unwrap(), "{logs}");
    // Diagnostics stay readable through the image's link into the workspace.
    Docker::archive(&run.id, &e.paths).await.unwrap();
    let saved = e.paths.home.join("logs").join(format!("{}.tar", run.id));
    assert!(fs::metadata(saved).unwrap().len() > 1024);
    if run.storage == Storage::Bind {
        Docker::repair_runtime_permissions(&run, &e.paths)
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Docker and the local/runnerctl-test:1 image; see tests/README.md"]
async fn docker_tick_recovery_backoff_restart_and_doctor() {
    let (_dir, mut e) = fixture().unwrap();
    let manager_id = e.state.manager_id.clone();
    let prefix = &manager_id[..8];
    let live_id = format!("rc-{prefix}-live");
    let (base, _server) = github_server(live_id.clone()).await;
    e.github = Github::testing(base.clone());
    let _cleanup = DockerCleanup {
        manager_id: manager_id.clone(),
    };
    e.handle(Request::Start {
        pool: Some("recovery".into()),
        all: false,
    })
    .await
    .unwrap();

    let exited_a_id = format!("rc-{prefix}-exit-a");
    let exited_b_id = format!("rc-{prefix}-exit-b");
    let live = test_run(&e, &live_id, "starting");
    let exited_a = test_run(&e, &exited_a_id, "exited");
    let exited_b = test_run(&e, &exited_b_id, "exited");
    e.state.runs.insert(live_id.clone(), live.clone());
    e.state.runs.insert(exited_a_id.clone(), exited_a.clone());
    e.state.runs.insert(exited_b_id.clone(), exited_b.clone());
    e.save().unwrap();

    controlled_container(&e.paths, &manager_id, &live, "sleep 300")
        .await
        .unwrap();
    start_container(&live_id).await.unwrap();
    controlled_container(&e.paths, &manager_id, &exited_a, "exit 143")
        .await
        .unwrap();
    exit_container(&exited_a_id).await.unwrap();
    controlled_container(&e.paths, &manager_id, &exited_b, "exit 143")
        .await
        .unwrap();
    exit_container(&exited_b_id).await.unwrap();
    for run in [&exited_a, &exited_b] {
        assert!(!Docker::completed(run, &e.paths).await.unwrap());
    }

    let first_tick_at = now();
    e.tick().await.unwrap();
    let pool = e.state.pools["recovery"].clone();
    assert_eq!(e.state.runs.len(), 1);
    assert_eq!(e.state.runs[&live_id].phase, "busy");
    assert_eq!(pool.failures, 1);
    assert_eq!(pool.retry_scope, RetryScope::Provisioning);
    assert!(pool.retry_at > now());
    assert!(pool.retry_at >= first_tick_at);
    assert!(pool.retry_at <= now() + MAX_RETRY_SECONDS);
    let containers = Docker::list(&manager_id).await.unwrap();
    assert_eq!(run_labels(&containers), vec![live_id.clone()]);
    for id in [&exited_a_id, &exited_b_id] {
        assert!(e.paths.home.join("logs").join(format!("{id}.log")).exists());
        assert!(e.paths.home.join("logs").join(format!("{id}.tar")).exists());
    }
    // Keep the backoff scenario deterministic even on a slow Docker host.
    let retry_at = now() + MAX_RETRY_SECONDS;
    e.state.pools.get_mut("recovery").unwrap().retry_at = retry_at;
    e.save().unwrap();

    let doctor = e.handle(Request::Doctor).await.unwrap();
    assert_eq!(doctor["healthy"], json!(false));
    let checks = doctor["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .find(|check| check["check"] == "docker")
            .is_some_and(|check| check["ok"] == json!(true))
    );
    assert!(
        checks
            .iter()
            .find(|check| check["check"] == "github:recovery")
            .is_some_and(|check| check["ok"] == json!(true))
    );
    assert!(
        checks
            .iter()
            .find(|check| check["check"] == "image:recovery")
            .is_some_and(|check| check["ok"] == json!(true))
    );
    assert!(
        checks
            .iter()
            .find(|check| check["check"] == "docker:bind")
            .is_some_and(|check| check["ok"] == json!(true))
            || e.state.runs[&live_id].storage == Storage::Volume
    );
    assert!(
        checks
            .iter()
            .find(|check| check["check"] == "pool:recovery")
            .is_some_and(|check| check["ok"] == json!(false))
    );

    let exited_c_id = format!("rc-{prefix}-exit-c");
    let exited_c = test_run(&e, &exited_c_id, "exited");
    e.state.runs.insert(exited_c_id.clone(), exited_c.clone());
    e.save().unwrap();
    controlled_container(&e.paths, &manager_id, &exited_c, "exit 143")
        .await
        .unwrap();
    exit_container(&exited_c_id).await.unwrap();
    e.tick().await.unwrap();
    assert_eq!(e.state.pools["recovery"].failures, 1);
    assert_eq!(e.state.pools["recovery"].retry_at, retry_at);
    assert_eq!(e.state.runs.len(), 1);
    assert_eq!(e.state.runs[&live_id].phase, "busy");
    let containers = Docker::list(&manager_id).await.unwrap();
    assert_eq!(run_labels(&containers), vec![live_id.clone()]);

    let paths = e.paths.clone();
    drop(e);
    let mut e = Engine::open(paths).unwrap();
    assert_eq!(e.state.manager_id, manager_id);
    e.github = Github::testing(base);
    assert_eq!(e.state.pools["recovery"].failures, 1);
    assert_eq!(
        e.state.pools["recovery"].retry_scope,
        RetryScope::Provisioning
    );
    e.state.pools.get_mut("recovery").unwrap().retry_at = now().saturating_sub(1);
    e.save().unwrap();

    e.tick().await.unwrap();
    let replacement_id = e
        .state
        .runs
        .keys()
        .find(|id| *id != &live_id)
        .cloned()
        .expect("elapsed backoff provisions a replacement");
    assert_eq!(e.state.runs[&replacement_id].phase, "creating");
    assert!(e.state.pools["recovery"].running);

    e.tick().await.unwrap();
    assert_eq!(e.state.runs[&replacement_id].phase, "starting");
    let containers = Docker::list(&manager_id).await.unwrap();
    let labels = run_labels(&containers);
    assert!(labels.contains(&live_id));
    assert!(labels.contains(&replacement_id));
}

#[tokio::test]
#[ignore = "requires Docker and the local/runnerctl-test:1 image; see tests/README.md"]
async fn docker_host_boot_time_comes_from_the_daemon_kernel() {
    let boot_time = Docker::boot_time("local/runnerctl-test:1").await.unwrap();
    assert!(boot_time > 0 && boot_time <= now());
}

#[tokio::test]
#[ignore = "requires Docker and the local/runnerctl-test:1 image; see tests/README.md"]
async fn docker_reboot_interrupted_exits_are_replaced_without_backoff() {
    let (_dir, mut e) = fixture().unwrap();
    let manager_id = e.state.manager_id.clone();
    let prefix = &manager_id[..8];
    let (base, _server) = github_server(format!("rc-{prefix}-none")).await;
    e.github = Github::testing(base);
    let _cleanup = DockerCleanup {
        manager_id: manager_id.clone(),
    };
    e.handle(Request::Start {
        pool: Some("recovery".into()),
        all: false,
    })
    .await
    .unwrap();

    let ids = [format!("rc-{prefix}-boot-a"), format!("rc-{prefix}-boot-b")];
    for id in &ids {
        let run = test_run(&e, id, "idle");
        e.state.runs.insert(id.clone(), run.clone());
        controlled_container(&e.paths, &manager_id, &run, "exit 143")
            .await
            .unwrap();
        exit_container(id).await.unwrap();
    }
    e.save().unwrap();
    // The containers were started before the host "booted".
    e.boot_time = Some(now() + 60);

    e.tick().await.unwrap();
    let pool = e.state.pools["recovery"].clone();
    assert_eq!(pool.failures, 0);
    assert_eq!(pool.retry_at, 0);
    assert!(pool.error.is_none());
    for id in &ids {
        assert!(!e.state.runs.contains_key(id));
        assert!(e.paths.home.join("logs").join(format!("{id}.log")).exists());
    }
    let replacement_id = e
        .state
        .runs
        .keys()
        .next()
        .cloned()
        .expect("interrupted runners are replaced in the same pass");
    assert_eq!(e.state.runs[&replacement_id].phase, "creating");

    e.tick().await.unwrap();
    assert_eq!(e.state.runs[&replacement_id].phase, "starting");
    let containers = Docker::list(&manager_id).await.unwrap();
    assert_eq!(run_labels(&containers), vec![replacement_id]);
}

#[tokio::test]
#[ignore = "requires Docker; see tests/README.md"]
async fn docker_forced_stop_finishes_when_github_refuses_registration_removal() {
    let (_dir, mut e) = fixture().unwrap();
    let manager_id = e.state.manager_id.clone();
    let id = format!("rc-{}-refused", &manager_id[..8]);
    let (base, _server) = github_server_with(id.clone(), true).await;
    e.github = Github::testing(base);
    // The container is already gone; only the GitHub registration remains.
    let mut run = test_run(&e, &id, "cleanup");
    run.retiring = true;
    e.state.runs.insert(id.clone(), run.clone());
    e.save().unwrap();
    let directory = e.paths.home.join("runs").join(&id);
    config::secure_dir(&directory).unwrap();

    // A drain stop keeps the run and says how to finish it.
    e.tick().await.unwrap();
    assert!(e.state.runs.contains_key(&id));
    assert!(directory.exists());
    let error = e.state.pools["recovery"].error.clone().unwrap();
    assert!(error.contains("GitHub refused to remove runner"), "{error}");
    assert!(error.contains("runner id 9001"), "{error}");
    assert!(error.contains("still running a job"), "{error}");
    assert!(error.contains("--force"), "{error}");

    e.handle(Request::Stop {
        pool: Some("recovery".into()),
        all: false,
        force: true,
    })
    .await
    .unwrap();
    e.tick().await.unwrap();
    assert!(!e.state.runs.contains_key(&id));
    assert!(!directory.exists());
    assert!(e.state.pools["recovery"].error.is_none());
}
