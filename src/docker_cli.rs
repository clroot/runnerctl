// Which docker CLI reaches the daemon, and so how runners share files with it.
//
// Linux, macOS and Docker Desktop's WSL integration resolve host paths, so runners use
// directories under --home. The Windows CLI talks to a VM that sees Windows drives only
// through file sharing: slow, without Unix ownership, at a path that depends on the engine,
// and with Docker VMM never for files inside a WSL distribution. Its runners use a Docker
// volume instead, which the daemon sees at the same path with every engine.
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
#[cfg(unix)]
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Where a runner keeps its bootstrap files, runtime and workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Storage {
    /// A directory under --home. State saved before volumes existed has only these.
    #[default]
    Bind,
    /// Docker volumes named after the runner.
    Volume,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cli {
    pub program: OsString,
    pub storage: Storage,
}
impl Cli {
    fn new(program: OsString) -> Self {
        let windows = cfg!(windows)
            || program
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".exe");
        Self {
            program,
            storage: if windows {
                Storage::Volume
            } else {
                Storage::Bind
            },
        }
    }
    /// Looked up for every command: Docker Desktop can switch engines while the manager runs.
    pub fn current() -> Self {
        if let Some(program) = std::env::var_os("RUNNERCTL_DOCKER").filter(|p| !p.is_empty()) {
            return Self::new(program);
        }
        #[cfg(unix)]
        if let Some(program) = windows_cli() {
            return Self::new(program.into());
        }
        Self::new("docker".into())
    }
}

#[cfg(unix)]
pub fn wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        // systemd services have no WSL variables, and systemd can rename the interop entry.
        || std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|release| release.contains("microsoft-standard-WSL2"))
}

/// Docker Desktop's docker.exe, when this is a WSL distribution without a Docker socket, as
/// with Docker VMM, or with one that something relays to that VM. A distribution with its own Docker Engine keeps using it even while it
/// is down: another daemon would report that engine's runners as gone.
#[cfg(unix)]
fn windows_cli() -> Option<PathBuf> {
    if !wsl()
        || std::env::var_os("DOCKER_HOST").is_some()
        || std::env::var_os("DOCKER_CONTEXT").is_some()
        || [
            "/usr/bin/dockerd",
            "/usr/local/bin/dockerd",
            "/snap/bin/dockerd",
        ]
        .iter()
        .any(|path| Path::new(path).exists())
    {
        return None;
    }
    let socket = Path::new("/var/run/docker.sock");
    if !relayed(socket) && !socket_absent(socket) {
        return None;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    find_windows_cli(std::env::split_paths(&path), Path::new("/mnt/c"))
}

/// Whether nothing listens on the socket. Other failures, such as missing permission, belong
/// to a daemon that is there.
#[cfg(unix)]
fn socket_absent(path: &Path) -> bool {
    UnixStream::connect(path).is_err_and(|error| {
        matches!(
            error.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused
        )
    })
}

/// Whether the socket leads to Docker Desktop in a VM other than WSL's, which cannot
/// bind-mount files of this distribution. The answer is kept for a while: a relay can start
/// a process for every connection.
#[cfg(unix)]
fn relayed(socket: &Path) -> bool {
    struct Known {
        socket: (u64, u64),
        relayed: bool,
        until: Instant,
    }
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let Ok(metadata) = std::fs::metadata(socket) else {
        return false;
    };
    let id = (metadata.dev(), metadata.ino());
    let mut known = KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    let last = known.as_ref().filter(|known| known.socket == id);
    if let Some(last) = last.filter(|last| Instant::now() < last.until) {
        return last.relayed;
    }
    let answer = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .and_then(|kernel| in_other_vm(&daemon_version(socket).ok()?, kernel.trim()));
    // While the daemon is down, keep what it last said and ask again soon.
    let relayed = answer.unwrap_or_else(|| last.is_some_and(|last| last.relayed));
    let keep = Duration::from_secs(if answer.is_some() { 60 } else { 5 });
    *known = Some(Known {
        socket: id,
        relayed,
        until: Instant::now() + keep,
    });
    relayed
}

/// The daemon's reply to GET /version, asked without a docker CLI: systemd services may
/// have none on PATH.
#[cfg(unix)]
fn daemon_version(socket: &Path) -> std::io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(socket)?;
    let timeout = Some(Duration::from_secs(3));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    // HTTP/1.0 gives an unchunked body that ends with the connection.
    stream.write_all(b"GET /version HTTP/1.0\r\nHost: docker\r\n\r\n")?;
    let mut reply = Vec::new();
    stream.take(1024 * 1024).read_to_end(&mut reply)?;
    Ok(reply)
}

