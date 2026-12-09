//! What Omakai adds around rmcp's OAuth 2.1 client: where tokens are kept, and the loopback
//! listener that receives the browser redirect. Discovery, client registration, PKCE, the code
//! exchange and token refresh are all rmcp's (`rmcp::transport::auth`).

use crate::tokens::TokenStore;
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, CredentialStore, OAuthState, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// How long the user has to finish the login in the browser.
pub(crate) const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// rmcp's credential store for one server, backed by our `TokenStore`. The stored value
/// remembers which URL the tokens belong to, so a server name that is later pointed at a
/// different URL never receives the old server's tokens.
pub(crate) struct ServerCredentials {
    pub(crate) store: Arc<dyn TokenStore>,
    pub(crate) key: String,
    pub(crate) url: String,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    url: String,
    credentials: StoredCredentials,
}

fn store_error(e: anyhow::Error) -> AuthError {
    AuthError::CredentialStoreError(format!("{e:#}"))
}

#[async_trait]
impl CredentialStore for ServerCredentials {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let Some(text) = self.store.load(&self.key).await.map_err(store_error)? else {
            return Ok(None);
        };
        match serde_json::from_str::<Saved>(&text) {
            Ok(saved) if saved.url == self.url => Ok(Some(saved.credentials)),
            Ok(_) => {
                tracing::debug!(server = %self.key, "stored login belongs to another URL; ignoring it");
                Ok(None)
            }
            Err(e) => {
                tracing::warn!(server = %self.key, "stored login is unreadable ({e}); a new login is needed");
                Ok(None)
            }
        }
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let saved = Saved { url: self.url.clone(), credentials };
        let text = serde_json::to_string(&saved).map_err(|e| AuthError::CredentialStoreError(e.to_string()))?;
        self.store.save(&self.key, &text).await.map_err(store_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.store.clear(&self.key).await.map_err(store_error)
    }
}

/// An rmcp authorization manager for `url` that reads and writes our token store.
pub(crate) async fn manager(url: &str, credentials: ServerCredentials) -> Result<AuthorizationManager, AuthError> {
    let mut manager = AuthorizationManager::new(url).await?;
    manager.set_credential_store(credentials);
    Ok(manager)
}

/// Listens on `127.0.0.1:<random port>` for the browser coming back from the login page.
pub(crate) struct Loopback {
    listener: TcpListener,
    port: u16,
}

