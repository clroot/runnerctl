use crate::{
    config::{AppAuth, Auth, credential, secret},
    state::now,
};
use anyhow::{Result, anyhow, bail};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use reqwest::{Client, Method, StatusCode};
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteRunner {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub busy: bool,
}
/// A non-success GitHub response, kept typed so callers can tell refusals from outages.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ApiError {}

/// GitHub answered and refused this request; retrying the same request will not change that.
pub fn refused(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ApiError>()
        .is_some_and(|e| refusal(e.status))
}

// Credential, permission and rate-limit responses are excluded: they recover on their own or
// after the credential is fixed, and their bodies are never logged.
fn refusal(status: StatusCode) -> bool {
    status.is_client_error()
        && !matches!(
            status,
            StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::REQUEST_TIMEOUT
                | StatusCode::TOO_MANY_REQUESTS
        )
}

/// The `message` of a GitHub error body, reduced to one short line. Other fields and
/// non-JSON bodies are ignored so arbitrary response content does not reach logs.
fn error_reason(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let message = value.get("message")?.as_str()?;
    let line: String = message
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    (!line.is_empty()).then_some(line)
}

#[derive(Clone)]
pub struct Github {
    client: Client,
    base: String,
    state: Arc<Mutex<Cache>>,
}
#[derive(Default)]
struct Cache {
    cache: HashMap<(String, String), (u64, Vec<RemoteRunner>)>,
    blocked: HashMap<String, (u64, String)>,
    installation_tokens: HashMap<String, (u64, String)>,
    generation: u64,
}
#[derive(Clone, Deserialize)]
pub struct RunnerRelease {
    pub tag_name: String,
    pub published_at: String,
}
pub fn app_jwt(app: &AppAuth) -> Result<String> {
    let pem = secret(&app.private_key, 65536)?;
    let der = STANDARD
        .decode(
            pem.lines()
                .filter(|line| !line.starts_with("-----"))
                .collect::<String>(),
        )
        .map_err(|_| anyhow!("invalid GitHub App RSA PEM private key"))?;
    let key = if pem.starts_with("-----BEGIN PRIVATE KEY-----") {
        RsaKeyPair::from_pkcs8(&der)
    } else if pem.starts_with("-----BEGIN RSA PRIVATE KEY-----") {
        RsaKeyPair::from_der(&der)
    } else {
        bail!("expected an unencrypted RSA PKCS#8 or PKCS#1 PEM private key");
    }
    .map_err(|_| anyhow!("invalid GitHub App RSA private key (at least 2048 bits required)"))?;
    #[derive(Serialize)]
    struct Claims<'a> {
        iat: u64,
        exp: u64,
        iss: &'a str,
    }
    let at = now();
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Claims {
        iat: at.saturating_sub(60),
        exp: at + 540,
        iss: &app.app_id,
    })?);
    let message = format!("{header}.{claims}");
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        message.as_bytes(),
        &mut signature,
    )
    .map_err(|_| anyhow!("GitHub App JWT signing failed"))?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
}
fn auth_key(profile: &str, auth: &Auth) -> String {
    // Snapshots using a rotated profile cannot populate the new profile's cache.
    format!(
        "{profile}:{:x}",
        Sha256::digest(serde_json::to_vec(auth).expect("serializable authentication reference"))
    )
}
impl Github {
    pub fn new() -> Result<Self> {
        Self::with_base("https://api.github.com".into())
    }
    fn with_base(base: String) -> Result<Self> {
        // Renamed or transferred repositories answer with 301 (GET) or 307 (other methods)
        // pointing at /repositories/{id}. Follow those only within the API origin so the
        // bearer token is never sent anywhere else.
        let origin = reqwest::Url::parse(&base)?.origin();
        let redirect = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 || attempt.url().origin() != origin {
                attempt.stop()
            } else {
                attempt.follow()
            }
        });
        Ok(Self {
            client: Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(redirect)
                .user_agent(concat!("runnerctl/", env!("CARGO_PKG_VERSION")))
                .build()?,
            base,
            state: Arc::new(Mutex::new(Cache::default())),
        })
    }
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        let generation = state.generation.wrapping_add(1);
        *state = Cache {
            generation,
            ..Cache::default()
        };
    }
    async fn access_token(&self, profile: &str, auth: &Auth) -> Result<String> {
        let Some(app) = &auth.app else {
            return credential(auth);
        };
        let key = auth_key(profile, auth);
        let generation = self.state.lock().unwrap().generation;
        if let Some((expiry, token)) = self.state.lock().unwrap().installation_tokens.get(&key) {
            if *expiry > now() + 60 {
                return Ok(token.clone());
            }
        }
        let jwt = app_jwt(app)?;
        let response = self
            .client
            .post(format!(
                "{}/app/installations/{}/access_tokens",
                self.base, app.installation_id
            ))
            .bearer_auth(jwt)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|_| anyhow!("GitHub App token connection failed"))?;
        if !response.status().is_success() {
            return Err(self
                .response_error(&response, key, generation, "GitHub App installation token")
                .into());
        }
        let data: Value = response
            .json()
            .await
            .map_err(|_| anyhow!("invalid GitHub App token response"))?;
        let token = data["token"]
            .as_str()
            .ok_or_else(|| anyhow!("GitHub App installation token missing"))?
            .to_owned();
        let expires = data["expires_at"]
            .as_str()
            .and_then(|s| humantime::parse_rfc3339(s).ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .ok_or_else(|| anyhow!("GitHub App installation token expiry missing"))?;
        let mut state = self.state.lock().unwrap();
        if state.generation == generation {
            state
                .installation_tokens
                .insert(key, (expires, token.clone()));
        }
        Ok(token)
    }
    pub async fn latest_runner_release(&self) -> Result<RunnerRelease> {
        let response = self
            .client
            .get(format!(
                "{}/repos/actions/runner/releases/latest",
                self.base
            ))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|_| anyhow!("cannot check upstream runner release"))?;
        if !response.status().is_success() {
            bail!(
                "upstream runner release check failed ({})",
                response.status()
            );
        }
        response
            .json()
            .await
            .map_err(|_| anyhow!("invalid upstream runner release response"))
    }
    async fn request(
        &self,
        profile: &str,
        auth: &Auth,
        method: Method,
        path: &str,
    ) -> Result<Value> {
        let key = auth_key(profile, auth);
        let generation = self.state.lock().unwrap().generation;
        if let Some((until, message)) = self.state.lock().unwrap().blocked.get(&key) {
            if *until > now() {
                bail!("{message}; retry after {until}");
            }
        }
        let token = self.access_token(profile, auth).await?;
        let response = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|_| anyhow!("GitHub connection failed"))?;
        let status = response.status();
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            let mut error = self.response_error(&response, key, generation, "GitHub");
            // A status alone does not say why GitHub refused (e.g. a runner still holding a job).
            if refusal(status) {
                if let Some(reason) = error_reason(&response.bytes().await.unwrap_or_default()) {
                    error.message = format!("{}: {reason}", error.message);
                }
            }
            return Err(error.into());
        }
        if status == StatusCode::NOT_FOUND {
            return Ok(json!({"not_found": true}));
        }
        if status == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        response
            .json()
            .await
            .map_err(|_| anyhow!("invalid GitHub response"))
    }
    fn response_error(
        &self,
        response: &reqwest::Response,
        key: String,
        generation: u64,
        context: &str,
    ) -> ApiError {
        let status = response.status();
        let remaining = response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok());
        let delay = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let reset = response
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        // Rate limits and credential failures apply to every pool using the credential.
        // Other errors belong to one scope (e.g. a deleted repository) and are backed off
        // per pool by the manager, so they must not block healthy pools.
        let (wait, message) =
            if status == StatusCode::TOO_MANY_REQUESTS || remaining == Some("0") || delay.is_some()
            {
                (
                    Some(
                        delay
                            .unwrap_or_else(|| reset.unwrap_or(now() + 60).saturating_sub(now()))
                            .max(1),
                    ),
                    format!("{context} rate limit"),
                )
            } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                (
                    Some(300),
                    format!("{context} authentication/permission error ({status})"),
                )
            } else {
                (None, format!("{context} API error ({status})"))
            };
        let mut state = self.state.lock().unwrap();
        if state.generation == generation {
            if status == StatusCode::UNAUTHORIZED {
                state.installation_tokens.remove(&key);
            }
            if let Some(wait) = wait {
                state
                    .blocked
                    .insert(key, (now().saturating_add(wait), message.clone()));
            }
        }
        ApiError { status, message }
    }
    pub async fn list(
        &self,
        profile: &str,
        auth: &Auth,
        scope: &str,
        ttl: u64,
    ) -> Result<Vec<RemoteRunner>> {
        let key = (auth_key(profile, auth), scope.to_owned());
        let generation = self.state.lock().unwrap().generation;
        if let Some((at, runners)) = self.state.lock().unwrap().cache.get(&key) {
            if now().saturating_sub(*at) < ttl {
                return Ok(runners.clone());
            }
        }
        let mut runners = vec![];
        for page in 1..=10000 {
            let data = self
                .request(
                    profile,
                    auth,
                    Method::GET,
                    &format!("{scope}/actions/runners?per_page=100&page={page}"),
                )
                .await?;
            let batch: Vec<RemoteRunner> =
                serde_json::from_value(data.get("runners").cloned().ok_or_else(|| {
                    anyhow!("cannot list runners; check organization/repository and permissions")
                })?)?;
            let done = batch.len() < 100;
            runners.extend(batch);
            if done {
                let mut state = self.state.lock().unwrap();
                if state.generation == generation {
                    state.cache.insert(key, (now(), runners.clone()));
                }
                return Ok(runners);
            }
        }
        bail!("GitHub pagination limit exceeded")
    }
    pub async fn token(&self, profile: &str, auth: &Auth, scope: &str) -> Result<String> {
        let data = self
            .request(
                profile,
                auth,
                Method::POST,
                &format!("{scope}/actions/runners/registration-token"),
            )
            .await?;
        data["token"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("registration token unavailable; check permissions"))
    }
    pub async fn remove(&self, profile: &str, auth: &Auth, scope: &str, id: u64) -> Result<()> {
        self.request(
            profile,
            auth,
            Method::DELETE,
            &format!("{scope}/actions/runners/{id}"),
        )
        .await?;
        self.state
            .lock()
            .unwrap()
            .cache
            .remove(&(auth_key(profile, auth), scope.into()));
        Ok(())
    }
}

