use crate::{
    config::{Network, Paths},
    docker_cli::{Cli, Storage},
    state::Run,
};
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::Value;
use std::{
    io::Write,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command};

// The user and group that own runner workspaces on the host. Files in volumes belong to the
// runner image's own user.
#[cfg(unix)]
fn host_ids() -> (u32, u32) {
    unsafe { (libc::geteuid(), libc::getegid()) }
}
#[cfg(windows)]
fn host_ids() -> (u32, u32) {
    (0, 0)
}

const SOCKET: &str = "/var/run/docker.sock:/var/run/docker.sock";

/// The volume with a Docker socket pool's runtime and workspace. It is separate from the
/// bootstrap volume: the entrypoint makes that one unreadable for the runner, which must be
/// able to read every directory above its own.
fn runtime_volume(run: &Run) -> String {
    format!("{}-runtime", run.id)
}

/// The registration token as docker cp reads it from stdin, readable by root only.
fn bootstrap_archive(token: &str) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o600);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(crate::state::now());
    header.set_size(token.len() as u64);
    archive.append_data(&mut header, "token", token.as_bytes())?;
    Ok(archive.into_inner()?)
}

pub struct Docker;
impl Docker {
    async fn command(args: &[String]) -> Result<Vec<u8>> {
        Self::command_with(&Cli::current(), args, None).await
    }
    async fn command_with(cli: &Cli, args: &[String], input: Option<&[u8]>) -> Result<Vec<u8>> {
        let output = Self::output(cli, args, input).await?;
        // Never include arbitrary daemon output: it can contain registration secrets.
        ensure!(
            output.status.success(),
            "Docker {} failed (check daemon, image and permissions)",
            args.first().map(String::as_str).unwrap_or("command")
        );
        Ok(output.stdout)
    }
    async fn output(cli: &Cli, args: &[String], input: Option<&[u8]>) -> Result<Output> {
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut child = Command::new(&cli.program)
                .args(args)
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
                // A command that fails early closes stdin; its exit status tells why.
                let _ = stdin.write_all(input).await;
            }
            Ok(child.wait_with_output().await?)
        })
        .await
        .context("Docker command timed out")?
    }
    pub async fn info() -> Result<String> {
        let out = Self::command(&[
            "info".into(),
            "--format".into(),
            "{{.OperatingSystem}}".into(),
        ])
        .await?;
        Ok(String::from_utf8_lossy(&out).trim().to_owned())
    }
    pub async fn shares(directory: &Path, image: &str) -> Result<()> {
        // Bind mounts resolve where the daemon runs: Docker Desktop shares only some host
        // folders with its VM, and a remote daemon sees none of them.
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let mut probe = tempfile::Builder::new()
            .prefix(".probe-")
            .tempfile_in(directory)?;
        probe.write_all(nonce.as_bytes())?;
        probe.flush()?;
        let out = Self::command(&[
            "run".into(),
            "--rm".into(),
            "--pull=never".into(),
            "--label".into(),
            "io.runnerctl.probe=bind".into(),
            "--network=none".into(),
            "--user=0".into(),
            "--security-opt=no-new-privileges:true".into(),
            "--volume".into(),
            format!("{}:/probe:ro,Z", probe.path().display()),
            "--entrypoint=/bin/sh".into(),
            image.into(),
            "-c".into(),
            "cat /probe".into(),
        ])
        .await;
        ensure!(
            out.is_ok_and(|out| out == nonce.as_bytes()),
            "Docker cannot read {} through a bind mount; run the daemon on this machine and share this path with it",
            directory.display()
        );
        Ok(())
    }
    /// Checks that a container started from inside a runner sees the runner's volume, as the
    /// jobs of Docker socket pools need.
    pub async fn shares_volume(image: &str) -> Result<()> {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let name = format!("runnerctl-probe-{nonce}");
        let cli = Cli::current();
        let result = async {
            let mountpoint = Self::create_volume(&cli, &name, &[("probe", "volume")]).await?;
            Self::command_with(
                &cli,
                &[
                    "run".into(),
                    "--rm".into(),
                    "--pull=never".into(),
                    "--label".into(),
                    "io.runnerctl.probe=volume".into(),
                    "--network=none".into(),
                    "--user=0".into(),
                    "--security-opt=no-new-privileges:true".into(),
                    "--volume".into(),
                    format!("{name}:{mountpoint}"),
                    "--volume".into(),
                    SOCKET.into(),
                    "--entrypoint=/bin/sh".into(),
                    image.into(),
                    "-c".into(),
                    "echo \"$3\" > \"$1/probe\" && docker run --rm --pull=never --label io.runnerctl.probe=volume --network=none --user=0 --entrypoint=/bin/sh --volume \"$1:/probe\" \"$2\" -c 'cat /probe/probe'".into(),
                    "--".into(),
                    mountpoint,
                    image.into(),
                    nonce.clone(),
                ],
                None,
            )
            .await
        }
        .await;
        let _ = Self::command_with(
            &cli,
            &["volume".into(), "rm".into(), "--force".into(), name],
            None,
        )
        .await;
        ensure!(
            result.is_ok_and(|out| String::from_utf8_lossy(&out).trim() == nonce),
            "containers started by jobs cannot see the runner's Docker volume; Docker socket pools do not work with this Docker engine"
        );
        Ok(())
    }
    /// Creates the volume unless it exists and returns its path on the daemon's host.
    async fn create_volume(cli: &Cli, name: &str, labels: &[(&str, &str)]) -> Result<String> {
        let mut args: Vec<String> = vec!["volume".into(), "create".into()];
        for (key, value) in labels {
            args.extend(["--label".into(), format!("io.runnerctl.{key}={value}")]);
        }
        args.push(name.into());
        Self::command_with(cli, &args, None).await?;
        let out = Self::command_with(
            cli,
            &[
                "volume".into(),
                "inspect".into(),
                "--format".into(),
                "{{.Mountpoint}}".into(),
                name.into(),
            ],
            None,
        )
        .await?;
        let mountpoint = String::from_utf8(out)?.trim().to_owned();
        ensure!(
            mountpoint.starts_with('/'),
            "Docker reported no path for volume {name}"
        );
        Ok(mountpoint)
    }
    pub async fn remove_volumes(run: &Run) -> Result<()> {
        // --force only ignores volumes that are already gone.
        Self::command(&[
            "volume".into(),
            "rm".into(),
            "--force".into(),
            run.id.clone(),
            runtime_volume(run),
        ])
        .await?;
        Ok(())
    }
    pub async fn image(image: &str) -> Result<()> {
        Self::command(&["image".into(), "inspect".into(), image.into()]).await?;
        Ok(())
    }
    pub async fn image_version(image: &str) -> Result<Option<String>> {
        let bytes = Self::command(&["image".into(), "inspect".into(), image.into()]).await?;
        let data: Value = serde_json::from_slice(&bytes)?;
        Ok(data[0]["Config"]["Labels"]["io.runnerctl.runner.version"]
            .as_str()
            .map(str::to_owned))
    }
    /// Pulls `image`, sending Docker's progress to stderr so stdout stays free for results.
    /// Docker draws its progress bars when stderr is a terminal and prints one line per layer
    /// state otherwise.
    pub async fn pull(image: &str, quiet: bool) -> Result<()> {
        let progress = if quiet {
            Stdio::null()
        } else {
            eprintln!("Pulling {image}...");
            std::io::stderr().into()
        };
        let status = tokio::time::timeout(
            Duration::from_secs(600),
            Command::new(Cli::current().program)
                .args(["pull", image])
                .stdout(progress)
                .kill_on_drop(true)
                .status(),
        )
        .await
        .context("Docker pull timed out")??;
        ensure!(
            status.success(),
            "Docker pull failed; check registry access and image tag"
        );
        Ok(())
    }
    pub async fn list(manager: &str) -> Result<Vec<Value>> {
        let ids = Self::command(&[
            "ps".into(),
            "-aq".into(),
            "--filter".into(),
            format!("label=io.runnerctl.manager={manager}"),
        ])
        .await?;
        let ids = String::from_utf8(ids)?;
        if ids.trim().is_empty() {
            return Ok(vec![]);
        }
        let mut args = vec!["inspect".into()];
        args.extend(ids.split_whitespace().map(str::to_owned));
        Ok(serde_json::from_slice(&Self::command(&args).await?)?)
    }
    pub fn owned(container: &Value, manager: &str, run: &Run) -> bool {
        let labels = &container["Config"]["Labels"];
        labels["io.runnerctl.manager"].as_str() == Some(manager)
            && labels["io.runnerctl.run"].as_str() == Some(&run.id)
            && labels["io.runnerctl.pool"].as_str() == Some(&run.pool_id)
    }
    /// `runtime` is the daemon's path of the runtime volume of a Docker socket pool's run.
    fn create_args(
        manager: &str,
        run: &Run,
        paths: &Paths,
        runtime: Option<&str>,
    ) -> Result<Vec<String>> {
        let bootstrap = paths.home.join("runs").join(&run.id);
        let mut args: Vec<String> = vec![
            "create".into(),
            "--name".into(),
            run.id.clone(),
            "--restart=no".into(),
            "--init".into(),
            "--log-opt".into(),
            "max-size=10m".into(),
            "--log-opt".into(),
            "max-file=3".into(),
        ];
        if !run.pool.allow_privilege_escalation {
            args.extend(["--security-opt".into(), "no-new-privileges:true".into()]);
        }
        if let Some(cpus) = run.pool.cpus {
            args.extend(["--cpus".into(), cpus.to_string()]);
        }
        if let Some(memory) = &run.pool.memory {
            args.extend(["--memory".into(), memory.clone()]);
        }
        for (key, value) in [
            ("manager", manager),
            ("pool", run.pool_id.as_str()),
            ("run", run.id.as_str()),
        ] {
            args.extend(["--label".into(), format!("io.runnerctl.{key}={value}")]);
        }
        let labels = run
            .pool
            .labels
            .iter()
            .cloned()
            .chain(std::iter::once(format!("pool:{}", run.pool.name)))
            .collect::<Vec<_>>()
            .join(",");
        for (key, value) in [
            ("GITHUB_ORG", run.pool.organization.as_str()),
            ("RUNNER_NAME", run.id.as_str()),
            ("RUNNER_LABELS", labels.as_str()),
            ("RUNNER_GROUP", run.pool.runner_group.as_str()),
        ] {
            args.extend(["--env".into(), format!("{key}={value}")]);
        }
        // Validation keeps these from replacing the variables the manager sets.
        for (key, value) in &run.pool.env {
            args.extend(["--env".into(), format!("{key}={value}")]);
        }
        args.extend(["--env".into(), format!("GITHUB_URL={}", run.pool.url())]);
        if run.pool.repository.is_some() {
            args.extend(["--env".into(), "RUNNER_SCOPE=repo".into()]);
        }
        // The directory holds only a short-lived registration token and completion marker.
        // :Z supports enforcing SELinux hosts; the root entrypoint consumes the token.
        args.extend([
            "--volume".into(),
            match run.storage {
                Storage::Volume => format!("{}:/run/runnerctl", run.id),
                Storage::Bind => format!("{}:/run/runnerctl:Z", bootstrap.display()),
            },
        ]);
        if run.pool.network() == Network::Host {
            // Services in non-container jobs are reached via localhost, just as
            // on a bare-metal runner. The shared daemon is already a host trust boundary.
            args.extend(["--network".into(), "host".into()]);
        }
        if run.pool.docker_socket {
            // The host daemon must see the same runtime/workspace paths as the runner.
            let (mount, shared, uid) = match run.storage {
                Storage::Volume => {
                    let mountpoint = runtime.context("missing runtime volume")?;
                    (
                        format!("{}:{mountpoint}", runtime_volume(run)),
                        mountpoint.to_owned(),
                        0,
                    )
                }
                Storage::Bind => {
                    let runtime = bootstrap.join("runtime").display().to_string();
                    (format!("{runtime}:{runtime}:Z"), runtime, host_ids().0)
                }
            };
            // The runner starts shell steps from scripts under its root, unquoted.
            ensure!(
                !shared.contains(char::is_whitespace),
                "Docker socket pools need a --home path without spaces: {}",
                paths.home.display()
            );
            args.extend([
                "--volume".into(),
                mount,
                "--env".into(),
                format!("RUNNER_ROOT={shared}"),
                "--env".into(),
                format!("RUNNER_UID={uid}"),
                "--volume".into(),
                SOCKET.into(),
            ]);
        }
        args.push(run.pool.image.clone());
        Ok(args)
    }
    /// Creates the runner container with its bootstrap files; `run.storage` must be current.
    pub async fn create(manager: &str, run: &Run, paths: &Paths, token: &str) -> Result<()> {
        let cli = Cli::current();
        // Paths mean different things to the two CLIs, so never mix them in one runner.
        ensure!(
            cli.storage == run.storage,
            "the Docker CLI changed while creating a runner; it is retried"
        );
        let mut runtime = None;
        match run.storage {
            Storage::Volume => {
                let labels = [
                    ("manager", manager),
                    ("pool", run.pool_id.as_str()),
                    ("run", run.id.as_str()),
                ];
                Self::create_volume(&cli, &run.id, &labels).await?;
                if run.pool.docker_socket {
                    runtime = Some(Self::create_volume(&cli, &runtime_volume(run), &labels).await?);
                }
            }
            Storage::Bind => {
                let directory = paths.home.join("runs").join(&run.id);
                crate::config::secure_dir(&directory)?;
                if run.pool.docker_socket {
                    crate::config::secure_dir(&directory.join("runtime"))?;
                }
            }
        }
        let args = Self::create_args(manager, run, paths, runtime.as_deref())?;
        Self::command_with(&cli, &args, None).await?;
        Self::write_token(run, paths, token).await
    }
    /// Gives a created container its registration token.
    pub async fn write_token(run: &Run, paths: &Paths, token: &str) -> Result<()> {
        match run.storage {
            Storage::Bind => crate::config::atomic_write(
                &paths.home.join("runs").join(&run.id).join("token"),
                token.as_bytes(),
            ),
            Storage::Volume => {
                let archive = bootstrap_archive(token)?;
                Self::command_with(
                    &Cli::current(),
                    &[
                        "cp".into(),
                        "-".into(),
                        format!("{}:/run/runnerctl", run.id),
                    ],
                    Some(&archive),
                )
                .await?;
                Ok(())
            }
        }
    }
    /// Whether the runner's job-completed hook left its marker.
    pub async fn completed(run: &Run, paths: &Paths) -> Result<bool> {
        if run.storage == Storage::Bind {
            return Ok(paths
                .home
                .join("runs")
                .join(&run.id)
                .join("completed")
                .exists());
        }
        let output = Self::output(
            &Cli::current(),
            &[
                "cp".into(),
                format!("{}:/run/runnerctl/completed", run.id),
                "-".into(),
            ],
            None,
        )
        .await?;
        if output.status.success() {
            return Ok(true);
        }
        ensure!(
            String::from_utf8_lossy(&output.stderr).contains("Could not find the file"),
            "cannot read the completion marker of runner {}",
            run.id
        );
        Ok(false)
    }
    pub async fn start(id: &str) -> Result<()> {
        Self::command(&["start".into(), id.into()]).await?;
        Ok(())
    }
    pub async fn remove(id: &str, force: bool) -> Result<()> {
        let mut args = vec!["rm".into()];
        if force {
            args.push("--force".into());
        }
        args.push(id.into());
        Self::command(&args).await?;
        Ok(())
    }
    pub async fn repair_runtime_permissions(run: &Run, paths: &Paths) -> Result<()> {
        // A job container can create root-owned files in the shared workspace.
        // Mount only this already-stopped runner's directory, without network or socket access.
        let directory = paths.home.join("runs").join(&run.id);
        Self::command(&[
            "run".into(),
            "--rm".into(),
            "--name".into(),
            format!("{}-cleanup", run.id),
            "--label".into(),
            format!("io.runnerctl.cleanup={}", run.id),
            "--network=none".into(),
            "--user=0".into(),
            "--cpus=1".into(),
            "--memory=128m".into(),
            "--cap-drop=ALL".into(),
            "--cap-add=CHOWN".into(),
            "--cap-add=DAC_OVERRIDE".into(),
            "--cap-add=FOWNER".into(),
            "--security-opt=no-new-privileges:true".into(),
            "--volume".into(),
            format!("{}:/cleanup:Z", directory.display()),
            "--entrypoint=/bin/sh".into(),
            run.pool.image.clone(),
            "-c".into(),
            "chown -hR \"$1:$2\" /cleanup && chmod -R u+rwX /cleanup".into(),
            "--".into(),
            host_ids().0.to_string(),
            host_ids().1.to_string(),
        ])
        .await?;
        Ok(())
    }
    pub async fn boot_time(image: &str) -> Result<u64> {
        // btime is not namespaced, so a container reports the kernel running the daemon:
        // the host on Linux, the VM on Docker Desktop, OrbStack and WSL2.
        let out = Self::command(&[
            "run".into(),
            "--rm".into(),
            "--pull=never".into(),
            "--label".into(),
            "io.runnerctl.probe=boot-time".into(),
            "--network=none".into(),
            "--user=65534:65534".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges:true".into(),
            "--entrypoint=/bin/sh".into(),
            image.into(),
            "-c".into(),
            "while read -r key value _; do if [ \"$key\" = btime ]; then echo \"$value\"; fi; done < /proc/stat".into(),
        ])
        .await?;
        String::from_utf8(out)?
            .trim()
            .parse()
            .context("cannot read the Docker host boot time")
    }
    pub async fn logs(id: &str) -> Result<String> {
        let out = tokio::time::timeout(
            Duration::from_secs(30),
            Command::new(Cli::current().program)
                .args(["logs", "--tail", "1000", id])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("Docker logs timed out")??;
        ensure!(out.status.success(), "cannot read Docker logs");
        let mut bytes = out.stdout;
        bytes.extend(out.stderr);
        bytes.truncate(1024 * 1024);
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
    pub async fn archive(id: &str, paths: &Paths) -> Result<()> {
        let file = paths.home.join("logs").join(format!("{id}.tar"));
        // Docker cp creates a bounded archive on stdout; stream to disk and cap size.
        use tokio::io::AsyncReadExt;
        let mut child = Command::new(Cli::current().program)
            .args([
                "cp",
                &format!("{id}:/home/runner/actions-runner/_diag/."),
                "-",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let result: Result<()> = tokio::time::timeout(Duration::from_secs(30), async {
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("missing Docker stdout"))?
                .take(32 * 1024 * 1024 + 1);
            let mut target = tokio::fs::File::create(&file).await?;
            let size = tokio::io::copy(&mut stdout, &mut target).await?;
            target.flush().await?;
            ensure!(
                size <= 32 * 1024 * 1024,
                "diagnostic archive exceeds 32 MiB; export manually before cleanup"
            );
            ensure!(child.wait().await?.success(), "diagnostic archive failed");
            Ok(())
        })
        .await
        .context("diagnostic archive timed out")?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Pool;

    fn run(allow_privilege_escalation: bool) -> Run {
        Run {
            id: "rc-test".into(),
            pool_id: "pool-id".into(),
            pool: Pool {
                name: "build".into(),
                organization: String::new(),
                repository: Some("octocat/project".into()),
                auth: "team".into(),
                labels: vec!["build".into()],
                runner_group: "Default".into(),
                replicas: 1,
                image: crate::config::default_image(),
                docker_socket: false,
                network: None,
                allow_privilege_escalation,
                cpus: None,
                memory: None,
                env: Default::default(),
            },
            generation: 1,
            created_at: 0,
            phase: "creating".into(),
            remote_id: None,
            retiring: false,
            force: false,
            completed_job: false,
            log_saved: false,
            storage: Storage::Bind,
        }
    }

    #[test]
    fn runner_containers_block_privilege_escalation_unless_the_pool_allows_it() {
        let paths = Paths::new(std::env::temp_dir().join("runnerctl-args-test")).unwrap();
        let blocked = Docker::create_args("manager", &run(false), &paths, None).unwrap();
        assert!(
            blocked
                .windows(2)
                .any(|w| w == ["--security-opt", "no-new-privileges:true"])
        );
        let allowed = Docker::create_args("manager", &run(true), &paths, None).unwrap();
        assert!(!allowed.iter().any(|a| a.contains("no-new-privileges")));
    }
    #[test]
    fn docker_socket_pools_use_the_host_network_unless_set_to_bridge() {
        let paths = Paths::new(std::env::temp_dir().join("runnerctl-args-test")).unwrap();
        let host = |run: &Run| {
            Docker::create_args("manager", run, &paths, None)
                .unwrap()
                .windows(2)
                .any(|w| w == ["--network", "host"])
        };
        let mut run = run(false);
        assert!(!host(&run));
        run.pool.network = Some(Network::Host);
        assert!(host(&run));
        run.pool.network = None;
        run.pool.docker_socket = true;
        assert!(host(&run));
        run.pool.network = Some(Network::Bridge);
        let args = Docker::create_args("manager", &run, &paths, None).unwrap();
        assert!(!args.iter().any(|a| a == "--network"));
        assert!(
            args.iter()
                .any(|a| a == "/var/run/docker.sock:/var/run/docker.sock")
        );
    }
    #[test]
    fn resource_limits_are_passed_to_docker_create_only_when_set() {
        let paths = Paths::new(std::env::temp_dir().join("runnerctl-args-test")).unwrap();
        let mut run = run(false);
        let unlimited = Docker::create_args("manager", &run, &paths, None).unwrap();
        assert!(!unlimited.iter().any(|a| a == "--cpus" || a == "--memory"));

        run.pool.cpus = Some(1.5);
        run.pool.memory = Some("512m".into());
        let limited = Docker::create_args("manager", &run, &paths, None).unwrap();
        assert!(limited.windows(2).any(|w| w == ["--cpus", "1.5"]));
        assert!(limited.windows(2).any(|w| w == ["--memory", "512m"]));
    }
    #[test]
    fn pool_env_reaches_runner_containers_as_env_args() {
        let paths = Paths::new(std::env::temp_dir().join("runnerctl-args-test")).unwrap();
        let mut run = run(false);
        run.pool.env.insert(
            "JAVA_TOOL_OPTIONS".into(),
            "-Djava.net.preferIPv4Stack=true".into(),
        );
        run.pool.env.insert("EMPTY".into(), String::new());
        let args = Docker::create_args("manager", &run, &paths, None).unwrap();
        for entry in [
            "JAVA_TOOL_OPTIONS=-Djava.net.preferIPv4Stack=true",
            "EMPTY=",
        ] {
            assert!(args.windows(2).any(|w| w == ["--env", entry]), "{entry}");
        }
        assert_eq!(args.last().unwrap(), &run.pool.image);
    }
    #[test]
    fn volume_runs_mount_no_host_path_and_share_the_daemon_path() {
        let paths = Paths::new(std::env::temp_dir().join("runner ctl-args-test")).unwrap();
        let mut run = run(false);
        run.storage = Storage::Volume;
        run.pool.docker_socket = true;
        let mountpoint = "/var/lib/docker/volumes/rc-test-runtime/_data";
        let args = Docker::create_args("manager", &run, &paths, Some(mountpoint)).unwrap();
        let volumes: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "--volume")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(
            volumes,
            [
                "rc-test:/run/runnerctl",
                "rc-test-runtime:/var/lib/docker/volumes/rc-test-runtime/_data",
                SOCKET
            ]
        );
        let root = format!("RUNNER_ROOT={mountpoint}");
        assert!(args.contains(&root) && args.contains(&"RUNNER_UID=0".into()));
    }
    #[test]
    fn bootstrap_archive_keeps_the_token_private() {
        let bytes = bootstrap_archive("secret").unwrap();
        let mut archive = tar::Archive::new(bytes.as_slice());
        let entries: Vec<(String, u32, u64)> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let header = entry.header();
                (
                    entry.path().unwrap().display().to_string(),
                    header.mode().unwrap(),
                    header.uid().unwrap(),
                )
            })
            .collect();
        assert_eq!(entries, [("token".into(), 0o600, 0)]);
    }
}
