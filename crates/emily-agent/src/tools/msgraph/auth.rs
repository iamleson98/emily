//! Signing in to a Microsoft account: the OAuth 2.0 device code flow, the refresh token in the
//! secret store (Windows Credential Manager) and short-lived access tokens kept in memory.
//!
//! The user registers their own free app in Microsoft Entra and puts its client id in the
//! config (`[microsoft] client_id`). There is no secret: this is a public client. Tokens are
//! never logged and never put into error messages.
//!
//! Everything here is plain HTTP and serde, so it compiles and is tested on every system; only
//! the Windows tool registration is Windows-only.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_core::config::MicrosoftConfig;
use serde::Deserialize;

/// What Emily asks the user to allow. `Mail.ReadWrite` is only for creating drafts: no tool
/// ever sends mail (and `Mail.Send` is not requested).
pub const SCOPES: &str = "offline_access User.Read Calendars.ReadWrite Contacts.Read \
                          Mail.ReadWrite Tasks.ReadWrite Notes.ReadWrite";

/// Secret-store id of the refresh token.
pub const SECRET_ID: &str = "microsoft-refresh-token";

const LOGIN_BASE: &str = "https://login.microsoftonline.com";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Access tokens this close to their end are replaced.
const EXPIRY_MARGIN: Duration = Duration::from_secs(120);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Why there is no usable sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// No `client_id` in the config.
    NotConfigured,
    /// The config values cannot be used.
    BadSettings(String),
    /// No refresh token saved.
    NotSignedIn,
    /// The saved sign-in no longer works (expired, revoked or password changed).
    Expired,
    /// The user did not finish signing in before the code ran out.
    CodeExpired,
    /// The user (or an admin) said no.
    Declined,
    /// Anything else: network trouble, the secret store, an unexpected answer.
    Other(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => f.write_str(
                "The Microsoft account is not set up. Tell the user to register a free app in \
                 Microsoft Entra, put its client id in the config under [microsoft], and run \
                 `emily account login` (see \"Microsoft account on Windows\" in the README).",
            ),
            Self::BadSettings(why) => write!(f, "The [microsoft] settings are not valid: {why}."),
            Self::NotSignedIn => f.write_str(
                "Not signed in to a Microsoft account. Tell the user to run `emily account \
                 login` in a terminal (see \"Microsoft account on Windows\" in the README).",
            ),
            Self::Expired => f.write_str(
                "The Microsoft sign-in has expired or was removed. Tell the user to run `emily \
                 account login` again.",
            ),
            Self::CodeExpired => {
                f.write_str("The sign-in code ran out before sign-in finished. Run it again.")
            }
            Self::Declined => f.write_str("The sign-in was declined."),
            Self::Other(why) => write!(f, "Microsoft sign-in problem: {why}"),
        }
    }
}

impl std::error::Error for AuthError {}

/// Config values checked and ready to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Application (client) id.
    pub client_id: String,
    /// `common`, `consumers`, `organizations` or a tenant id.
    pub tenant: String,
}

impl Settings {
    /// From the config; fails when there is no client id or a value is unusable.
    pub fn from_config(cfg: &MicrosoftConfig) -> Result<Self, AuthError> {
        let client_id = cfg.client_id.trim();
        if client_id.is_empty() {
            return Err(AuthError::NotConfigured);
        }
        if !client_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(AuthError::BadSettings(
                "client_id should look like 11111111-2222-3333-4444-555555555555".into(),
            ));
        }
        let tenant = cfg.tenant.trim();
        if tenant.is_empty()
            || !tenant
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        {
            return Err(AuthError::BadSettings(
                "tenant should be common, consumers, organizations or a tenant id".into(),
            ));
        }
        Ok(Self {
            client_id: client_id.to_owned(),
            tenant: tenant.to_owned(),
        })
    }

    fn device_code_url(&self) -> String {
        format!("{LOGIN_BASE}/{}/oauth2/v2.0/devicecode", self.tenant)
    }

    fn token_url(&self) -> String {
        format!("{LOGIN_BASE}/{}/oauth2/v2.0/token", self.tenant)
    }
}

/// An `application/x-www-form-urlencoded` body.
pub fn form_body(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The HTTP layer of the sign-in, so the flow can be tested without a network.
#[async_trait]
pub trait FormPost: Send + Sync {
    /// POST a form; returns the status code and the body text.
    async fn post_form(&self, url: &str, body: String) -> Result<(u16, String), String>;
}

#[async_trait]
impl FormPost for reqwest::Client {
    async fn post_form(&self, url: &str, body: String) -> Result<(u16, String), String> {
        let resp = self
            .post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .timeout(REQUEST_TIMEOUT)
            .body(body)
            .send()
            .await
            .map_err(|e| format!("could not reach Microsoft ({})", e.without_url()))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| {
            format!(
                "could not read the answer from Microsoft ({})",
                e.without_url()
            )
        })?;
        Ok((status, text))
    }
}