#[cfg(test)]
impl Github {
    pub fn testing(base: String) -> Self {
        Self::with_base(base).unwrap()
    }
}
#[cfg(test)]
pub mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    fn app_auth(dir: &std::path::Path) -> Auth {
        let path = dir.join("test-only-app.pem");
        crate::config::atomic_write(&path, include_bytes!("../tests/fixtures/app-test-key.pem"))
            .unwrap();
        Auth {
            credential: String::new(),
            app: Some(AppAuth {
                app_id: "12345".into(),
                installation_id: 6789,
                private_key: format!("file:{}", path.display()),
            }),
        }
    }
    fn verify_jwt(jwt: &str) {
        let (message, signature) = jwt.rsplit_once('.').unwrap();
        let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            include_bytes!("../tests/fixtures/app-test-public.der"),
        )
        .verify(message.as_bytes(), &signature)
        .unwrap();
        let (header, claims) = message.split_once('.').unwrap();
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap();
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(claims["iss"], "12345");
        assert!(claims["iat"].as_u64().unwrap() <= now());
        assert!(claims["exp"].as_u64().unwrap() <= now() + 600);
        assert!(claims["exp"].as_u64().unwrap() > now());
    }
    #[test]
    fn app_jwt_is_signed_and_private_key_permissions_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let auth = app_auth(dir.path());
        verify_jwt(&app_jwt(auth.app.as_ref().unwrap()).unwrap());
        let path = dir.path().join("test-only-app.pem");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        #[cfg(windows)]
        crate::windows::share(&path);
        assert!(app_jwt(auth.app.as_ref().unwrap()).is_err());
    }
    #[tokio::test]
    async fn app_token_rate_limits_are_shared_without_exposing_response_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let g = Github::testing(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let body = "private-response-must-not-appear";
            reader.get_mut().write_all(format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let auth = app_auth(dir.path());
        let error = g
            .list("app", &auth, "/repos/example/repository", 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("rate limit"));
        assert!(!error.contains("private-response"));
        server.await.unwrap();
        // The server is gone: a second request must use the shared retry deadline.
        let error = g
            .list("app", &auth, "/repos/example/repository", 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("retry after"));
    }

    #[tokio::test]
    async fn app_installation_tokens_are_reused_refreshed_and_invalidated() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let g = Github::testing(format!("http://{}", listener.local_addr().unwrap()));
        let calls = count.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request = line.clone();
                let mut bearer = String::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if line
                        .to_ascii_lowercase()
                        .starts_with("authorization: bearer ")
                    {
                        bearer = line.trim()[22..].to_owned();
                    }
                }
                let body = if request.contains("/app/installations/6789/access_tokens") {
                    verify_jwt(&bearer);
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    json!({"token":format!("installation-token-{n}"),"expires_at":humantime::format_rfc3339(std::time::SystemTime::now() + Duration::from_secs(3600)).to_string()})
                } else {
                    assert!(bearer.starts_with("installation-token-"));
                    assert!(request.contains("/repos/example/repository/actions/runners"));
                    json!({"runners":[]})
                }.to_string();
                reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let auth = app_auth(dir.path());
        for _ in 0..2 {
            g.list("app", &auth, "/repos/example/repository", 0)
                .await
                .unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
        g.state
            .lock()
            .unwrap()
            .installation_tokens
            .get_mut(&auth_key("app", &auth))
            .unwrap()
            .0 = now() + 30;
        g.list("app", &auth, "/repos/example/repository", 0)
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        g.clear();
        g.list("app", &auth, "/repos/example/repository", 0)
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
        server.abort();
    }
    pub async fn server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut first = String::new();
                    reader.read_line(&mut first).await.unwrap();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).await.unwrap();
                        if line == "\r\n" || line.is_empty() {
                            break;
                        }
                    }
                    let (status, body) = if first.contains("/orgs/denied/") {
                        (
                            "401 Unauthorized",
                            json!({"message":"secret must never be logged"}),
                        )
                    } else if first.contains("registration-token") {
                        ("201 Created", json!({"token":"short-lived-test-token"}))
                    } else if first.starts_with("DELETE") {
                        ("204 No Content", Value::Null)
                    } else {
                        ("200 OK", json!({"total_count":0,"runners":[]}))
                    };
                    let body = if body.is_null() {
                        String::new()
                    } else {
                        body.to_string()
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                });
            }
        });
        (base, task)
    }
    fn pat_auth(dir: &std::path::Path) -> Auth {
        let path = dir.join("token");
        crate::config::atomic_write(&path, b"test-pat").unwrap();
        Auth {
            credential: format!("file:{}", path.display()),
            app: None,
        }
    }
    /// Serves canned replies by request line and records each request line with its bearer token.
    async fn scripted_server(
        reply: impl Fn(&str, &str) -> (String, String) + Send + Sync + 'static,
    ) -> (
        String,
        Arc<Mutex<Vec<(String, String)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let log = seen.clone();
        let reply = Arc::new(reply);
        let origin = base.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                reader.read_line(&mut first).await.unwrap();
                let mut bearer = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if line
                        .to_ascii_lowercase()
                        .starts_with("authorization: bearer ")
                    {
                        bearer = line.trim()[22..].to_owned();
                    }
                }
                let first = first.trim().to_owned();
                log.lock().unwrap().push((first.clone(), bearer));
                let (status, extra) = reply(&first, &origin);
                let body = if status.starts_with("200") {
                    json!({"total_count":0,"runners":[]}).to_string()
                } else {
                    String::new()
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        (base, seen, task)
    }
    #[tokio::test]
    async fn renamed_repository_redirects_are_followed_on_the_api_origin() {
        let (base, seen, task) = scripted_server(|first, origin| {
            if first.contains("/repos/clroot/old-name/actions/runners/7") {
                // GitHub answers non-GET requests to a renamed repository with 307.
                (
                    "307 Temporary Redirect".into(),
                    format!("Location: {origin}/repositories/42/actions/runners/7\r\n"),
                )
            } else if first.contains("/repos/clroot/old-name/") {
                (
                    "301 Moved Permanently".into(),
                    format!(
                        "Location: {origin}/repositories/42/actions/runners?per_page=100&page=1\r\n"
                    ),
                )
            } else if first.starts_with("DELETE") {
                ("204 No Content".into(), String::new())
            } else {
                ("200 OK".into(), String::new())
            }
        })
        .await;
        let g = Github::testing(base);
        let dir = tempfile::tempdir().unwrap();
        let auth = pat_auth(dir.path());
        assert!(
            g.list("p", &auth, "/repos/clroot/old-name", 0)
                .await
                .unwrap()
                .is_empty()
        );
        g.remove("p", &auth, "/repos/clroot/old-name", 7)
            .await
            .unwrap();
        let seen = seen.lock().unwrap().clone();
        let lines: Vec<&str> = seen.iter().map(|(l, _)| l.as_str()).collect();
        assert!(lines[1].starts_with("GET /repositories/42/actions/runners"));
        assert!(lines[3].starts_with("DELETE /repositories/42/actions/runners/7"));
        assert!(seen.iter().all(|(_, bearer)| bearer == "test-pat"));
        task.abort();
    }
    #[tokio::test]
    async fn redirects_to_another_origin_are_not_followed() {
        let (elsewhere, foreign, foreign_task) =
            scripted_server(|_, _| ("200 OK".into(), String::new())).await;
        let (base, _, task) = scripted_server(move |_, _| {
            (
                "301 Moved Permanently".into(),
                format!("Location: {elsewhere}/repositories/42/actions/runners\r\n"),
            )
        })
        .await;
        let g = Github::testing(base);
        let dir = tempfile::tempdir().unwrap();
        let auth = pat_auth(dir.path());
        let error = g
            .list("p", &auth, "/repos/clroot/old-name", 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("301"));
        assert!(foreign.lock().unwrap().is_empty());
        task.abort();
        foreign_task.abort();
    }
    #[tokio::test]
    async fn refusals_carry_github_message_and_are_told_apart_from_outages() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let g = Github::testing(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move {
            let replies = [
                (
                    "422 Unprocessable Entity",
                    json!({"message": "Bad request - Runner \"rc-1\" is\n still running a job", "documentation_url": "https://docs.github.com/private"}).to_string(),
                ),
                ("422 Unprocessable Entity", "not json".to_owned()),
                ("503 Service Unavailable", json!({"message": "unavailable"}).to_string()),
                ("403 Forbidden", json!({"message": "Resource not accessible"}).to_string()),
            ];
            for (status, body) in replies {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                reader.get_mut().write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let auth = pat_auth(dir.path());
        let scope = "/orgs/example";
        let error = g.remove("p", &auth, scope, 7).await.unwrap_err();
        assert!(refused(&error));
        assert_eq!(
            error.to_string(),
            "GitHub API error (422 Unprocessable Entity): Bad request - Runner \"rc-1\" is still running a job"
        );
        let error = g.remove("p", &auth, scope, 7).await.unwrap_err();
        assert!(refused(&error));
        assert_eq!(
            error.to_string(),
            "GitHub API error (422 Unprocessable Entity)"
        );
        let error = g.remove("p", &auth, scope, 7).await.unwrap_err();
        assert!(!refused(&error));
        assert_eq!(
            error.to_string(),
            "GitHub API error (503 Service Unavailable)"
        );
        let error = g.remove("p", &auth, scope, 7).await.unwrap_err();
        assert!(!refused(&error));
        assert!(error.to_string().contains("permission"));
        assert!(!error.to_string().contains("Resource not accessible"));
        server.await.unwrap();
    }
    #[tokio::test]
    async fn scope_errors_do_not_block_other_scopes_sharing_a_credential() {
        let (base, _, task) = scripted_server(|first, _| {
            if first.contains("/repos/clroot/broken/") {
                ("410 Gone".into(), String::new())
            } else {
                ("200 OK".into(), String::new())
            }
        })
        .await;
        let g = Github::testing(base);
        let dir = tempfile::tempdir().unwrap();
        let auth = pat_auth(dir.path());
        assert!(g.list("p", &auth, "/repos/clroot/broken", 0).await.is_err());
        assert!(
            g.list("p", &auth, "/repos/clroot/healthy", 0)
                .await
                .unwrap()
                .is_empty()
        );
        task.abort();
    }
    #[tokio::test]
    async fn api_tokens_and_profile_isolation() {
        let (base, task) = server().await;
        let g = Github::testing(base);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        crate::config::atomic_write(&path, b"test-pat").unwrap();
        let auth = Auth {
            credential: format!("file:{}", path.display()),
            app: None,
        };
        let e = g
            .list("bad", &auth, "/orgs/denied", 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(!e.contains("secret"));
        assert!(
            g.list("good", &auth, "/orgs/ok", 0)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            g.token("good", &auth, "/orgs/ok").await.unwrap(),
            "short-lived-test-token"
        );
        assert!(g.list("bad", &auth, "/orgs/ok", 0).await.is_err());
        g.remove("good", &auth, "/orgs/ok", 123).await.unwrap();
        task.abort();
    }
}
