use crate::{auth::store, config::AppPaths, providers::CODEX_PROVIDER};
use anyhow::Context;
use base64::Engine;
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fmt,
    io::{self, IsTerminal, Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

pub(crate) const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(crate) const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub(crate) const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
// Only use redirect ports registered for the Codex CLI OAuth client.
const CALLBACK_PORTS: [u16; 2] = [1455, 1457];
const MAX_TOKEN_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const SCOPE: &str = "openid profile email offline_access";
pub(crate) const REFRESH_SKEW_SECS: i64 = 300;
const LOGIN_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(not(test))]
const CALLBACK_STREAM_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const CALLBACK_STREAM_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub(crate) struct OAuthAttempt {
    verifier: String,
    state: String,
    challenge: String,
    redirect_uri: String,
}

impl fmt::Debug for OAuthAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthAttempt")
            .field("verifier", &"<redacted>")
            .field("state", &"<redacted>")
            .field("challenge", &"<redacted>")
            .finish()
    }
}

impl OAuthAttempt {
    fn new(port: u16) -> Self {
        let verifier = random_urlsafe(64);
        Self {
            challenge: pkce_challenge(&verifier),
            verifier,
            state: random_urlsafe(32),
            redirect_uri: format!("http://127.0.0.1:{port}/auth/callback"),
        }
    }

    pub(crate) fn authorization_url(&self) -> String {
        let pairs = [
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("scope", SCOPE),
            ("code_challenge", self.challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", self.state.as_str()),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "pi"),
        ];
        let query = pairs
            .into_iter()
            .map(|(k, v)| format!("{}={}", pct(k), pct(v)))
            .collect::<Vec<_>>()
            .join("&");
        format!("{AUTHORIZE_URL}?{query}")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LoginResult {
    pub(crate) message: String,
}

pub(crate) struct NormalizedToken {
    pub(crate) access: String,
    pub(crate) refresh: Option<String>,
    pub(crate) expires: Option<i64>,
    pub(crate) account_id: String,
}

#[derive(Deserialize)]
pub(crate) struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    #[serde(rename = "accountId")]
    account_id_camel: Option<String>,
    account_id: Option<String>,
    id_token: Option<String>,
}

pub(crate) fn login_codex(paths: &AppPaths) -> anyhow::Result<LoginResult> {
    let listener = CALLBACK_PORTS
        .into_iter()
        .find_map(|port| TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).ok());
    let port = match &listener {
        Some(listener) => {
            listener.set_nonblocking(true)?;
            listener.local_addr()?.port()
        }
        None => {
            eprintln!("Local callback unavailable. Paste the final redirect URL or code below.");
            CALLBACK_PORTS[0]
        }
    };
    let attempt = OAuthAttempt::new(port);
    let url = attempt.authorization_url();
    eprintln!("Open this URL in your browser:\n{url}");
    if listener.is_some() {
        eprintln!(
            "Waiting for the browser at {}. You can also paste the final redirect URL or authorization code now.",
            attempt.redirect_uri
        );
        if io::stdin().is_terminal() {
            let _ = open::that_detached(&url);
        }
    }
    eprintln!("Login times out in 5 minutes.");

    // This one-shot subcommand exits after login; never wait for stdin to close
    // when the browser has already supplied the code.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut input = String::new();
        if matches!(io::stdin().read_line(&mut input), Ok(n) if n > 0) {
            let _ = tx.send(input);
        }
    });
    let code = wait_for_callback(listener, &attempt, LOGIN_WAIT_TIMEOUT, &rx)?;
    let token = exchange_code(&attempt, &code)?;
    persist_token(paths, token)?;
    Ok(LoginResult {
        message: "codex: logged in".to_string(),
    })
}

pub(crate) fn exchange_code(attempt: &OAuthAttempt, code: &str) -> anyhow::Result<NormalizedToken> {
    let body = [
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", attempt.redirect_uri.as_str()),
        ("code", code),
        ("code_verifier", attempt.verifier.as_str()),
    ];
    post_token_form(&body)
}

pub(crate) fn refresh_token(refresh: &str) -> anyhow::Result<NormalizedToken> {
    let body = [
        ("grant_type", "refresh_token"),
        ("client_id", CLIENT_ID),
        ("refresh_token", refresh),
    ];
    post_token_form(&body)
}

fn post_token_form(body: &[(&str, &str)]) -> anyhow::Result<NormalizedToken> {
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .post(TOKEN_URL)
        .form(body)
        .send()
        .context("Codex OAuth token request failed")?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("Codex OAuth token exchange failed with status {status}")
    }
    read_token_response(response)
}

