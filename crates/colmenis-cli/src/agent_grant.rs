//! Headless NIP-FI evidence for an agent: relay assertions exchanged for an
//! agent grant its launcher keeps in a file.
//!
//! The grant (`COLMENIS_AGENT_GRANT_FILE`) names the owner who vouches for the
//! agent; the agent's NIP-98 proof shows this process holds its key. The
//! adapter answers with a short-lived assertion for one relay. The launcher
//! may replace the file at any time, so it is read again for every exchange.
//!
//! This is the same evidence link as [`crate::federated_identity`] with
//! another credential. A long-lived harness drives [`AgentGrant::mint`]
//! itself and can leave its current assertion in a file
//! (`COLMENIS_FEDERATED_IDENTITY_ASSERTION_FILE`) for the commands it starts, so
//! each of them need not exchange the grant again.

use std::path::{Path, PathBuf};
use std::time::Duration;

use nostr::Keys;

use crate::cached_assertion::{jws_payload, lifetime_left, unix_now};
use crate::credentials::Settings;
use crate::error::CliError;
pub use crate::federated_identity::FEDERATED_IDENTITY_ADAPTER_ENV;
use crate::federated_identity::{AdapterSession, Credential, FEDERATED_IDENTITY_TOKEN_ENV};

/// Environment variable naming the file that holds the agent's grant.
pub const AGENT_GRANT_FILE_ENV: &str = "COLMENIS_AGENT_GRANT_FILE";
/// Environment variable naming the file where a harness keeps its current
/// assertion for the commands it starts.
pub const ASSERTION_FILE_ENV: &str = "COLMENIS_FEDERATED_IDENTITY_ASSERTION_FILE";
/// The NIP-FI request header an assertion travels in, as `Bearer <assertion>`.
pub const HEADER: &str = "Nostr-Federated-Identity";

/// Agent assertion endpoint, relative to the adapter base.
pub(crate) const AGENT_ASSERTION_PATH: &str = "/v1/nip-fi/agent-assertion";

/// Largest grant or assertion file read.
const MAX_FILE_BYTES: u64 = 64 * 1024;
/// A shared assertion with less time left than this is not used.
const SHARED_MIN_SECS: u64 = 30;

/// Where an agent's grant is, and where a harness shares its assertion.
pub(crate) struct GrantFiles {
    grant: PathBuf,
    shared: Option<PathBuf>,
}

impl GrantFiles {
    /// The grant as it is now, or why it cannot be used. Never names its content.
    pub(crate) fn grant(&self) -> Result<String, String> {
        let file = self.grant.display();
        let grant =
            read_bounded(&self.grant).map_err(|e| format!("cannot read the grant {file}: {e}"))?;
        let grant = grant.trim();
        if grant.is_empty() || !grant.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(format!("the grant file {file} does not hold a grant"));
        }
        Ok(grant.to_owned())
    }

    /// The harness's current assertion, when it is for this key and relay and
    /// has time left. The relay verifies it; this only skips one it would refuse.
    pub(crate) fn shared(&self, pubkey: &str, relay_url: &str) -> Option<String> {
        let assertion = read_bounded(self.shared.as_deref()?).ok()?;
        let assertion = assertion.trim();
        let claims = jws_payload(assertion)?;
        let audience = format!("https://{}", relay_url.strip_prefix("wss://")?);
        let usable = claims.get("nostr_pubkey")?.as_str()? == pubkey
            && claims.get("aud")?.as_str()? == audience
            && claims.get("exp")?.as_u64()? > unix_now() + SHARED_MIN_SECS;
        usable.then(|| assertion.to_owned())
    }
}