/// What Microsoft sends back to start a device sign-in.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DeviceCode {
    /// Secret code Emily polls with. Not shown to the user.
    pub device_code: String,
    /// The short code the user types.
    pub user_code: String,
    /// The page to open, e.g. `https://microsoft.com/devicelogin`.
    pub verification_uri: String,
    /// Seconds the code stays valid.
    pub expires_in: u64,
    /// Seconds to wait between polls.
    #[serde(default)]
    pub interval: Option<u64>,
}

/// Tokens from a successful sign-in or refresh.
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct TokenSet {
    /// Short-lived token for Microsoft Graph.
    pub access_token: String,
    /// Long-lived token; a refresh may or may not bring a new one.
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Seconds the access token lives.
    #[serde(default)]
    pub expires_in: u64,
}

// No token must ever reach a log line, even through `{:?}`.
impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenSet(..)")
    }
}

/// One answer of the token endpoint, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenStep {
    /// Signed in.
    Done(TokenSet),
    /// The user has not finished yet; ask again after the interval.
    Pending,
    /// Ask less often (add 5 seconds).
    SlowDown,
    /// The sign-in is over.
    Failed(AuthError),
}

#[derive(Deserialize)]
struct OAuthError {
    error: String,
    #[serde(default)]
    error_description: String,
}

/// Read an answer of the token endpoint (device polling and refresh alike).
pub fn interpret_token_response(status: u16, body: &str) -> TokenStep {
    if (200..300).contains(&status) {
        return match serde_json::from_str::<TokenSet>(body) {
            Ok(t) if !t.access_token.is_empty() => TokenStep::Done(t),
            _ => TokenStep::Failed(AuthError::Other(
                "Microsoft's answer had no access token".into(),
            )),
        };
    }
    let Ok(err) = serde_json::from_str::<OAuthError>(body) else {
        return TokenStep::Failed(AuthError::Other(format!(
            "Microsoft answered with HTTP {status}"
        )));
    };
    match err.error.as_str() {
        "authorization_pending" => TokenStep::Pending,
        "slow_down" => TokenStep::SlowDown,
        "expired_token" | "code_expired" => TokenStep::Failed(AuthError::CodeExpired),
        "authorization_declined" | "access_denied" => TokenStep::Failed(AuthError::Declined),
        // The saved sign-in is dead: password changed, access removed, token too old.
        "invalid_grant" | "interaction_required" | "consent_required" => {
            TokenStep::Failed(AuthError::Expired)
        }
        other => {
            let first_line = err.error_description.lines().next().unwrap_or("").trim();
            TokenStep::Failed(AuthError::Other(if first_line.is_empty() {
                other.to_owned()
            } else {
                format!("{other}: {first_line}")
            }))
        }
    }
}

/// Ask Microsoft for a device code.
pub async fn request_device_code(
    http: &dyn FormPost,
    settings: &Settings,
) -> Result<DeviceCode, AuthError> {
    let body = form_body(&[("client_id", &settings.client_id), ("scope", SCOPES)]);
    let (status, text) = http
        .post_form(&settings.device_code_url(), body)
        .await
        .map_err(AuthError::Other)?;
    if !(200..300).contains(&status) {
        return Err(match interpret_token_response(status, &text) {
            TokenStep::Failed(e) => e,
            _ => AuthError::Other(format!("Microsoft answered with HTTP {status}")),
        });
    }
    serde_json::from_str(&text)
        .map_err(|_| AuthError::Other("unexpected answer to the device code request".into()))
}

/// Poll until the user has signed in, said no, or the code ran out.
pub async fn wait_for_login(
    http: &dyn FormPost,
    settings: &Settings,
    code: &DeviceCode,
) -> Result<TokenSet, AuthError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(code.expires_in);
    let mut interval = code.interval.unwrap_or(5).max(1);
    let body = form_body(&[
        ("grant_type", DEVICE_GRANT),
        ("client_id", &settings.client_id),
        ("device_code", &code.device_code),
    ]);
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if tokio::time::Instant::now() > deadline {
            return Err(AuthError::CodeExpired);
        }
        let (status, text) = http
            .post_form(&settings.token_url(), body.clone())
            .await
            .map_err(AuthError::Other)?;
        match interpret_token_response(status, &text) {
            TokenStep::Done(t) => return Ok(t),
            TokenStep::Pending => {}
            TokenStep::SlowDown => interval += 5,
            TokenStep::Failed(e) => return Err(e),
        }
    }
}