fn read_token_response(response: impl Read) -> anyhow::Result<NormalizedToken> {
    let mut body = Vec::new();
    response
        .take(MAX_TOKEN_RESPONSE_BYTES + 1)
        .read_to_end(&mut body)
        .context("could not read Codex OAuth token response")?;
    if body.len() as u64 > MAX_TOKEN_RESPONSE_BYTES {
        anyhow::bail!("Codex OAuth token response too large")
    }
    let response = serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("invalid Codex OAuth token response"))?;
    normalize_token_response(response)
}

pub(crate) fn normalize_token_response(response: TokenResponse) -> anyhow::Result<NormalizedToken> {
    let access = response
        .access_token
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("OAuth token response missing access token"))?;
    let claims = jwt_payload(&access);
    let account_id = response
        .account_id_camel
        .filter(|id| !id.is_empty())
        .or_else(|| response.account_id.filter(|id| !id.is_empty()))
        .or_else(|| claims.as_ref().and_then(chatgpt_account_id))
        .or_else(|| {
            response
                .id_token
                .as_deref()
                .and_then(jwt_payload)
                .as_ref()
                .and_then(chatgpt_account_id)
        })
        .context("OAuth token response missing ChatGPT account id")?;
    let expires = match response.expires_in {
        Some(seconds) => Some(
            Utc::now()
                .timestamp()
                .checked_add(seconds)
                .context("OAuth token response expires_in is too large")?,
        ),
        // Some token responses only include the access token's JWT expiry.
        None => claims
            .as_ref()
            .and_then(|claims| claims.get("exp")?.as_i64()),
    };
    Ok(NormalizedToken {
        access,
        refresh: response.refresh_token.filter(|value| !value.is_empty()),
        expires,
        account_id,
    })
}

pub(crate) fn persist_token(paths: &AppPaths, token: NormalizedToken) -> anyhow::Result<()> {
    store::update_auth(paths, |auth| {
        auth.providers
            .insert(CODEX_PROVIDER.to_string(), token.into());
    })
}

fn wait_for_callback(
    listener: Option<TcpListener>,
    attempt: &OAuthAttempt,
    timeout: Duration,
    manual: &Receiver<String>,
) -> anyhow::Result<String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match manual.try_recv() {
            Ok(input) => return parse_manual_fallback_input(&input, attempt),
            Err(TryRecvError::Disconnected) if listener.is_none() => {
                anyhow::bail!(
                    "OAuth callback unavailable and input closed. Run: magi-gen login codex"
                )
            }
            Err(_) => {}
        }
        if let Some(listener) = &listener {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    match handle_callback_stream(&mut stream, &attempt.state, deadline) {
                        Ok(code) => return Ok(code),
                        Err(error) if error.is::<OAuthProviderRejection>() => return Err(error),
                        // Ignore stale redirects, unrelated browser requests and incomplete reads.
                        Err(_) => {}
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error).context("could not accept OAuth callback"),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!("OAuth login timed out. Run: magi-gen login codex")
}

fn handle_callback_stream(
    stream: &mut TcpStream,
    expected_state: &str,
    deadline: Instant,
) -> anyhow::Result<String> {
    // On macOS accepted sockets inherit the nonblocking listener's mode.
    stream.set_nonblocking(false)?;
    let deadline = deadline.min(Instant::now() + CALLBACK_STREAM_TIMEOUT);
    let request = read_callback_request_line(stream, deadline)?;
    let result = parse_callback_request_line(&request, expected_state);
    stream.set_write_timeout(Some(
        deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50)),
    ))?;
    let (status, body) = if result.is_ok() {
        (
            "200 OK",
            "Authorization received. Return to your terminal to confirm login.",
        )
    } else {
        (
            "400 Bad Request",
            "Invalid Codex login callback. Return to your terminal.",
        )
    };
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    result
}

fn read_callback_request_line(stream: &mut TcpStream, deadline: Instant) -> anyhow::Result<String> {
    let mut buf = [0_u8; 4096];
    let mut used = 0;
    while used < buf.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("OAuth callback read timed out")
        }
        stream.set_read_timeout(Some(remaining))?;
        let n = stream.read(&mut buf[used..])?;
        if n == 0 {
            anyhow::bail!("OAuth callback closed before request line")
        }
        if let Some(end) = buf[used..used + n].iter().position(|&b| b == b'\n') {
            return Ok(std::str::from_utf8(&buf[..used + end])?.to_owned());
        }
        used += n;
    }
    anyhow::bail!("OAuth callback request line too large")
}