fn read_bounded(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// The agent-grant evidence source, or `None` when no grant file is set.
pub(crate) fn source(
    settings: &Settings,
    relay_url: &str,
) -> Result<Option<AdapterSession>, CliError> {
    let Some(grant) = settings.agent_grant_file.as_deref() else {
        return Ok(None);
    };
    if settings.federated_identity_token.is_some() {
        return Err(CliError::Auth(format!(
            "{AGENT_GRANT_FILE_ENV} and {FEDERATED_IDENTITY_TOKEN_ENV} are both set; an agent \
             uses its grant and a person their own session, so set only one"
        )));
    }
    let Some(adapter) = settings.federated_identity_adapter.as_deref() else {
        return Err(CliError::Auth(format!(
            "{AGENT_GRANT_FILE_ENV} is set but {FEDERATED_IDENTITY_ADAPTER_ENV} is not"
        )));
    };
    let files = GrantFiles {
        grant: grant.into(),
        shared: settings.assertion_file.as_deref().map(PathBuf::from),
    };
    AdapterSession::at(
        adapter,
        AGENT_ASSERTION_PATH,
        relay_url,
        Credential::AgentGrant(files),
    )
    .map(Some)
}

/// What an adapter's refusal means for an agent. `None` when the answer is not
/// the adapter's own refusal (a gateway page, a bad request, a redirect): that
/// is trouble on the way to an answer, not a decision about this agent.
pub(crate) fn refusal(status: u16, body: Option<&[u8]>, relay_url: &str) -> Option<CliError> {
    let body: serde_json::Value = serde_json::from_slice(body?).ok()?;
    let error = body.get("error")?;
    let code = error.as_str().or_else(|| error.get("code")?.as_str())?;
    Some(CliError::Auth(match (status, code) {
        (401, "invalid_grant") => {
            "the agent grant is expired, revoked or replaced (invalid_grant)".into()
        }
        (403, "authorization_denied") => format!(
            "the agent's owner has no access to {relay_url} or may no longer run agents \
             (authorization_denied)"
        ),
        (403, "binding_mismatch") => {
            "the agent grant belongs to a different key (binding_mismatch)".into()
        }
        (403, "invalid_proof") => {
            "the agent's NIP-98 proof was rejected; check this machine's clock (invalid_proof)"
                .into()
        }
        _ => return None,
    }))
}

/// A fresh assertion and how long, from now, it may be used.
pub struct Minted {
    /// The assertion (a credential: never log it).
    pub assertion: String,
    /// When to exchange the grant for the next one.
    pub refresh_in: Duration,
    /// When the relay stops accepting this one.
    pub expires_in: Duration,
}

/// Why [`AgentGrant::mint`] returned no assertion.
#[derive(Debug, thiserror::Error)]
pub enum MintError {
    /// The adapter decided against this grant. Asking again with the same
    /// grant is pointless until someone changes something.
    #[error("{0}")]
    Refused(String),
    /// No decision: the adapter or the grant file could not be read.
    #[error("{reason}")]
    Unavailable {
        /// What went wrong, without credentials.
        reason: String,
        /// The adapter's `Retry-After`, if it sent one.
        retry_after: Option<Duration>,
    },
}

/// An agent's grant for one relay, for a harness that schedules its own
/// exchanges.
pub struct AgentGrant {
    session: AdapterSession,
    keys: Keys,
}

impl AgentGrant {
    /// The grant configured in the environment, or `None` when
    /// [`AGENT_GRANT_FILE_ENV`] is unset. Nothing is read or sent yet.
    pub fn from_env(relay_url: &str, keys: &Keys) -> Result<Option<Self>, String> {
        let settings = Settings::default().with_env_evidence();
        let session = source(&settings, relay_url).map_err(|e| e.to_string())?;
        Ok(session.map(|session| Self {
            session,
            keys: keys.clone(),
        }))
    }

    /// The grant as it is on disk now, to notice that it was replaced.
    pub fn current(&self) -> Option<String> {
        match &self.session.credential {
            Credential::AgentGrant(files) => files.grant().ok(),
            Credential::Session(_) => None,
        }
    }

    /// Exchange the grant once, with no retry.
    pub async fn mint(&self) -> Result<Minted, MintError> {
        let unavailable = |reason, retry_after| MintError::Unavailable {
            reason,
            retry_after,
        };
        let (assertion, sent_at) = match self.session.mint_once(&self.keys).await {
            Ok(Ok(issued)) => issued,
            Ok(Err(transient)) => return Err(unavailable(transient.why, transient.retry_after)),
            Err(CliError::Auth(why)) => return Err(MintError::Refused(why)),
            Err(e) => return Err(unavailable(e.to_string(), None)),
        };
        let (refresh_in, expires_in) = lifetime_left(&assertion, sent_at).ok_or_else(|| {
            unavailable(
                "the assertion arrived with no lifetime left; check this machine's clock".into(),
                None,
            )
        })?;
        Ok(Minted {
            assertion,
            refresh_in,
            expires_in,
        })
    }
}

/// The assertion for one request to `relay_url` by a process that makes few of
/// them, or `None` when the environment configures no agent grant.
pub async fn assertion_from_env(relay_url: &str, keys: &Keys) -> Result<Option<String>, String> {
    let settings = Settings::default().with_env_evidence();
    match source(&settings, relay_url).map_err(|e| e.to_string())? {
        Some(session) => session.assertion(keys).await.map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::federated_identity::test_support::jws;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    const RELAY: &str = "wss://relay.example.com";
    const GRANT: &str = "bbag_first";

    type Seen = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

    fn assertion(pubkey: &str, aud: &str, lifetime: u64) -> String {
        let now = unix_now();
        jws(json!({"nostr_pubkey": pubkey, "aud": aud, "iat": now, "exp": now + lifetime}))
    }

    fn issued(req: &Value) -> (StatusCode, Value) {
        let pubkey = req["nostr_pubkey"].as_str().unwrap();
        let token = assertion(pubkey, "https://relay.example.com", 300);
        let exp = jws_payload(&token).unwrap()["exp"].clone();
        let body = json!({"assertion": token, "nostr_pubkey": pubkey, "expires_at": exp});
        (StatusCode::OK, body)
    }

    fn denied(status: u16, code: &str) -> (StatusCode, Value) {
        let body = json!({"error": {"code": code, "message": "no"}, "correlation_id": "c"});
        (StatusCode::from_u16(status).unwrap(), body)
    }

    async fn adapter<F>(respond: F) -> (String, Seen)
    where
        F: Fn(&Value) -> (StatusCode, Value) + Clone + Send + Sync + 'static,
    {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let app = axum::Router::new().route(
            &format!("/api/goose{AGENT_ASSERTION_PATH}"),
            axum::routing::post(
                move |headers: HeaderMap, body: axum::body::Bytes| async move {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let (status, body) = respond(&req);
                    log.lock().unwrap().push((headers, req));
                    (status, body.to_string()).into_response()
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/goose", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, seen)
    }

    struct Fixture {
        dir: tempfile::TempDir,
        settings: Settings,
        keys: Keys,
    }

    fn fixture(adapter: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| Some(dir.path().join(name).to_str().unwrap().to_owned());
        std::fs::write(dir.path().join("grant"), format!("{GRANT}\n")).unwrap();
        let settings = Settings {
            federated_identity_adapter: Some(adapter.into()),
            agent_grant_file: path("grant"),
            assertion_file: path("assertion"),
            ..Settings::default()
        };
        let keys = Keys::generate();
        Fixture {
            dir,
            settings,
            keys,
        }
    }

    impl Fixture {
        fn session(&self) -> AdapterSession {
            source(&self.settings, RELAY).unwrap().unwrap()
        }
        fn grant(&self) -> AgentGrant {
            AgentGrant {
                session: self.session(),
                keys: self.keys.clone(),
            }
        }
        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.dir.path().join(name), text).unwrap();
        }
    }

    #[tokio::test]
    async fn mint_sends_the_contract_request_and_rereads_the_grant() {
        let (base, seen) = adapter(issued).await;
        let f = fixture(&base);
        let grant = f.grant();
        let minted = grant.mint().await.unwrap();
        assert!((148..=150).contains(&minted.refresh_in.as_secs()));
        assert!((298..=300).contains(&minted.expires_in.as_secs()));
        f.write("grant", "bbag_second");
        grant.mint().await.unwrap();

        let seen = seen.lock().unwrap();
        let bearer = |i: usize| seen[i].0["authorization"].to_str().unwrap().to_owned();
        assert_eq!(bearer(0), format!("Bearer {GRANT}"));
        assert_eq!(bearer(1), "Bearer bbag_second", "a replaced grant is used");
        let pubkey = f.keys.public_key().to_hex();
        assert_eq!(
            seen[0].1,
            json!({"nostr_pubkey": pubkey, "relay_url": RELAY})
        );
        use base64::Engine;
        let proof = seen[0].0["nostr-authorization"].to_str().unwrap();
        let proof = base64::engine::general_purpose::STANDARD
            .decode(proof.strip_prefix("Nostr ").unwrap())
            .unwrap();
        let proof: nostr::Event = serde_json::from_slice(&proof).unwrap();
        proof.verify().unwrap();
        assert_eq!(proof.pubkey, f.keys.public_key());
        let url = format!("{base}{AGENT_ASSERTION_PATH}");
        assert!(proof.tags.iter().any(|t| t.as_slice() == ["u", &url]));
        assert!(proof.tags.iter().any(|t| t.as_slice()[0] == "payload"));
    }

    #[tokio::test]
    async fn only_the_adapters_own_denials_are_refusals() {
        // (status, body, refused)
        let cases = [
            (401, denied(401, "invalid_grant").1, true),
            (403, denied(403, "authorization_denied").1, true),
            (403, denied(403, "binding_mismatch").1, true),
            (403, denied(403, "invalid_proof").1, true),
            (403, json!({"error": "authorization_denied"}), true),
            (403, json!("blocked by a gateway"), false),
            (400, denied(400, "invalid_request").1, false),
            (404, json!({}), false),
            (429, denied(429, "rate_limited").1, false),
            (500, denied(500, "server_error").1, false),
            (503, denied(503, "issuance_unavailable").1, false),
            (200, json!({"unexpected": true}), false),
        ];
        for (status, body, refused) in cases {
            let (base, _) = adapter({
                let body = body.clone();
                move |_| (StatusCode::from_u16(status).unwrap(), body.clone())
            })
            .await;
            let error = fixture(&base).grant().mint().await.err().unwrap();
            assert_eq!(
                matches!(error, MintError::Refused(_)),
                refused,
                "{status} {body}: {error}"
            );
            assert!(!error.to_string().contains("bbag_"), "{error}");
        }
    }

    #[tokio::test]
    async fn an_unreachable_adapter_or_unusable_grant_file_is_unavailable() {
        let f = fixture("http://127.0.0.1:1");
        let error = f.grant().mint().await.err().unwrap();
        assert!(matches!(error, MintError::Unavailable { .. }), "{error}");
        assert!(!error.to_string().contains("bbag_"), "{error}");

        let (base, seen) = adapter(issued).await;
        let f = fixture(&base);
        for content in ["", "  \n", "two words", "caf\u{e9}"] {
            f.write("grant", content);
            let error = f.grant().mint().await.err().unwrap();
            assert!(matches!(error, MintError::Unavailable { .. }), "{error}");
        }
        std::fs::remove_file(f.dir.path().join("grant")).unwrap();
        assert!(f.grant().mint().await.is_err());
        assert!(seen.lock().unwrap().is_empty(), "nothing was sent");
    }

    #[tokio::test]
    async fn a_redirect_never_carries_the_grant_on() {
        let (target, stolen) = adapter(issued).await;
        let app = axum::Router::new().fallback(move || {
            let to = format!("{target}{AGENT_ASSERTION_PATH}");
            async move { axum::response::Redirect::temporary(&to) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = fixture(&base).grant().mint().await.err().unwrap();
        assert!(matches!(error, MintError::Unavailable { .. }), "{error}");
        assert!(stolen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_command_uses_the_harness_assertion_only_when_it_fits() {
        let (base, seen) = adapter(issued).await;
        let f = fixture(&base);
        let me = f.keys.public_key().to_hex();
        let other = Keys::generate().public_key().to_hex();
        let here = "https://relay.example.com";

        let shared = assertion(&me, here, 300);
        f.write("assertion", &shared);
        let got = f.session().assertion(&f.keys).await.unwrap();
        assert_eq!(got, Some(shared));
        assert!(seen.lock().unwrap().is_empty(), "no exchange needed");

        for unfit in [
            assertion(&me, "https://elsewhere.example.com", 300),
            assertion(&other, here, 300),
            assertion(&me, here, 20),
            "garbage".into(),
        ] {
            f.write("assertion", &unfit);
            let before = seen.lock().unwrap().len();
            let got = f.session().assertion(&f.keys).await.unwrap().unwrap();
            assert_ne!(got, unfit);
            assert_eq!(seen.lock().unwrap().len(), before + 1, "exchanged instead");
        }
    }

    #[test]
    fn the_grant_settings_must_be_complete_and_unambiguous() {
        let f = fixture("https://adapter.example");
        assert!(source(&Settings::default(), RELAY).unwrap().is_none());
        let with = |change: fn(&mut Settings)| {
            let mut settings = fixture("https://adapter.example").settings;
            change(&mut settings);
            source(&settings, RELAY).err().unwrap().to_string()
        };
        assert!(with(|s| s.federated_identity_adapter = None).contains("ADAPTER is not"));
        assert!(with(|s| s.federated_identity_token = Some("t".into())).contains("both set"));
        assert!(
            with(|s| s.federated_identity_adapter = Some("http://adapter.example".into()))
                .contains("must use https")
        );
        assert!(!format!("{:?}", f.session()).contains("bbag_"));
    }
}