impl Loopback {
    pub(crate) async fn bind() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("cannot open a local port for the login redirect")?;
        let port = listener.local_addr().context("cannot read the local login port")?.port();
        Ok(Self { listener, port })
    }

    pub(crate) fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// Wait for `GET /callback?...` and return `(callback_url, stream)`. The caller keeps
    /// `stream` open until token exchange succeeds so the browser sees the true result.
    /// Other requests (favicon, wrong `state`, port scanner) do not end the wait.
    pub(crate) async fn wait_with_stream(
        self,
        expected_state: Option<&str>,
    ) -> Result<(String, tokio::net::TcpStream)> {
        loop {
            let (mut stream, _) = self.listener.accept().await.context("the local login port stopped accepting")?;
            let Some(path) = read_request_path(&mut stream).await else {
                continue;
            };
            if path != "/callback" && !path.starts_with("/callback?") {
                respond(&mut stream, "404 Not Found", "Not found.").await;
                continue;
            }
            let url = format!("http://127.0.0.1:{}{}", self.port, path);
            let pairs: Vec<(String, String)> = reqwest::Url::parse(&url)
                .map(|u| u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
                .unwrap_or_default();
            let get = |name: &str| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
            // Fail fast when the provider reports an OAuth error with a matching or absent state,
            // so a denied login (`?error=access_denied`) does not hang until timeout.
            if let Some(error) = get("error") {
                if let (Some(expected), Some(got)) = (expected_state, get("state"))
                    && got != expected
                {
                    respond(&mut stream, "400 Bad Request", "This login link is not for this session.").await;
                    continue;
                }
                let why = get("error_description").unwrap_or("no details given");
                respond(&mut stream, "200 OK", "Login was not completed. You can close this tab and try again.").await;
                bail!("the login was refused by the server: {error} ({why}). Run the login again.");
            }
            if let Some(expected) = expected_state
                && get("state") != Some(expected)
            {
                respond(&mut stream, "400 Bad Request", "This login link is not for this session.").await;
                continue;
            }
            if get("code").is_none() || get("state").is_none() {
                respond(&mut stream, "400 Bad Request", "This login link is incomplete.").await;
                continue;
            }
            return Ok((url, stream));
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait(self) -> Result<String> {
        let (url, mut stream) = self.wait_with_stream(None).await?;
        respond(&mut stream, "200 OK", "Omakai is logged in. You can close this tab.").await;
        Ok(url)
    }
}

/// Ensure a remote MCP server cannot hand back `file://` or arbitrary desktop URI schemes
/// that `xdg-open` would launch. Allows `https://` and `http://` (including LAN servers).
pub(crate) fn validate_auth_url(auth_url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(auth_url).context("the authorization address is not a valid URL")?;
    match parsed.scheme() {
        "https" | "http" => Ok(()),
        scheme => bail!(
            "refusing to open `{scheme}://` login URL; only http:// and https:// authorization URLs are allowed"
        ),
    }
}

/// Read the request head and return the path of a `GET`. `None` for anything else.
async fn read_request_path(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    let read = async {
        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16 * 1024 {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), read).await.ok()?;
    let head = String::from_utf8_lossy(&head);
    let mut words = head.lines().next()?.split_whitespace();
    match (words.next(), words.next()) {
        (Some("GET"), Some(path)) if path.starts_with('/') => Some(path.to_string()),
        _ => None,
    }
}

async fn respond(stream: &mut tokio::net::TcpStream, status: &str, message: &str) {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Omakai</title></head><body style=\"font-family: sans-serif; margin: 3em\"><h2>Omakai</h2><p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.ok();
    stream.shutdown().await.ok();
}

pub(crate) struct LoginRequest<'a> {
    pub(crate) server: &'a str,
    pub(crate) url: &'a str,
    /// A client id registered by hand; `None` uses dynamic client registration.
    pub(crate) client_id: Option<&'a str>,
    /// The `WWW-Authenticate` value from the server's last 401, when we have one.
    pub(crate) challenge: Option<&'a str>,
    pub(crate) timeout: Duration,
}

/// The whole interactive login: discover, register, hand the URL to the user, wait for the
/// redirect, exchange the code. Tokens end up in `credentials` (rmcp saves them).
pub(crate) async fn login(
    request: LoginRequest<'_>,
    credentials: ServerCredentials,
    auth_url: tokio::sync::mpsc::Sender<String>,
) -> Result<()> {
    let server = request.server;
    let loopback = Loopback::bind().await?;
    let manager = manager(request.url, credentials)
        .await
        .map_err(|e| anyhow!("cannot prepare the login for `{server}`: {e}"))?;
    let mut state = OAuthState::Unauthorized(manager);

    let mut authorization =
        AuthorizationRequest::new(loopback.redirect_uri()).with_client_name("Omakai").with_initial_scope_selection();
    if let Some(client_id) = request.client_id {
        authorization = authorization.with_preregistered_client(client_id);
    }
    if let Some(challenge) = request.challenge {
        authorization = authorization.with_challenge(challenge);
    }
    tokio::time::timeout(Duration::from_secs(60), state.start_authorization(authorization))
        .await
        .map_err(|_| anyhow!("starting the login for `{server}` timed out. Check your connection and run `omakai mcp login {server}` again."))?
        .map_err(|e| explain_start(server, e))?;
    let url = state
        .get_authorization_url()
        .await
        .map_err(|e| anyhow!("`{server}` did not give a login address: {e}"))?;
    validate_auth_url(&url).with_context(|| format!("`{server}` returned an unsafe login address"))?;
    let expected_state = reqwest::Url::parse(&url)
        .ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == "state").map(|(_, v)| v.into_owned()));
    if auth_url.send(url).await.is_err() {
        bail!("the login for `{server}` was abandoned before the browser could be opened");
    }

    let (callback, mut stream) =
        match tokio::time::timeout(request.timeout, loopback.wait_with_stream(expected_state.as_deref())).await {
            Ok(callback) => callback?,
            Err(_) => bail!(
                "no login arrived for `{server}` within {} minutes. Run `omakai mcp login {server}` again.",
                request.timeout.as_secs().div_ceil(60)
            ),
        };
    let exchanged = tokio::time::timeout(Duration::from_secs(60), state.handle_callback_url(&callback)).await;
    match exchanged {
        Ok(Ok(())) => {
            respond(&mut stream, "200 OK", "Omakai is logged in. You can close this tab.").await;
            Ok(())
        }
        Ok(Err(e)) => {
            respond(&mut stream, "400 Bad Request", "Login could not be completed. You can close this tab and try again.").await;
            Err(anyhow!("`{server}` rejected the login: {e}. Run `omakai mcp login {server}` again."))
        }
        Err(_) => {
            respond(&mut stream, "504 Gateway Timeout", "Login timed out. You can close this tab and try again.").await;
            Err(anyhow!("`{server}` did not finish the login in time. Run `omakai mcp login {server}` again."))
        }
    }
}

