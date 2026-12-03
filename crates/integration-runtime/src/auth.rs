use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, watch},
    time::timeout,
};
use uuid::Uuid;

const CLIENT_ID: &str = "artemis-runtime";
const CALLBACK_ADDR: &str = "127.0.0.1:53682";
const REDIRECT_URI: &str = "http://127.0.0.1:53682/callback";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);
const KEYRING_SERVICE: &str = "spixord-runtime";
const REFRESH_KEY: &str = "refresh-token";
const EMAIL_KEY: &str = "email";

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: u64,
}

struct Tokens {
    access: String,
    expires_at: Instant,
}

/// OIDC public client (authorization code + PKCE) for the signed-in Spixord user.
pub struct AuthClient {
    base: String,
    http: reqwest::Client,
    tokens: Mutex<Option<Tokens>>,
    /// Email of the signed-in user. The UI and open sessions watch this.
    account: watch::Sender<Option<String>>,
}

fn credential(key: &str) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new(KEYRING_SERVICE, key)?)
}

/// The ID token comes straight from the token endpoint, so reading its claims is enough here.
fn id_token_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

impl AuthClient {
    pub fn new(base: &str) -> Result<Self> {
        Ok(Self {
            base: base.to_owned(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()?,
            tokens: Mutex::new(None),
            account: watch::Sender::new(None),
        })
    }

    pub fn account(&self) -> watch::Receiver<Option<String>> {
        self.account.subscribe()
    }

    /// Silent sign-in from the stored refresh token. `Ok(false)` means the user must
    /// sign in; `Err` means the stored session could not be checked, so retry later.
    pub async fn restore(&self) -> Result<bool> {
        let mut tokens = self.tokens.lock().await;
        if tokens.is_some() {
            return Ok(true);
        }
        self.refresh(&mut tokens).await
    }

    pub async fn sign_out(&self) {
        let mut tokens = self.tokens.lock().await;
        self.clear(&mut tokens);
    }

    /// True only if `code` was minted by Auth for the user this runtime is signed in as.
    pub async fn redeem_link(&self, code: &str) -> bool {
        let Ok(token) = self.access_token().await else {
            return false;
        };
        self.http
            .post(format!("{}/oidc/link/redeem/", self.base))
            .bearer_auth(token)
            .json(&json!({ "code": code }))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    async fn access_token(&self) -> Result<String> {
        // The lock is held across the refresh: concurrent refreshes would burn the rotated token.
        let mut tokens = self.tokens.lock().await;
        if let Some(current) = tokens.as_ref() {
            if current.expires_at > Instant::now() + EXPIRY_MARGIN {
                return Ok(current.access.clone());
            }
        }
        if !self.refresh(&mut tokens).await? {
            bail!("signed out");
        }
        Ok(tokens.as_ref().context("no access token")?.access.clone())
    }

    async fn refresh(&self, tokens: &mut Option<Tokens>) -> Result<bool> {
        let stored = match credential(REFRESH_KEY)?.get_password() {
            Ok(stored) => stored,
            Err(keyring::Error::NoEntry) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let response = self
            .token_request(&[
                ("grant_type", "refresh_token"),
                ("client_id", CLIENT_ID),
                ("refresh_token", &stored),
            ])
            .await?;
        match response {
            Some(response) => {
                self.apply(tokens, response)?;
                Ok(true)
            }
            None => {
                self.clear(tokens); // revoked, expired or user disabled
                Ok(false)
            }
        }
    }

    fn apply(&self, tokens: &mut Option<Tokens>, response: TokenResponse) -> Result<()> {
        if let Some(refresh) = &response.refresh_token {
            credential(REFRESH_KEY)?.set_password(refresh)?; // rotated on every refresh
        }
        // Not every refresh returns an ID token, so the email is remembered.
        let claims = response.id_token.as_deref().and_then(id_token_claims);
        if let Some(email) = claims.as_ref().and_then(|claims| claims["email"].as_str()) {
            credential(EMAIL_KEY)?.set_password(email)?;
        }
        let email = credential(EMAIL_KEY)?
            .get_password()
            .unwrap_or_else(|_| "unknown account".to_owned());

        *tokens = Some(Tokens {
            access: response.access_token,
            expires_at: Instant::now() + Duration::from_secs(response.expires_in),
        });
        self.account.send_replace(Some(email));
        Ok(())
    }

    fn clear(&self, tokens: &mut Option<Tokens>) {
        for key in [REFRESH_KEY, EMAIL_KEY] {
            if let Ok(entry) = credential(key) {
                let _ = entry.delete_credential();
            }
        }
        *tokens = None;
        self.account.send_replace(None);
    }

    /// Browser sign-in. `on_url` receives the address so the UI can show it.
    pub async fn login(&self, on_url: impl FnOnce(&str)) -> Result<()> {
        let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = Uuid::new_v4().simple().to_string();
        let nonce = Uuid::new_v4().simple().to_string();

        let listener = TcpListener::bind(CALLBACK_ADDR)
            .await
            .context("sign-in callback port 53682 is already in use")?;

        let mut url = Url::parse(&format!("{}/oidc/authorize/", self.base))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", CLIENT_ID)
            .append_pair("redirect_uri", REDIRECT_URI)
            .append_pair("scope", "openid profile email")
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("nonce", &nonce);

        on_url(url.as_str());
        let _ = open::that_detached(url.as_str()); // else the user copies the shown URL

        let code = timeout(LOGIN_TIMEOUT, wait_for_callback(&listener, &state))
            .await
            .context("sign-in timed out")??;

        let response = self
            .token_request(&[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ])
            .await?
            .ok_or_else(|| anyhow!("sign-in was rejected"))?;

        let claims = response
            .id_token
            .as_deref()
            .and_then(id_token_claims)
            .ok_or_else(|| anyhow!("no ID token returned"))?;
        if claims["nonce"] != nonce {
            bail!("ID token nonce mismatch");
        }

        let mut tokens = self.tokens.lock().await;
        self.apply(&mut tokens, response)
    }

    /// `Ok(None)` means the server rejected the request (4xx); `Err` means unreachable or 5xx.
    async fn token_request(&self, form: &[(&str, &str)]) -> Result<Option<TokenResponse>> {
        let response = self
            .http
            .post(format!("{}/oidc/token/", self.base))
            .form(form)
            .send()
            .await
            .context("auth service unreachable")?;
        if response.status().is_client_error() {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.json().await?))
    }
}

async fn wait_for_callback(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).await?;
        let request = String::from_utf8_lossy(&buf[..n]);
        let Some(target) = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
        else {
            continue;
        };
        let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
            continue;
        };
        if url.path() != "/callback" {
            respond(&mut stream, "404 Not Found", "").await; // e.g. /favicon.ico
            continue;
        }

        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        if params.get("state").map(String::as_str) != Some(state) {
            respond(&mut stream, "400 Bad Request", "Invalid sign-in state.").await;
            continue;
        }
        if let Some(error) = params.get("error") {
            respond(
                &mut stream,
                "400 Bad Request",
                "Sign-in failed. Return to Spixord Desktop.",
            )
            .await;
            bail!("sign-in failed: {error}");
        }
        let Some(code) = params.get("code") else {
            respond(&mut stream, "400 Bad Request", "Missing code.").await;
            continue;
        };
        respond(&mut stream, "200 OK", "Signed in. You can close this tab.").await;
        return Ok(code.clone());
    }
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}
