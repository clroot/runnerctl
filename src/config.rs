use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    #[serde(default)]
    pub auth: BTreeMap<String, Auth>,
    #[serde(default)]
    pub manager: Manager,
    #[serde(default)]
    pub pools: Vec<Pool>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credential: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<AppAuth>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AppAuth {
    pub app_id: String,
    pub installation_id: u64,
    pub private_key: String,
}
impl Auth {
    pub fn pat(credential: String) -> Self {
        Self {
            credential,
            app: None,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Manager {
    pub poll_interval_seconds: u64,
    pub max_runners: u32,
    pub max_parallel_creates: u32,
    pub log_retention_days: u64,
}
impl Default for Manager {
    fn default() -> Self {
        Self {
            poll_interval_seconds: 30,
            max_runners: 16,
            max_parallel_creates: 1,
            log_retention_days: 7,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub organization: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub auth: String,
    pub labels: Vec<String>,
    #[serde(default = "default_group")]
    pub runner_group: String,
    pub replicas: u32,
    #[serde(default = "default_image")]
    pub image: String,
    #[serde(default)]
    pub docker_socket: bool,
    /// Docker network for the runner containers. Unset uses the host network for Docker socket
    /// pools and Docker's default bridge network otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    /// Let processes in the runner container gain privileges (for example through sudo).
    /// Runner containers otherwise start with `no-new-privileges`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_privilege_escalation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// Environment variables for the runner containers. Jobs on the runner inherit them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Host,
    Bridge,
}
/// Variables the manager passes to every runner container for registration and the workspace.
pub const RESERVED_ENV: [&str; 8] = [
    "GITHUB_ORG",
    "GITHUB_URL",
    "RUNNER_GROUP",
    "RUNNER_LABELS",
    "RUNNER_NAME",
    "RUNNER_ROOT",
    "RUNNER_SCOPE",
    "RUNNER_UID",
];
fn valid_env_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !s.as_bytes()[0].is_ascii_digit()
}
/// Parses `KEY=VALUE` from the command line. The value may be empty or contain `=`.
pub fn parse_env(entry: &str) -> Result<(String, String)> {
    let (key, value) = entry
        .split_once('=')
        .context("environment variables must use KEY=VALUE")?;
    Ok((key.into(), value.into()))
}
impl Pool {
    pub fn network(&self) -> Network {
        self.network.unwrap_or(if self.docker_socket {
            Network::Host
        } else {
            Network::Bridge
        })
    }
    pub fn target(&self) -> &str {
        self.repository.as_deref().unwrap_or(&self.organization)
    }
    pub fn api_scope(&self) -> String {
        match &self.repository {
            Some(repo) => format!("/repos/{repo}"),
            None => format!("/orgs/{}", self.organization),
        }
    }
    pub fn url(&self) -> String {
        format!("https://github.com/{}", self.target())
    }
}
fn default_group() -> String {
    "Default".into()
}
pub fn default_image() -> String {
    format!(
        "ghcr.io/clroot/runnerctl-runner:v{}",
        env!("CARGO_PKG_VERSION")
    )
}
pub fn validate_image(image: &str) -> Result<()> {
    ensure!(
        !image.is_empty() && !image.starts_with('-') && !image.chars().any(char::is_whitespace),
        "invalid image"
    );
    ensure!(
        image.contains('@') || image.rsplit('/').next().unwrap_or_default().contains(':'),
        "pin image with a version tag or digest"
    );
    ensure!(
        !image.ends_with(":latest"),
        "latest image tag is not allowed; pin a version"
    );
    Ok(())
}
pub fn valid_org(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 39
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && s.as_bytes()[0].is_ascii_alphanumeric()
}
pub fn valid_repo(s: &str) -> bool {
    s.split_once('/').is_some_and(|(owner, repo)| {
        valid_org(owner)
            && !repo.is_empty()
            && repo.len() <= 100
            && !matches!(repo, "." | "..")
            && repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    })
}
fn validate_reference(reference: &str) -> Result<()> {
    if let Some(p) = reference.strip_prefix("file:") {
        ensure!(
            Path::new(p).is_absolute(),
            "credential file must be absolute"
        );
    } else if let Some(e) = reference.strip_prefix("env:") {
        ensure!(
            !e.is_empty() && e.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid credential environment reference"
        );
    } else {
        bail!("credential must use file: or env:");
    }
    Ok(())
}
pub fn format_limits(cpus: Option<f64>, memory: Option<&str>) -> String {
    match (cpus, memory) {
        (Some(cpus), Some(memory)) => format!("cpus {cpus}, memory {memory}"),
        (Some(cpus), None) => format!("cpus {cpus}, memory unlimited"),
        (None, Some(memory)) => format!("cpus unlimited, memory {memory}"),
        (None, None) => "unlimited".into(),
    }
}
pub fn memory_bytes(s: &str) -> Result<u64> {
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let value: u64 = s[..split]
        .parse()
        .context("memory must be an integer with optional b/k/m/g suffix")?;
    let multiplier = match s[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" => 1024,
        "m" => 1024 * 1024,
        "g" => 1024 * 1024 * 1024,
        _ => bail!("memory must use b/k/m/g suffix"),
    };
    let bytes = value
        .checked_mul(multiplier)
        .context("memory limit too large")?;
    ensure!(bytes >= 6 * 1024 * 1024, "memory must be at least 6 MiB");
    Ok(bytes)
}
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && s.as_bytes()[0].is_ascii_alphanumeric()
}
impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: 1,
            auth: BTreeMap::new(),
            manager: Manager::default(),
            pools: vec![],
        }
    }
}
impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let c: Self = toml::from_str(text).context("invalid config TOML")?;
        c.validate()?;
        Ok(c)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema_version == 1, "unsupported schema_version");
        ensure!(
            (5..=3600).contains(&self.manager.poll_interval_seconds),
            "poll interval must be 5..3600 seconds"
        );
        ensure!(
            self.manager.max_runners > 0
                && self.manager.max_parallel_creates > 0
                && self.manager.max_parallel_creates <= self.manager.max_runners,
            "invalid manager capacity"
        );
        let mut names = BTreeSet::new();
        for (name, auth) in &self.auth {
            ensure!(valid_name(name), "invalid auth profile name");
            if let Some(app) = &auth.app {
                ensure!(
                    auth.credential.is_empty(),
                    "choose PAT or GitHub App authentication, not both"
                );
                ensure!(
                    app.installation_id > 0
                        && !app.app_id.is_empty()
                        && app.app_id.len() <= 64
                        && app
                            .app_id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                    "invalid GitHub App identity"
                );
                validate_reference(&app.private_key)?;
            } else {
                validate_reference(&auth.credential)?;
            }
        }
        for p in &self.pools {
            ensure!(
                valid_name(&p.name) && names.insert(&p.name),
                "invalid or duplicate pool name: {}",
                p.name
            );
            match &p.repository {
                Some(repo) => ensure!(
                    p.organization.is_empty() && valid_repo(repo),
                    "invalid repository or both organization/repository set"
                ),
                None => ensure!(valid_org(&p.organization), "invalid organization"),
            }
            ensure!(
                p.repository.is_none() || p.runner_group == "Default",
                "runner groups are only available for organization pools"
            );
            if let Some(cpus) = p.cpus {
                ensure!(
                    cpus.is_finite() && cpus >= 0.01,
                    "cpus must be finite and at least 0.01"
                );
            }
            if let Some(memory) = &p.memory {
                memory_bytes(memory)?;
            }
            ensure!(
                self.auth.contains_key(&p.auth),
                "unknown auth profile: {}",
                p.auth
            );
            ensure!(
                !p.labels.is_empty() && p.labels.len() < 100,
                "pool needs 1..99 custom labels"
            );
            ensure!(
                p.labels.iter().all(|l| !l.trim().is_empty()
                    && l.len() <= 255
                    && !l.contains([',', '\n', '\r'])
                    && !l.starts_with("pool:")),
                "invalid or reserved label"
            );
            ensure!(
                !p.runner_group.trim().is_empty() && !p.runner_group.contains(['\n', '\r']),
                "invalid runner group"
            );
            validate_image(&p.image)?;
            for (key, value) in &p.env {
                ensure!(
                    valid_env_name(key),
                    "invalid environment variable name: {key}"
                );
                ensure!(
                    !RESERVED_ENV.contains(&key.as_str()),
                    "{key} is set by runnerctl and cannot be overridden"
                );
                ensure!(
                    !value.contains(['\0', '\n', '\r']),
                    "environment variable {key} must be a single line"
                );
            }
        }
        ensure!(
            self.pools
                .iter()
                .map(|p| u64::from(p.replicas))
                .sum::<u64>()
                <= u64::from(self.manager.max_runners),
            "sum of replicas exceeds max_runners (including stopped pools)"
        );
        Ok(())
    }
    pub fn warnings(&self) -> Vec<String> {
        let mut out = vec![];
        if self.manager.max_parallel_creates > 1 {
            out.push("Provisioning is serialized; max_parallel_creates values above 1 do not enable concurrency".into());
        }
        for (i, a) in self.pools.iter().enumerate() {
            for b in self.pools.iter().skip(i + 1) {
                if a.api_scope() == b.api_scope() && a.labels.iter().any(|l| b.labels.contains(l)) {
                    out.push(format!(
                        "{} and {} share routing labels; use pool:<name> to target a pool",
                        a.name, b.name
                    ));
                }
            }
        }
        out
    }
}
#[derive(Clone)]
pub struct Paths {
    pub home: PathBuf,
}
impl Paths {
    pub fn new(home: PathBuf) -> Result<Self> {
        let home = if home.is_absolute() {
            home
        } else {
            std::env::current_dir()?.join(home)
        };
        Ok(Self { home })
    }
    pub fn prepare(&self) -> Result<()> {
        secure_dir(&self.home)?;
        secure_dir(&self.home.join("credentials"))?;
        secure_dir(&self.home.join("runs"))?;
        secure_dir(&self.home.join("logs"))
    }
    pub fn config(&self) -> PathBuf {
        self.home.join("config.toml")
    }
    /// The manager's Unix socket, or on Windows a file naming its named pipe.
    pub fn socket(&self) -> PathBuf {
        if cfg!(windows) {
            self.home.join("manager.pipe")
        } else {
            self.home.join("manager.sock")
        }
    }
}
/// The default --home: XDG_CONFIG_HOME or ~/.config, or %LOCALAPPDATA% on Windows.
pub fn default_home() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
    };
    base.unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
    })
    .join("runnerctl")
}
pub fn secure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "directory must not be a symlink"
    );
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    // Resetting a DACL rewrites every inherited entry below it, so do it only once.
    #[cfg(windows)]
    if !crate::windows::private_path(path)? {
        crate::windows::restrict(path, true)?;
    }
    Ok(())
}
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    let mut f = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    f.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    #[cfg(windows)]
    crate::windows::restrict(f.path(), false)?;
    f.write_all(data)?;
    f.as_file().sync_all()?;
    f.persist(path).map_err(|e| e.error)?;
    // Windows cannot open a directory as a file; NTFS journals the rename itself.
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}
#[cfg(unix)]
fn open_private(path: &str) -> Result<fs::File> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .context("cannot open credential file")?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "credential must be a regular file with mode 0600"
    );
    Ok(f)
}
#[cfg(windows)]
fn open_private(path: &str) -> Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    // Opening the reparse point itself makes a symlink fail the regular-file check.
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .context("cannot open credential file")?;
    ensure!(
        f.metadata()?.is_file() && crate::windows::private_file(&f)?,
        "credential must be a regular file only you can access; run icacls \"{path}\" /inheritance:r /grant:r \"%USERNAME%:F\""
    );
    Ok(f)
}
pub fn credential(auth: &Auth) -> Result<String> {
    let value = secret(&auth.credential, 16384)?;
    ensure!(
        !value.chars().any(char::is_whitespace),
        "invalid token contents"
    );
    Ok(value)
}
pub fn secret(reference: &str, max_bytes: u64) -> Result<String> {
    let value = if let Some(path) = reference.strip_prefix("file:") {
        let mut f = open_private(path)?;
        use std::io::Read;
        let mut value = String::new();
        (&mut f).take(max_bytes + 1).read_to_string(&mut value)?;
        value
    } else if let Some(name) = reference.strip_prefix("env:") {
        std::env::var(name).context("credential environment variable is missing")?
    } else {
        bail!("invalid credential reference");
    };
    let value = value.trim().to_owned();
    ensure!(
        !value.is_empty() && value.len() as u64 <= max_bytes,
        "invalid credential contents"
    );
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    pub fn fixture() -> Config {
        let mut c = Config::default();
        c.auth.insert(
            "team".into(),
            Auth {
                credential: "env:RUNNERCTL_TEST_TOKEN".into(),
                app: None,
            },
        );
        c.pools.push(Pool {
            name: "validate".into(),
            organization: "test-org".into(),
            repository: None,
            auth: "team".into(),
            labels: vec!["validate".into()],
            runner_group: "Default".into(),
            replicas: 4,
            image: default_image(),
            docker_socket: false,
            network: None,
            allow_privilege_escalation: false,
            cpus: None,
            memory: None,
            env: BTreeMap::new(),
        });
        let mut b = c.pools[0].clone();
        b.name = "build".into();
        b.labels = vec!["build".into()];
        b.replicas = 2;
        c.pools.push(b);
        c
    }
    #[test]
    fn config_roundtrip_and_capacity() {
        let mut c = fixture();
        assert_eq!(Config::parse(&toml::to_string(&c).unwrap()).unwrap(), c);
        c.manager.max_runners = 5;
        assert!(c.validate().is_err());
    }
    #[test]
    fn privilege_escalation_defaults_off_and_is_omitted_until_enabled() {
        let mut c = fixture();
        let text = toml::to_string(&c).unwrap();
        assert!(!text.contains("allow_privilege_escalation"));
        assert!(!Config::parse(&text).unwrap().pools[0].allow_privilege_escalation);
        c.pools[0].allow_privilege_escalation = true;
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("allow_privilege_escalation = true"));
        assert_eq!(Config::parse(&text).unwrap(), c);
    }
    #[test]
    fn pool_env_is_omitted_until_set_and_roundtrips_as_a_table() {
        let mut c = fixture();
        let text = toml::to_string(&c).unwrap();
        assert!(!text.contains("[pools.env]") && !text.contains("env ="));
        c.pools[0].env = BTreeMap::from([
            (
                "JAVA_TOOL_OPTIONS".into(),
                "-Djava.net.preferIPv4Stack=true".into(),
            ),
            ("EMPTY".into(), String::new()),
        ]);
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("JAVA_TOOL_OPTIONS = \"-Djava.net.preferIPv4Stack=true\""));
        assert_eq!(Config::parse(&text).unwrap(), c);
        let inline = toml::to_string(&fixture())
            .unwrap()
            .replace("replicas = 4\n", "replicas = 4\nenv = { A = \"1\" }\n");
        assert_eq!(Config::parse(&inline).unwrap().pools[0].env["A"], "1");
    }
    #[test]
    fn network_defaults_follow_docker_socket_and_explicit_values_roundtrip() {
        let mut c = fixture();
        assert_eq!(c.pools[0].network(), Network::Bridge);
        c.pools[0].docker_socket = true;
        assert_eq!(c.pools[0].network(), Network::Host);
        assert!(!toml::to_string(&c).unwrap().contains("network"));
        c.pools[0].network = Some(Network::Bridge);
        assert_eq!(c.pools[0].network(), Network::Bridge);
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("network = \"bridge\""));
        assert_eq!(Config::parse(&text).unwrap(), c);
        assert!(Config::parse(&text.replace("\"bridge\"", "\"overlay\"")).is_err());
    }
    #[test]
    fn pool_env_rejects_invalid_names_reserved_names_and_line_breaks() {
        for (key, value) in [
            ("", "x"),
            ("1ST", "x"),
            ("WITH-DASH", "x"),
            ("WITH SPACE", "x"),
            ("RUNNER_NAME", "x"),
            ("GITHUB_URL", "x"),
            ("MULTI", "a\nb"),
            ("CARRIAGE", "a\rb"),
            ("NUL", "a\0b"),
        ] {
            let mut c = fixture();
            c.pools[0].env.insert(key.into(), value.into());
            assert!(
                c.validate().is_err(),
                "{key:?}={value:?} should be rejected"
            );
        }
        let mut c = fixture();
        c.pools[0].env.insert("_lower_ok2".into(), "a=b c".into());
        c.validate().unwrap();
    }
    #[test]
    fn env_entries_split_at_the_first_equals_sign() {
        assert_eq!(
            parse_env("A=b=c").unwrap(),
            ("A".to_string(), "b=c".to_string())
        );
        assert_eq!(parse_env("A=").unwrap(), ("A".to_string(), String::new()));
        assert!(parse_env("A").is_err());
    }
    #[test]
    fn reject_ambiguous_and_unsafe_config() {
        let mut c = fixture();
        c.pools[1].name = "validate".into();
        assert!(c.validate().is_err());
        let mut c = fixture();
        c.pools[0].auth = "missing".into();
        assert!(c.validate().is_err());
        let mut c = fixture();
        c.pools[0].labels = vec!["pool:other".into()];
        assert!(c.validate().is_err());
        let mut c = fixture();
        c.pools[0].organization = "../bad".into();
        assert!(c.validate().is_err());
        let mut c = fixture();
        c.pools[0].image = "image:latest".into();
        assert!(c.validate().is_err());
        assert!(Config::parse("schema_version=1\nunknown=true").is_err());
    }
    #[test]
    fn token_permissions_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        atomic_write(&file, b"example-secret").unwrap();
        let auth = Auth {
            credential: format!("file:{}", file.display()),
            app: None,
        };
        assert_eq!(credential(&auth).unwrap(), "example-secret");
        #[cfg(unix)]
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        #[cfg(windows)]
        crate::windows::share(&file);
        assert!(credential(&auth).is_err());
        // Creating symlinks on Windows requires Developer Mode.
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(
                credential(&Auth {
                    credential: format!("file:{}", link.display()),
                    app: None,
                })
                .is_err()
            );
        }
    }
    #[cfg(windows)]
    #[test]
    fn secure_dir_replaces_inherited_access() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        crate::windows::share(&home);
        assert!(!crate::windows::private_path(&home).unwrap());
        secure_dir(&home).unwrap();
        assert!(crate::windows::private_path(&home).unwrap());
        fs::write(home.join("inherited"), b"x").unwrap();
        assert!(crate::windows::private_path(&home.join("inherited")).unwrap());
    }
    #[test]
    fn shared_labels_warn_but_remain_valid() {
        let mut c = fixture();
        c.pools[1].labels = c.pools[0].labels.clone();
        c.validate().unwrap();
        assert_eq!(c.warnings().len(), 1);
    }
    #[test]
    fn repository_scope_and_resource_limits_are_validated() {
        let mut c = fixture();
        let p = &mut c.pools[0];
        p.organization.clear();
        p.repository = Some("octocat/example.repo".into());
        p.cpus = Some(0.5);
        p.memory = Some("512m".into());
        assert_eq!(p.api_scope(), "/repos/octocat/example.repo");
        assert_eq!(p.url(), "https://github.com/octocat/example.repo");
        c.validate().unwrap();
        c.pools[0].organization = "conflicting-org".into();
        assert!(c.validate().is_err());
        c.pools[0].organization.clear();
        c.pools[0].runner_group = "custom".into();
        assert!(c.validate().is_err());
        c.pools[0].runner_group = "Default".into();
        for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            c.pools[0].cpus = Some(value);
            assert!(c.validate().is_err());
        }
        for value in [
            "0",
            "5m",
            "--privileged",
            "2g extra",
            "18446744073709551615g",
        ] {
            assert!(memory_bytes(value).is_err());
        }
        for value in ["/repo", "owner/../repo", "owner/repo?query", "owner/.."] {
            assert!(!valid_repo(value));
        }
    }
    #[test]
    fn format_limits_covers_all_combinations() {
        assert_eq!(format_limits(None, None), "unlimited");
        assert_eq!(format_limits(Some(2.0), Some("2g")), "cpus 2, memory 2g");
        assert_eq!(format_limits(Some(0.5), None), "cpus 0.5, memory unlimited");
        assert_eq!(
            format_limits(None, Some("512m")),
            "cpus unlimited, memory 512m"
        );
    }
    #[test]
    fn legacy_auth_and_pool_settings_deserialize_without_new_fields() {
        let c = Config::parse(
            r#"schema_version=1
[auth.team]
credential="env:TEST_TOKEN"
[[pools]]
name="test"
organization="example"
auth="team"
labels=["test"]
replicas=1
image="local/existing:1"
"#,
        )
        .unwrap();
        assert!(c.auth["team"].app.is_none());
        assert!(c.pools[0].repository.is_none());
        assert!(c.pools[0].cpus.is_none());
        assert!(c.pools[0].memory.is_none());
    }
}