/// All WSL2 distributions, and Docker Desktop's WSL 2 engine, run on one kernel. None when
/// the reply is not a Docker version.
#[cfg(unix)]
fn in_other_vm(reply: &[u8], kernel: &str) -> Option<bool> {
    let body = reply.windows(4).position(|bytes| bytes == b"\r\n\r\n")? + 4;
    let version: serde_json::Value = serde_json::from_slice(&reply[body..]).ok()?;
    let daemon = version["KernelVersion"].as_str()?;
    let desktop = version["Platform"]["Name"]
        .as_str()
        .is_some_and(|name| name.starts_with("Docker Desktop"));
    Some(desktop && daemon != kernel)
}

/// systemd services do not get the Windows PATH, so also look where Docker Desktop installs.
#[cfg(unix)]
fn find_windows_cli(path: impl Iterator<Item = PathBuf>, drive: &Path) -> Option<PathBuf> {
    let all_users = drive.join("Program Files/Docker/Docker/resources/bin");
    if let Some(found) = path
        .chain([all_users])
        .map(|directory| directory.join("docker.exe"))
        .find(|file| file.is_file())
    {
        return Some(found);
    }
    let mut per_user = std::fs::read_dir(drive.join("Users"))
        .ok()?
        .flatten()
        .map(|user| {
            user.path()
                .join("AppData/Local/Programs/DockerDesktop/resources/bin/docker.exe")
        })
        .filter(|file| file.is_file());
    let found = per_user.next()?;
    // Do not guess between the installations of several Windows users.
    per_user.next().is_none().then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_windows_cli_uses_volumes() {
        let exe = Cli::new("/mnt/c/Docker/docker.exe".into());
        assert_eq!(exe.storage, Storage::Volume);
        let native = if cfg!(windows) {
            Storage::Volume
        } else {
            Storage::Bind
        };
        assert_eq!(Cli::new("docker".into()).storage, native);
    }
    #[cfg(unix)]
    #[test]
    fn windows_cli_is_found_on_path_then_in_docker_desktop_installations() {
        let dir = tempfile::tempdir().unwrap();
        let drive = dir.path().join("c");
        let install = |directory: PathBuf| {
            std::fs::create_dir_all(&directory).unwrap();
            let file = directory.join("docker.exe");
            std::fs::write(&file, "").unwrap();
            file
        };
        let per_user = "AppData/Local/Programs/DockerDesktop/resources/bin";
        let find = |path: Vec<PathBuf>| find_windows_cli(path.into_iter(), &drive);
        assert_eq!(find(vec![]), None);
        let one = install(drive.join("Users/one").join(per_user));
        assert_eq!(find(vec![]), Some(one));
        install(drive.join("Users/two").join(per_user));
        assert_eq!(find(vec![]), None, "ambiguous");
        let all = install(drive.join("Program Files/Docker/Docker/resources/bin"));
        assert_eq!(find(vec![]), Some(all));
        let listed = install(dir.path().join("bin"));
        assert_eq!(find(vec![dir.path().join("bin")]), Some(listed));
    }
    #[cfg(unix)]
    #[test]
    fn a_missing_or_stale_socket_is_absent_and_a_listening_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        assert!(socket_absent(&path));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(!socket_absent(&path));
        drop(listener);
        assert!(socket_absent(&path));
    }
    #[cfg(unix)]
    #[test]
    fn only_docker_desktop_on_another_kernel_is_in_another_vm() {
        let wsl = "6.18.58.1-microsoft-standard-WSL2";
        let reply = |platform: &str, kernel: &str| {
            let body = serde_json::json!({"Platform": {"Name": platform}, "KernelVersion": kernel});
            in_other_vm(format!("HTTP/1.0 200 OK\r\n\r\n{body}").as_bytes(), wsl)
        };
        let desktop = "Docker Desktop 4.103.0 (249122)";
        assert_eq!(reply(desktop, "7.0.14-linuxkit"), Some(true));
        assert_eq!(reply(desktop, wsl), Some(false));
        // Another machine's engine, for example through an SSH tunnel.
        assert_eq!(
            reply("Docker Engine - Community", "6.8.0-generic"),
            Some(false)
        );
        assert_eq!(in_other_vm(b"", wsl), None);
        assert_eq!(in_other_vm(b"HTTP/1.0 502 Bad\r\n\r\nno", wsl), None);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn a_relayed_socket_is_recognized_and_asked_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        assert!(!relayed(&path));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // One reply only: a second question would find no daemon.
        let daemon = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 512];
            let length = stream.read(&mut request).unwrap();
            assert!(request[..length].starts_with(b"GET /version "));
            stream
                .write_all(b"HTTP/1.0 200 OK\r\n\r\n{\"Platform\":{\"Name\":\"Docker Desktop 4\"},\"KernelVersion\":\"other\"}")
                .unwrap();
        });
        assert!(relayed(&path));
        daemon.join().unwrap();
        assert!(relayed(&path));
    }
}
