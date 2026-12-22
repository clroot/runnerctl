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
    io::ErrorKind,
    path::{Path, PathBuf},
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
/// with Docker VMM. A distribution with its own Docker Engine keeps using it even while it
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
        || !socket_absent(Path::new("/var/run/docker.sock"))
    {
        return None;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    find_windows_cli(std::env::split_paths(&path), Path::new("/mnt/c"))
}

/// Whether nothing listens on the socket. Other failures, such as missing permission, belong
/// to a daemon that is there.
#[cfg(unix)]
fn socket_absent(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_err_and(|error| {
        matches!(
            error.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused
        )
    })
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
}