fn parse_callback_request_line(line: &str, expected_state: &str) -> anyhow::Result<String> {
    let parts: Vec<_> = line.split_whitespace().collect();
    let ["GET", target, "HTTP/1.0" | "HTTP/1.1"] = parts.as_slice() else {
        anyhow::bail!("OAuth callback was malformed")
    };
    parse_redirect_target(target, expected_state)
}

fn parse_manual_fallback_input(input: &str, attempt: &OAuthAttempt) -> anyhow::Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("manual OAuth fallback was empty")
    }
    if trimmed.contains('?') || trimmed.contains("://") {
        let target = trimmed
            .strip_prefix(&attempt.redirect_uri)
            .map(|query| format!("/auth/callback{query}"));
        return parse_redirect_target(target.as_deref().unwrap_or(trimmed), &attempt.state);
    }
    if trimmed.contains(char::is_whitespace) || trimmed.contains('&') || trimmed.contains('=') {
        anyhow::bail!(
            "manual OAuth fallback was malformed; paste full redirect URL or authorization code"
        )
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, thiserror::Error)]
#[error("OAuth provider rejected login. Run: magi-gen login codex")]
struct OAuthProviderRejection;

fn parse_redirect_target(target: &str, expected_state: &str) -> anyhow::Result<String> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/auth/callback" {
        anyhow::bail!("OAuth callback used an unexpected path")
    }
    let params = parse_query(query)?;
    let mut states = params
        .iter()
        .filter(|(k, _)| k == "state")
        .map(|(_, v)| v.as_str());
    if states.next() != Some(expected_state) || states.next().is_some() {
        anyhow::bail!("OAuth callback state did not match; login was not completed")
    }
    if params.iter().any(|(k, _)| k == "error") {
        return Err(OAuthProviderRejection.into());
    }
    params
        .into_iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("OAuth callback did not include authorization code"))
}

fn jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn chatgpt_account_id(value: &Value) -> Option<String> {
    value
        .get("https://api.openai.com/auth.chatgpt_account_id")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("https://api.openai.com/auth")
                .and_then(|auth| auth.get("chatgpt_account_id"))
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("chatgpt_account_id").and_then(Value::as_str))
        .or_else(|| value.get("accountId").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .map(ToString::to_string)
}

pub(crate) fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

pub(crate) fn random_urlsafe(bytes: usize) -> String {
    let mut out = Vec::new();
    while out.len() < bytes {
        out.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    out.truncate(bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(out)
}

fn pct(input: &str) -> String {
    let mut out = String::new();
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b))
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn parse_query(query: &str) -> anyhow::Result<Vec<(String, String)>> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            Ok((decode_pct(k)?, decode_pct(v)?))
        })
        .collect()
}

