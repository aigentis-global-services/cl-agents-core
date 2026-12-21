//! NIP-05 identity verification endpoint.

use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Json, Response},
};
use hex;
use serde::Deserialize;

use crate::state::AppState;

/// Query parameters for the NIP-05 identity verification endpoint.
#[derive(Deserialize)]
pub struct Nip05Query {
    /// The local part of the NIP-05 identifier to look up (e.g. `alice` from `alice@relay.example`).
    pub name: Option<String>,
}

/// `GET /.well-known/nostr.json` — NIP-05 identity verification.
/// No authentication required — public discovery endpoint.
///
/// Colmenis modification: answers names only with `COLMENIS_NIP05_PUBLIC=true`;
/// otherwise every lookup gets no names, so the route confirms no member's
/// handle to anyone (community guests and non-members included).
pub async fn nostr_nip05(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Nip05Query>,
) -> Response {
    // Row zero: bind this public request to its community from the request host
    // before the tenant-scoped lookup, identical to the bridge/WS doors. An
    // unmapped host falls through to the empty `{names,relays}` response — never
    // a default tenant, never echoing which communities exist on this deployment.
    let raw_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let json = match (
        params.name.filter(|_| state.config.nip05_public),
        crate::tenant::bind_community(&*state, raw_host).await,
    ) {
        (Some(n), Ok(tenant)) => {
            let name = n.to_lowercase();
            // NIP-05 identity is host-scoped in a multi-tenant relay: the
            // community is already bound from Host, and the handle domain must
            // match that same tenant host (not process-global config.relay_url).
            let domain = extract_domain(tenant.host());
            match state
                .db
                .get_user_by_nip05(tenant.community(), &name, &domain)
                .await
            {
                Ok(Some(user)) => {
                    let hex_pubkey = hex::encode(&user.pubkey);
                    let relay_url =
                        relay_url_for_tenant_host(&state.config.relay_url, tenant.host());
                    serde_json::json!({
                        "names": { (name): hex_pubkey.clone() },
                        "relays": { (hex_pubkey): [relay_url] }
                    })
                }
                _ => serde_json::json!({ "names": {}, "relays": {} }),
            }
        }
        _ => serde_json::json!({ "names": {}, "relays": {} }),
    };

    let mut response = Json(json).into_response();
    response.headers_mut().insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}

/// Validate and canonicalize a NIP-05 handle: must be `local@domain` where domain
/// matches the bound tenant host. Returns the lowercased canonical form, or an
/// error message. `expected_host_or_url` may be either a bare Host authority or
/// a relay URL; only its host/domain component is compared.
pub(crate) fn canonicalize_nip05(raw: &str, expected_host_or_url: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty".into());
    }
    let (local, domain) = trimmed
        .split_once('@')
        .ok_or_else(|| "nip05_handle must be in user@domain format".to_string())?;
    if local.is_empty() || domain.is_empty() {
        return Err("nip05_handle must be in user@domain format".to_string());
    }
    let expected_domain = extract_domain(expected_host_or_url);
    let canonical_domain = domain.to_lowercase();
    if canonical_domain != expected_domain {
        return Err(format!(
            "nip05_handle domain must match this relay ({})",
            expected_domain
        ));
    }
    Ok(format!("{}@{}", local.to_lowercase(), canonical_domain))
}

/// Build the relay URL advertised in the NIP-05 `relays` map for the bound
/// tenant. Preserve the deployment scheme from config, but never the configured
/// host: in a host-per-community deployment the request tenant host is the
/// relay identity clients must follow back.
pub(crate) fn relay_url_for_tenant_host(config_relay_url: &str, tenant_host: &str) -> String {
    let scheme = if config_relay_url.trim_start().starts_with("wss://") {
        "wss"
    } else {
        "ws"
    };
    format!("{scheme}://{tenant_host}")
}

/// Extract the domain (host) from a URL string.
/// e.g. "ws://localhost:3000" → "localhost", "wss://colmenis.example" → "colmenis.example"
pub(crate) fn extract_domain(url: &str) -> String {
    url.trim_start_matches("wss://")
        .trim_start_matches("ws://")
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split(':')
        .next()
        .unwrap_or("localhost")
        .split('/')
        .next()
        .unwrap_or("localhost")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_nip05_accepts_bound_tenant_host_not_config_url() {
        assert_eq!(
            canonicalize_nip05("Alice@tenant-b.example", "tenant-b.example").unwrap(),
            "alice@tenant-b.example"
        );
        assert!(canonicalize_nip05("alice@config.example", "tenant-b.example").is_err());
    }

    #[test]
    fn relay_url_for_tenant_host_uses_config_scheme_but_tenant_host() {
        assert_eq!(
            relay_url_for_tenant_host("wss://config.example", "tenant-b.example"),
            "wss://tenant-b.example"
        );
        assert_eq!(
            relay_url_for_tenant_host("ws://config.example", "localhost:3100"),
            "ws://localhost:3100"
        );
    }

    // Needs a seeded database, so it lives in the isolated PostgreSQL lane
    // (scripts/check-postgres-test-discovery.py finds it by this module name).
    mod postgres_tests {
        use super::*;

        /// Colmenis addition: with `COLMENIS_NIP05_PUBLIC` off (the default) the
        /// unauthenticated lookup never confirms a member's handle.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn a_handle_resolves_only_when_nip05_is_public() {
            let host = format!("nip05-{}.example.org", uuid::Uuid::new_v4().simple());
            let lookup = |public: bool| {
                let host = host.clone();
                async move {
                    let state =
                        crate::state::tests::test_state_configured(|c| c.nip05_public = public)
                            .await;
                    let community = state
                        .db
                        .ensure_configured_community(&host)
                        .await
                        .expect("community")
                        .id;
                    let pubkey = [7u8; 32];
                    state
                        .db
                        .ensure_user(community, &pubkey)
                        .await
                        .expect("user");
                    state
                        .db
                        .update_user_profile(
                            community,
                            &pubkey,
                            None,
                            None,
                            None,
                            Some(&format!("alice@{host}")),
                        )
                        .await
                        .expect("handle");
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        axum::http::header::HOST,
                        HeaderValue::from_str(&host).unwrap(),
                    );
                    let response = nostr_nip05(
                        State(state),
                        headers,
                        Query(Nip05Query {
                            name: Some("alice".to_string()),
                        }),
                    )
                    .await;
                    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
                }
            };
            assert_eq!(
                lookup(false).await,
                serde_json::json!({ "names": {}, "relays": {} })
            );
            assert_eq!(lookup(true).await["names"]["alice"], hex::encode([7u8; 32]));
        }
    }
}