/// Trade a refresh token for a new access token.
pub async fn refresh(
    http: &dyn FormPost,
    settings: &Settings,
    refresh_token: &str,
) -> Result<TokenSet, AuthError> {
    let body = form_body(&[
        ("grant_type", "refresh_token"),
        ("client_id", &settings.client_id),
        ("refresh_token", refresh_token),
        ("scope", SCOPES),
    ]);
    let (status, text) = http
        .post_form(&settings.token_url(), body)
        .await
        .map_err(AuthError::Other)?;
    match interpret_token_response(status, &text) {
        TokenStep::Done(t) => Ok(t),
        TokenStep::Failed(e) => Err(e),
        TokenStep::Pending | TokenStep::SlowDown => Err(AuthError::Expired),
    }
}

/// Save the refresh token in the secret store.
pub fn save_refresh_token(token: &str) -> Result<(), AuthError> {
    emily_core::secrets::set(SECRET_ID, token)
        .map_err(|e| AuthError::Other(format!("could not save the sign-in: {e}")))
}

/// The saved refresh token, if any.
pub fn saved_refresh_token() -> Result<Option<String>, AuthError> {
    emily_core::secrets::get_stored(SECRET_ID)
        .map_err(|e| AuthError::Other(format!("could not read the saved sign-in: {e}")))
}

/// Remove the saved sign-in and the in-memory access token.
pub fn sign_out() -> Result<(), AuthError> {
    clear_cache();
    emily_core::secrets::delete(SECRET_ID)
        .map_err(|e| AuthError::Other(format!("could not remove the saved sign-in: {e}")))
}

struct Cached {
    client_id: String,
    token: String,
    expires: Instant,
}

static CACHE: tokio::sync::Mutex<Option<Cached>> = tokio::sync::Mutex::const_new(None);

fn clear_cache() {
    if let Ok(mut guard) = CACHE.try_lock() {
        *guard = None;
    }
}

/// An access token for Microsoft Graph: the cached one, or a fresh one made from the saved
/// refresh token (which is replaced when Microsoft sends a new one).
pub async fn access_token(http: &dyn FormPost, cfg: &MicrosoftConfig) -> Result<String, AuthError> {
    let settings = Settings::from_config(cfg)?;
    // Held during the refresh so two tools asked at once do not both use (and rotate) the
    // same refresh token.
    let mut cache = CACHE.lock().await;
    if let Some(c) = cache.as_ref()
        && c.client_id == settings.client_id
        && c.expires > Instant::now() + EXPIRY_MARGIN
    {
        return Ok(c.token.clone());
    }
    let saved = saved_refresh_token()?.ok_or(AuthError::NotSignedIn)?;
    let tokens = refresh(http, &settings, &saved).await?;
    if let Some(new) = tokens.refresh_token.as_deref()
        && new != saved
    {
        save_refresh_token(new)?;
    }
    *cache = Some(Cached {
        client_id: settings.client_id,
        token: tokens.access_token.clone(),
        expires: Instant::now() + Duration::from_secs(tokens.expires_in.max(60)),
    });
    Ok(tokens.access_token)
}

/// "Ann Lee (ann@outlook.com)" from a `/me` answer.
pub fn describe_account(me: &serde_json::Value) -> String {
    let text = |k: &str| {
        me.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
    };
    let name = text("displayName");
    let mail = if text("mail").is_empty() {
        text("userPrincipalName")
    } else {
        text("mail")
    };
    match (name.is_empty(), mail.is_empty()) {
        (false, false) => format!("{name} ({mail})"),
        (false, true) => name.to_owned(),
        (true, false) => mail.to_owned(),
        (true, true) => "your Microsoft account".to_owned(),
    }
}