fn decode_pct(input: &str) -> anyhow::Result<String> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                anyhow::bail!("OAuth callback query contains malformed percent escape");
            }
            let high = hex_digit(bytes[i + 1]).ok_or_else(|| {
                anyhow::anyhow!("OAuth callback query contains malformed percent escape")
            })?;
            let low = hex_digit(bytes[i + 2]).ok_or_else(|| {
                anyhow::anyhow!("OAuth callback query contains malformed percent escape")
            })?;
            out.push((high << 4) | low);
            i += 3;
        } else {
            out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| anyhow::anyhow!("OAuth callback query contains invalid UTF-8"))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jwt(payload_json: &str) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload_json);
        format!("{header}.{payload}.")
    }

    #[test]
    fn pkce_verifier_generation_produces_url_safe_string() {
        let verifier = random_urlsafe(64);
        assert!(!verifier.is_empty());
        assert!(
            verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }

    #[test]
    fn pkce_challenge_matches_sha256_base64_url_no_pad() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn token_response_normalization_extracts_fields() {
        let token = normalize_token_response(TokenResponse {
            access_token: Some(fake_jwt(r#"{"accountId":"acct_123"}"#)),
            refresh_token: Some("refresh".to_string()),
            expires_in: Some(3600),
            account_id_camel: None,
            account_id: None,
            id_token: None,
        })
        .unwrap();

        assert_eq!(token.refresh.as_deref(), Some("refresh"));
        assert_eq!(token.account_id, "acct_123");
        assert!(token.expires.unwrap() > Utc::now().timestamp());
    }

    #[test]
    fn jwt_account_id_extracts_nested_claim() {
        let jwt = fake_jwt(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_pi"}}"#);
        assert_eq!(
            chatgpt_account_id(&jwt_payload(&jwt).unwrap()).unwrap(),
            "acct_pi"
        );
    }

    #[test]
    fn authorize_url_contains_required_params() {
        let mut attempt = OAuthAttempt::new(1457);
        attempt.state = "state value".into();
        let url = attempt.authorization_url();
        assert!(url.starts_with(AUTHORIZE_URL));
        assert!(url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A1457%2Fauth%2Fcallback"));
        assert!(url.contains("scope=openid%20profile%20email%20offline_access"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=state%20value"));
        assert!(url.contains("id_token_add_organizations=true"));
        assert!(url.contains("codex_cli_simplified_flow=true"));
        assert!(url.contains("originator=pi"));
    }

    #[test]
    fn manual_fallback_parses_redirect_url_and_code() {
        let mut attempt = OAuthAttempt::new(1455);
        attempt.state = "expected".into();
        assert_eq!(
            parse_manual_fallback_input(
                "http://127.0.0.1:1455/auth/callback?code=manual-code&state=expected",
                &attempt
            )
            .unwrap(),
            "manual-code"
        );
        assert_eq!(
            parse_manual_fallback_input("raw-code", &attempt).unwrap(),
            "raw-code"
        );
    }

    #[test]
    fn callback_ignores_unrelated_requests_and_accepts_fragmented_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let attempt = OAuthAttempt::new(addr.port());
        let state = attempt.state.clone();
        let browser = std::thread::spawn(move || {
            for request in [
                "GET /favicon.ico HTTP/1.1",
                "GET /auth/callback?error=denied&state=old HTTP/1.1",
            ] {
                let mut stream = TcpStream::connect(addr).unwrap();
                write!(stream, "{request}\r\n\r\n").unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                assert!(response.starts_with("HTTP/1.1 400"));
            }
            let mut stream = TcpStream::connect(addr).unwrap();
            write!(stream, "GET /auth/callback?code=frag").unwrap();
            std::thread::sleep(Duration::from_millis(10));
            write!(stream, "mented&state={state} HTTP/1.1\r\n\r\n").unwrap();
        });
        let (tx, rx) = mpsc::channel();
        drop(tx); // Closed stdin must not disable the browser callback.
        let code =
            wait_for_callback(Some(listener), &attempt, Duration::from_secs(3), &rx).unwrap();
        assert_eq!(code, "fragmented");
        browser.join().unwrap();
    }

    #[test]
    fn manual_input_works_while_listening_or_without_a_callback_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let attempt = OAuthAttempt::new(1455);
        for listener in [Some(listener), None] {
            let (tx, rx) = mpsc::channel();
            tx.send("manual-code\n".into()).unwrap();
            assert_eq!(
                wait_for_callback(listener, &attempt, Duration::from_secs(1), &rx).unwrap(),
                "manual-code"
            );
        }
        let wrong_port = format!(
            "http://127.0.0.1:1457/auth/callback?code=x&state={}",
            attempt.state
        );
        assert!(parse_manual_fallback_input(&wrong_port, &attempt).is_err());
    }

    #[test]
    fn only_matching_state_can_reject_login_and_error_is_not_echoed() {
        for target in [
            "/auth/callback?error=secret&state=wrong",
            "/auth/callback?error=secret&state=ok&state=wrong",
            "/other/auth/callback?error=secret&state=ok",
        ] {
            let err = parse_redirect_target(target, "ok").unwrap_err();
            assert!(!err.is::<OAuthProviderRejection>());
            assert!(!err.to_string().contains("secret"));
        }
        let err = parse_redirect_target("/auth/callback?error=secret&state=ok", "ok").unwrap_err();
        assert!(err.is::<OAuthProviderRejection>());
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn token_response_uses_access_expiry_and_id_token_identity_as_fallbacks() {
        let response = serde_json::json!({
            "access_token": fake_jwt(r#"{"exp": 2000000000}"#),
            "id_token": fake_jwt(r#"{"chatgpt_account_id":"acct"}"#),
        });
        let token = read_token_response(response.to_string().as_bytes()).unwrap();
        assert_eq!(token.account_id, "acct");
        assert_eq!(token.expires, Some(2_000_000_000));
    }

    #[test]
    fn rejects_oversized_or_overflowing_token_responses() {
        let oversized = io::repeat(b' ').take(MAX_TOKEN_RESPONSE_BYTES + 1);
        let error = read_token_response(oversized).err().unwrap();
        assert!(error.to_string().contains("too large"));
        let body =
            br#"{"access_token":"secret","accountId":"acct","expires_in":9223372036854775807}"#;
        assert!(read_token_response(&body[..]).is_err());
    }

    #[test]
    fn callback_state_error_redacts_code() {
        let error = parse_callback_request_line(
            "GET /auth/callback?code=secret-code&state=wrong HTTP/1.1",
            "expected",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("state did not match"));
        assert!(!error.contains("secret-code"));
    }
}