fn explain_start(server: &str, error: AuthError) -> anyhow::Error {
    match error {
        AuthError::RegistrationFailed(why) => anyhow!(
            "`{server}` does not let Omakai register itself ({why}). Register an OAuth client with the provider by hand (redirect: http://127.0.0.1/callback) and set `client_id = \"...\"` under [servers.{server}] in mcp.toml."
        ),
        AuthError::NoAuthorizationSupport => {
            anyhow!("`{server}` does not offer an OAuth login. If it needs an API key, check the provider's instructions.")
        }
        other => anyhow!("cannot start the login for `{server}`: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::MemoryTokenStore;

    async fn get(url: &str) -> (u16, String) {
        let response = reqwest::get(url).await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    #[tokio::test]
    async fn loopback_returns_the_callback_url() {
        let loopback = Loopback::bind().await.unwrap();
        let redirect = loopback.redirect_uri();
        assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"), "{redirect}");
        let wait = tokio::spawn(loopback.wait());

        // Noise first: it must not end the wait.
        let base = redirect.trim_end_matches("/callback");
        assert_eq!(get(&format!("{base}/favicon.ico")).await.0, 404);
        assert_eq!(get(&format!("{redirect}?code=only")).await.0, 400);

        let (status, body) = get(&format!("{redirect}?code=abc%20d&state=xyz")).await;
        assert_eq!(status, 200);
        assert!(body.contains("close this tab"), "{body}");
        assert_eq!(wait.await.unwrap().unwrap(), format!("{redirect}?code=abc%20d&state=xyz"));
    }

    #[tokio::test]
    async fn loopback_reports_a_refused_login() {
        let loopback = Loopback::bind().await.unwrap();
        let redirect = loopback.redirect_uri();
        let wait = tokio::spawn(loopback.wait());
        let (status, body) = get(&format!("{redirect}?error=access_denied&error_description=User%20said%20no&state=x")).await;
        assert_eq!(status, 200);
        let error = wait.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("access_denied") && error.contains("User said no"), "{error}");
        let _ = body;

        // Provider omitting `state` on `?error=access_denied` must still fail fast (not wait out timeout).
        let loopback2 = Loopback::bind().await.unwrap();
        let redirect2 = loopback2.redirect_uri();
        let wait2 = tokio::spawn(async move { loopback2.wait_with_stream(Some("expected-state")).await });
        let (status2, _) = get(&format!("{redirect2}?error=access_denied")).await;
        assert_eq!(status2, 200);
        let err2 = wait2.await.unwrap().unwrap_err().to_string();
        assert!(err2.contains("access_denied"), "{err2}");
    }

    #[tokio::test]
    async fn credentials_are_bound_to_the_url() {
        let store: Arc<dyn TokenStore> = Arc::new(MemoryTokenStore::new());
        let at = |url: &str| ServerCredentials { store: store.clone(), key: "srv".into(), url: url.into() };
        assert!(at("https://a.example/mcp").load().await.unwrap().is_none());
        at("https://a.example/mcp")
            .save(StoredCredentials::new("client-1".into(), None, vec!["read".into()], Some(7)))
            .await
            .unwrap();
        let loaded = at("https://a.example/mcp").load().await.unwrap().unwrap();
        assert_eq!(loaded.client_id, "client-1");
        assert_eq!(loaded.granted_scopes, ["read"]);
        // Same name, different server: the old login must not be offered.
        assert!(at("https://b.example/mcp").load().await.unwrap().is_none());
        // Garbage in the store is a missing login, not a crash.
        store.save("srv", "not json").await.unwrap();
        assert!(at("https://a.example/mcp").load().await.unwrap().is_none());
        at("https://a.example/mcp").clear().await.unwrap();
        assert!(store.load("srv").await.unwrap().is_none());
    }

    #[test]
    fn auth_url_allows_http_and_https_and_rejects_other_schemes() {
        assert!(validate_auth_url("https://auth.example/authorize").is_ok());
        assert!(validate_auth_url("http://192.168.1.50:8080/authorize").is_ok());
        assert!(validate_auth_url("http://127.0.0.1:9999/authorize").is_ok());
        assert!(validate_auth_url("file:///etc/passwd").is_err());
        assert!(validate_auth_url("javascript:alert(1)").is_err());
        assert!(validate_auth_url("vscode://evil/open").is_err());
    }

    #[tokio::test]
    async fn loopback_rejects_wrong_state_and_defers_response_until_handled() {
        let loopback = Loopback::bind().await.unwrap();
        let redirect = loopback.redirect_uri();
        let wait = tokio::spawn(async move {
            let (url, mut stream) = loopback.wait_with_stream(Some("expected-state")).await.unwrap();
            respond(&mut stream, "200 OK", "Finished!").await;
            url
        });
        let (bad_status, _) = get(&format!("{redirect}?code=abc&state=wrong-state")).await;
        assert_eq!(bad_status, 400);
        let (ok_status, body) = get(&format!("{redirect}?code=abc&state=expected-state")).await;
        assert_eq!(ok_status, 200);
        assert!(body.contains("Finished!"), "{body}");
        assert_eq!(wait.await.unwrap(), format!("{redirect}?code=abc&state=expected-state"));
    }
}