/// Who is signed in, asked from Microsoft Graph with an access token.
pub async fn account_name(http: &reqwest::Client, access_token: &str) -> Result<String, AuthError> {
    let resp = http
        .get(format!(
            "{}/me?$select=displayName,mail,userPrincipalName",
            super::client::BASE
        ))
        .bearer_auth(access_token)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            AuthError::Other(format!("could not reach Microsoft ({})", e.without_url()))
        })?;
    if !resp.status().is_success() {
        return Err(AuthError::Other(format!(
            "Microsoft answered with HTTP {}",
            resp.status().as_u16()
        )));
    }
    let me: serde_json::Value = resp
        .json()
        .await
        .map_err(|_| AuthError::Other("unexpected answer about the account".into()))?;
    Ok(describe_account(&me))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers from a script and remembers what was posted.
    struct Fake {
        answers: Mutex<Vec<(u16, String)>>,
        posted: Mutex<Vec<(String, String)>>,
    }

    impl Fake {
        fn new(answers: &[(u16, &str)]) -> Self {
            Self {
                answers: Mutex::new(
                    answers
                        .iter()
                        .rev()
                        .map(|(s, b)| (*s, (*b).to_owned()))
                        .collect(),
                ),
                posted: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl FormPost for Fake {
        async fn post_form(&self, url: &str, body: String) -> Result<(u16, String), String> {
            self.posted.lock().unwrap().push((url.to_owned(), body));
            self.answers
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| "no more answers".to_owned())
        }
    }

    fn settings() -> Settings {
        Settings::from_config(&MicrosoftConfig {
            client_id: "11111111-2222-3333-4444-555555555555".into(),
            tenant: "common".into(),
        })
        .unwrap()
    }

    const DEVICE_CODE: &str = r#"{"user_code":"ABCD1234","device_code":"DEV-SECRET","verification_uri":"https://microsoft.com/devicelogin","expires_in":900,"interval":5,"message":"To sign in..."}"#;
    const PENDING: &str = r#"{"error":"authorization_pending","error_description":"AADSTS70016: pending\r\nTrace ID: x"}"#;
    const TOKENS: &str = r#"{"token_type":"Bearer","scope":"User.Read","expires_in":3599,"access_token":"AT-SECRET","refresh_token":"RT-SECRET"}"#;

    #[test]
    fn settings_need_a_client_id_and_safe_values() {
        let none = MicrosoftConfig::default();
        assert_eq!(Settings::from_config(&none), Err(AuthError::NotConfigured));
        let bad_tenant = MicrosoftConfig {
            client_id: "abc".into(),
            tenant: "x/../y".into(),
        };
        assert!(matches!(
            Settings::from_config(&bad_tenant),
            Err(AuthError::BadSettings(_))
        ));
        let bad_id = MicrosoftConfig {
            client_id: "a b".into(),
            tenant: "common".into(),
        };
        assert!(matches!(
            Settings::from_config(&bad_id),
            Err(AuthError::BadSettings(_))
        ));
        let s = settings();
        assert_eq!(
            s.token_url(),
            "https://login.microsoftonline.com/common/oauth2/v2.0/token"
        );
        assert_eq!(
            s.device_code_url(),
            "https://login.microsoftonline.com/common/oauth2/v2.0/devicecode"
        );
    }

    #[test]
    fn scopes_never_allow_sending_mail() {
        assert!(!SCOPES.contains("Send"));
        for needed in [
            "offline_access",
            "Calendars.ReadWrite",
            "Tasks.ReadWrite",
            "Notes.ReadWrite",
        ] {
            assert!(SCOPES.contains(needed), "{needed}");
        }
    }

    #[test]
    fn forms_are_url_encoded() {
        assert_eq!(
            form_body(&[("a", "x y"), ("scope", "User.Read offline_access")]),
            "a=x%20y&scope=User.Read%20offline_access"
        );
    }

    #[test]
    fn token_answers_are_read() {
        match interpret_token_response(200, TOKENS) {
            TokenStep::Done(t) => {
                assert_eq!(t.access_token, "AT-SECRET");
                assert_eq!(t.refresh_token.as_deref(), Some("RT-SECRET"));
                assert_eq!(t.expires_in, 3599);
                assert!(!format!("{t:?}").contains("SECRET"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(interpret_token_response(400, PENDING), TokenStep::Pending);
        assert_eq!(
            interpret_token_response(400, r#"{"error":"slow_down"}"#),
            TokenStep::SlowDown
        );
        assert_eq!(
            interpret_token_response(400, r#"{"error":"expired_token"}"#),
            TokenStep::Failed(AuthError::CodeExpired)
        );
        assert_eq!(
            interpret_token_response(400, r#"{"error":"authorization_declined"}"#),
            TokenStep::Failed(AuthError::Declined)
        );
        assert_eq!(
            interpret_token_response(
                400,
                r#"{"error":"invalid_grant","error_description":"AADSTS700082: expired"}"#
            ),
            TokenStep::Failed(AuthError::Expired)
        );
        match interpret_token_response(
            400,
            r#"{"error":"invalid_client","error_description":"AADSTS7000218: no secret\r\nTrace ID: 1"}"#,
        ) {
            TokenStep::Failed(AuthError::Other(m)) => {
                assert_eq!(m, "invalid_client: AADSTS7000218: no secret");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            interpret_token_response(502, "<html>"),
            TokenStep::Failed(AuthError::Other(_))
        ));
        assert!(matches!(
            interpret_token_response(200, "{}"),
            TokenStep::Failed(_)
        ));
    }

    #[tokio::test]
    async fn the_device_code_request_asks_for_the_scopes() {
        let fake = Fake::new(&[(200, DEVICE_CODE)]);
        let code = request_device_code(&fake, &settings()).await.unwrap();
        assert_eq!(code.user_code, "ABCD1234");
        assert_eq!(code.interval, Some(5));
        let posted = fake.posted.lock().unwrap();
        assert!(posted[0].0.ends_with("/common/oauth2/v2.0/devicecode"));
        assert!(
            posted[0]
                .1
                .contains("client_id=11111111-2222-3333-4444-555555555555")
        );
        assert!(posted[0].1.contains("scope=offline_access%20User.Read"));
        assert!(!posted[0].1.contains("client_secret"));
    }

    #[tokio::test]
    async fn a_refused_device_code_request_reports_why() {
        let fake = Fake::new(&[(
            400,
            r#"{"error":"unauthorized_client","error_description":"AADSTS70002: not a public client"}"#,
        )]);
        let err = request_device_code(&fake, &settings()).await.unwrap_err();
        assert_eq!(
            err,
            AuthError::Other("unauthorized_client: AADSTS70002: not a public client".into())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn polling_waits_through_pending_and_slow_down_then_succeeds() {
        let fake = Fake::new(&[
            (400, PENDING),
            (400, r#"{"error":"slow_down"}"#),
            (400, PENDING),
            (200, TOKENS),
        ]);
        let code: DeviceCode = serde_json::from_str(DEVICE_CODE).unwrap();
        let started = tokio::time::Instant::now();
        let tokens = wait_for_login(&fake, &settings(), &code).await.unwrap();
        assert_eq!(tokens.refresh_token.as_deref(), Some("RT-SECRET"));
        // 5 + 5 + 10 + 10 seconds: slow_down adds 5 seconds to every later wait.
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        let posted = fake.posted.lock().unwrap();
        assert_eq!(posted.len(), 4);
        assert!(
            posted[0]
                .1
                .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code")
        );
        assert!(posted[0].1.contains("device_code=DEV-SECRET"));
    }

    #[tokio::test(start_paused = true)]
    async fn polling_stops_when_the_code_runs_out_or_the_user_declines() {
        let mut code: DeviceCode = serde_json::from_str(DEVICE_CODE).unwrap();
        code.expires_in = 12;
        let fake = Fake::new(&[(400, PENDING), (400, PENDING), (400, PENDING)]);
        assert_eq!(
            wait_for_login(&fake, &settings(), &code).await.unwrap_err(),
            AuthError::CodeExpired
        );
        let fake = Fake::new(&[(400, r#"{"error":"authorization_declined"}"#)]);
        let code: DeviceCode = serde_json::from_str(DEVICE_CODE).unwrap();
        assert_eq!(
            wait_for_login(&fake, &settings(), &code).await.unwrap_err(),
            AuthError::Declined
        );
    }

    #[tokio::test]
    async fn refreshing_sends_the_refresh_token_and_no_secret() {
        let fake = Fake::new(&[(200, TOKENS)]);
        let t = refresh(&fake, &settings(), "OLD-RT").await.unwrap();
        assert_eq!(t.access_token, "AT-SECRET");
        {
            let posted = fake.posted.lock().unwrap();
            assert!(posted[0].1.contains("grant_type=refresh_token"));
            assert!(posted[0].1.contains("refresh_token=OLD-RT"));
            assert!(!posted[0].1.contains("client_secret"));
        }
        let fake = Fake::new(&[(400, r#"{"error":"invalid_grant"}"#)]);
        assert_eq!(
            refresh(&fake, &settings(), "x").await.unwrap_err(),
            AuthError::Expired
        );
    }

    #[test]
    fn the_account_is_described_with_name_and_address() {
        let me = serde_json::json!({"displayName": "Ann Lee", "mail": null, "userPrincipalName": "ann@outlook.com"});
        assert_eq!(describe_account(&me), "Ann Lee (ann@outlook.com)");
        assert_eq!(
            describe_account(&serde_json::json!({"mail": "a@b.c"})),
            "a@b.c"
        );
        assert_eq!(
            describe_account(&serde_json::json!({})),
            "your Microsoft account"
        );
    }

    #[test]
    fn messages_tell_the_user_what_to_run() {
        for e in [
            AuthError::NotConfigured,
            AuthError::NotSignedIn,
            AuthError::Expired,
        ] {
            assert!(e.to_string().contains("emily account login"), "{e}");
        }
    }
}
