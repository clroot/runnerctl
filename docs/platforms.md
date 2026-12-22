# macOS and Windows

Runners are Linux containers. On macOS and Windows, Docker runs them in a Linux VM, so jobs see a Linux runner (arm64 on Apple silicon). Workflows that need a macOS or Windows runner, such as Xcode builds, cannot use these pools.

## macOS

Install OrbStack or Docker Desktop and keep it running. With Homebrew:

```bash
brew install clroot/tap/runnerctl
runnerctl image pull
```

Without Homebrew, install the Xcode Command Line Tools (`xcode-select --install`) for the linker and Rust/Cargo 1.85 or later, then:

```bash
cargo install runnerctl --locked
runnerctl image pull
```

The [first runner](../README.md#your-first-runner) steps are the same as on Linux. `service install` creates the LaunchAgent `~/Library/LaunchAgents/io.runnerctl.manager.plist`:

- It runs while you are logged in. Docker Desktop and OrbStack also need a logged-in user, so an unattended Mac needs automatic login and its Docker app set to open at login.
- It writes its log to `<home>/manager.log`.
- It records `PATH`, `DOCKER_HOST`, `DOCKER_CONTEXT` and `DOCKER_CONFIG` from the shell that runs `service install`. Run it again after switching Docker apps or contexts.
- macOS privacy protection blocks agents from Desktop, Documents, Downloads and iCloud Drive, so `service install` refuses a binary or `--home` in those folders. The defaults, Homebrew or `~/.cargo/bin` and `~/.config/runnerctl`, are fine.
- `service uninstall` stops and disables the agent and keeps the plist.

Docker Desktop shares only some folders with its VM: `/Users`, `/Volumes`, `/private`, `/tmp` and `/var/folders` by default. Keep `--home` in one of them. `runnerctl doctor` fails its `docker:bind` check when the daemon cannot read the home directory through a bind mount.

### Docker socket pools on macOS

`--docker-socket` pools use the VM's network and Docker daemon. Docker's file sharing maps the runner workspace to the same path inside the VM, so job and service containers see the workspace as on Linux. Files created in containers belong to your macOS user, so cleanup does not need the ownership repair used on Linux.

OrbStack passed the local checks in [compatibility](compatibility.md), including a service reached through a random published port. Docker Desktop has not been validated. Its host networking setting (Settings > Resources > Network, 4.34 and later) is the first thing to check if jobs cannot reach service containers. If a job cannot reach a service on its reported port, map a fixed host port such as `5432:5432`.

Docker Desktop and OrbStack restart their VM when the app restarts or updates. runnerctl reads the VM's boot time, so runners stopped that way are replaced without failure backoff.

## Windows

Windows has two setups, both with Docker Desktop in Linux containers mode: runnerctl inside a WSL2 Linux distribution, or [natively](#windows-in-command-prompt-or-powershell) in Command Prompt or PowerShell. Use one of them for a given `--home`. WSL2 behaves like Linux; the native setup needs no Linux distribution or systemd.

### WSL2

Run runnerctl inside a WSL2 Linux distribution, with Docker Desktop's WSL integration as its Docker host. This section describes the WSL 2 engine; for the other engine, see [Docker VMM](#docker-vmm).

1. Install a WSL2 distribution such as Ubuntu and Docker Desktop 4.30 or later. Enable the distribution in Settings > Resources > WSL integration. Docker Desktop 4.28 and 4.29 broke workspace bind mounts made from inside containers, which `--docker-socket` pools rely on.
2. Enable systemd in the distribution. Add this to `/etc/wsl.conf`, run `wsl.exe --shutdown` from Windows, and reopen the distribution:

   ```ini
   [boot]
   systemd=true
   ```

3. Inside the distribution, install `build-essential` and Rust/Cargo 1.85 or later, then run `cargo install runnerctl --locked` and `runnerctl image pull`.
4. Keep `--home` on the distribution's Linux filesystem, such as the default `~/.config/runnerctl`. Windows drives under `/mnt` do not keep the Unix permissions that runnerctl requires for credentials.
5. Follow the [first runner](../README.md#your-first-runner) steps. `service install` and `sudo loginctl enable-linger "$USER"` work as on Linux.

WSL stops an idle distribution after 15 seconds by default, even while a systemd service runs. To keep the manager running, add this to `%UserProfile%\.wslconfig` and run `wsl.exe --shutdown`:

```ini
[general]
instanceIdleTimeout=-1
```

WSL and Docker Desktop both need a signed-in Windows user. For an unattended PC, enable automatic sign-in, set Docker Desktop to start when you sign in, and start the distribution at sign-in, for example with a Task Scheduler task that runs `wsl.exe -d Ubuntu --exec true`.

The same Docker socket notes as on macOS apply: Docker Desktop maps workspace paths from the distribution for containers that jobs create. With Docker Desktop's default settings, a shell job cannot reach a service container through its published port on `localhost`, because the port is published only on the Windows side. Enable host networking (Settings > Resources > Network); with it, the full [compatibility suite](compatibility.md) passed. Otherwise run such jobs as container jobs and reach services by name. See [compatibility](compatibility.md) for the validated versions.

#### Java and Gradle builds

With host networking on, Docker Desktop 4.95.0 (WSL2 backend) does not route a JVM's connection to `127.0.0.1` inside a host-network runner. Java opens IPv6 sockets and connects to the IPv4-mapped address, so a JVM cannot reach a port that another process in the same runner listens on, although other programs can. Gradle fails with `Could not connect to the Gradle daemon`, even with `--no-daemon`, and its worker processes and the Kotlin compiler daemon fail the same way.

`JAVA_TOOL_OPTIONS=-Djava.net.preferIPv4Stack=true` is not enough: Gradle starts worker daemons, which plugins such as ktlint use, without the build's environment variables. Run JVM builds on a bridge-network pool instead, and let Testcontainers reach the ports it publishes through Docker Desktop's host name:

```toml
network = "bridge"

[pools.env]
TESTCONTAINERS_HOST_OVERRIDE = "host.docker.internal"
```

Without the override, Testcontainers connects to the bridge gateway (`172.17.0.1`), where Docker Desktop does not publish container ports. On such a pool, a Gradle build with ktlint workers, the Kotlin compiler daemon and a Testcontainers MariaDB test passed. Jobs on it cannot reach `services:` through `localhost`. Native Windows uses the same Docker Desktop VM but was not checked.

### Windows in Command Prompt or PowerShell

1. Install Docker Desktop 4.30 or later and keep it in Linux containers mode. For its VM engine, see [Docker VMM](#docker-vmm).
2. Install Rust/Cargo 1.85 or later with [rustup](https://rustup.rs) and the Visual Studio C++ build tools it offers, then run `cargo install runnerctl --locked` and `runnerctl image pull`.
3. Follow the [first runner](../README.md#your-first-runner) steps in Command Prompt or PowerShell.

When Smart App Control is on (Windows Security > App & browser control), Windows can refuse to start `runnerctl.exe` with "An Application Control policy has blocked this file", because a program you build yourself has no signature or reputation. Smart App Control has no per-program exception; use the WSL2 setup instead, or turn Smart App Control off.

The default home is `%LOCALAPPDATA%\runnerctl`. When runnerctl first uses a home directory, it replaces the inherited permissions with access for you, SYSTEM and Administrators only, the counterpart of mode 0700. Credential and private key files referenced with `file:` need the same restriction. This command sets it:

```powershell
icacls C:\path\to\key.pem /inheritance:r /grant:r "${env:USERNAME}:F"
```

The CLI reaches the manager through a named pipe that only you and SYSTEM can open. Its random name is stored in `<home>\manager.pipe`.

`service install` registers the scheduled task `runnerctl-manager` and starts it:

- It runs while you are signed in, like Docker Desktop, and starts at each sign-in. For an unattended PC, enable automatic sign-in and set Docker Desktop to start when you sign in.
- It runs without a window through `conhost.exe --headless`, writes its log to `<home>\manager.log`, and restarts the manager 10 seconds after a failure.
- It sees the environment variables of your Windows account, not those of the shell that runs `service install`. Set `DOCKER_HOST` or a `--env` credential variable as a user environment variable.
- Creating the task does not need administrator rights.
- `service uninstall` stops and disables the task and keeps it. `schtasks /delete /tn runnerctl-manager /f` removes it.

Runners keep their token, and with `--docker-socket` their runtime and workspace, in Docker volumes named after the runner, with the WSL 2 engine and with Docker VMM. Nothing is bind-mounted from Windows, so no folder has to be shared and `--home` can contain spaces. `--docker-socket` pools give jobs the volume's path in Docker Desktop's VM, for example `/var/lib/docker/volumes/rc-...-runtime/_data`, and containers that jobs start see the same files. The volumes are removed with the runner. `runnerctl doctor` checks this path as `docker:volume` when a Docker socket pool exists.

### Docker VMM

[Docker VMM](https://docs.docker.com/desktop/features/vmm/) runs containers in a VM separate from WSL. It leaves WSL distributions without a Docker socket and cannot bind-mount files stored in them. When runnerctl in a WSL2 distribution finds no Docker socket, it runs Docker Desktop's `docker.exe` instead and keeps runners in Docker volumes, as on native Windows. `--home` stays where it is. This needs WSL interop, which is on by default. A distribution with its own Docker Engine, or with `DOCKER_HOST` or `DOCKER_CONTEXT` set, is left alone.

You can relay `/var/run/docker.sock` in the distribution to Docker VMM for other tools, for example with `docker.exe system dial-stdio`. runnerctl recognizes Docker Desktop behind such a socket by its kernel, which differs from WSL's, and still uses `docker.exe` and volumes: the relay carries API calls, not files.

The local checks pass with Docker VMM, and runners register and come online; the real GitHub suite has not run on it. See [compatibility](compatibility.md).

To switch:

1. Drain the pools while the old engine still runs: `runnerctl stop --all --wait --timeout 30m`. An idle runner can wait for one last job; add `--force` to end it. Containers left behind stay on the old engine's disk, and count toward `max_runners` if you switch back.
2. A per-user Docker Desktop installation cannot enable Windows Hypervisor Platform. If it is off, run this as administrator and restart Windows: `Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All`.
3. In Docker Desktop, choose Settings > General > Virtual Machine Manager > Docker VMM. Set CPU and memory under Settings > VM resources; `.wslconfig` no longer applies to containers.
4. Images, containers and volumes do not move between engines. Pull or build the pools' images again: `runnerctl image pull`, plus any other image that `runnerctl pool list` shows. Back up databases in other containers before switching.
5. Run `runnerctl doctor`, then `runnerctl start --all`.

Ports that containers publish open on Windows. With WSL's default NAT networking, programs in a distribution no longer reach them at `localhost`, unlike with the WSL 2 engine; turn on WSL's [mirrored networking](https://learn.microsoft.com/windows/wsl/networking#mirrored-mode-networking) to reach them there again. Add this to `%UserProfile%\.wslconfig`, run `wsl --shutdown` from Windows, and reopen the distribution:

```ini
[wsl2]
networkingMode=mirrored
```

Runners are not affected by either mode.

runnerctl looks for `docker.exe` on `PATH` and in Docker Desktop's default folders on `C:`. For another location, set `RUNNERCTL_DOCKER` to its full path for both the CLI and the service, for example with `systemctl --user edit runnerctl.service`:

```ini
[Service]
Environment="RUNNERCTL_DOCKER=/mnt/d/Docker/resources/bin/docker.exe"
```

## Checking a Docker setup

From a clone of this repository, on the machine and Docker runtime you plan to use:

```bash
docker build -t local/runnerctl-test-base:1 runner
docker build -t local/runnerctl-test:1 -f tests/Dockerfile .
bash tests/entrypoint.sh
bash tests/docker-socket.sh
cargo test --locked docker_ -- --ignored
```

On native Windows, run the same commands in PowerShell, with `tests\docker-socket.ps1` in place of `tests/docker-socket.sh`. The entrypoint test needs bash, so run it in WSL2 or on Linux.

With Docker VMM and runnerctl in WSL2, skip the two shell scripts: they bind-mount from the distribution or need its socket. The `docker_` tests cover the same workspace sharing.

`tests/docker-socket.sh` checks `--docker-socket` requirements without GitHub: the non-root runner reaches the daemon, and a container it starts shares its workspace through the same path. Then run the [real GitHub compatibility suite](../tests/README.md#real-github-compatibility-suite) with a dedicated pool.
