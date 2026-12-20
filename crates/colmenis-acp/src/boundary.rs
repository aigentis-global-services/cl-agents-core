//! Colmenis: the agent may run in another container, without its credentials
//! (`agent-boundary`). Off unless `COLMENIS_BOUNDARY_DIR` is set; everything the
//! harness does differently then is here or asks [`dir`].
#[cfg(unix)]
pub(crate) use enabled::*;

/// `RUST_LOG`, else `default` and the audit records of the credential service.
pub(crate) fn log_filter(default: &str) -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::EnvFilter;
    let default = || EnvFilter::new(format!("{default},agent_boundary=info"));
    crate::agent_identity::keep_out_of_logs(
        EnvFilter::try_from_default_env().unwrap_or_else(|_| default()),
    )
}

#[cfg(unix)]
mod enabled {
    use crate::config::Config;
    pub(crate) use agent_boundary::service::Guard;
    use agent_boundary::service::{self, Bases, Bridges, Identity, Model};
    use anyhow::Context;
    use colmenis_cli::desktop_provider::{discover, Provider, PROVIDER_ENV};
    use std::path::PathBuf;
    use std::sync::Arc;

    /// The directory shared with the agent's container, when there is one.
    pub(crate) fn dir() -> Option<PathBuf> {
        std::env::var_os(agent_boundary::DIR_ENV).map(PathBuf::from)
    }

    /// Offer the agent's identity and model to its container, and tell its
    /// processes where. Call it once the identity exists.
    pub(crate) fn start(config: &mut Config) -> anyhow::Result<Option<Guard>> {
        let Some(dir) = dir() else {
            return Ok(None);
        };
        let required =
            |name: &str| std::env::var(name).with_context(|| format!("{name} is not set"));
        // Without it the agent would start here, beside the credentials.
        required("COLMENIS_ACP_LAUNCH_PREFIX")?;
        let address = required(agent_boundary::SERVICE_ADDRESS_ENV)?;
        let relay = config.relay_url.clone();
        let identity = Identity {
            keys: config.keys.clone(),
            relay_url: relay.clone(),
            auth_tag: std::env::var("COLMENIS_AUTH_TAG").ok(),
            assertion: Box::new(move || match crate::agent_identity::for_relay(&relay) {
                None => Ok(String::new()),
                Some(identity) => identity
                    .assertion()
                    .ok_or("this agent has no valid relay assertion now"),
            }),
        };
        let model = Model {
            url: required(agent_boundary::MODEL_URL_ENV)?,
            key: required(agent_boundary::MODEL_KEY_ENV)?,
        };
        let bases = Bases::from_env()?;
        let bridges = Bridges::from_env()?;
        config.mcp_bridges = bridges.names().map(str::to_owned).collect();
        let guard =
            service::start(&dir, identity, model, bases, bridges).context("credential service")?;
        config.persona_env_vars.extend([
            (PROVIDER_ENV.into(), guard.provider_env(&address)),
            // colmenis-agent starts its MCP server without the worker's variables.
            (agent_boundary::SERVICE_ADDRESS_ENV.into(), address),
        ]);
        Ok(Some(guard))
    }

    /// Ask the inherited credential provider, from a Git helper.
    fn ask<T, E, F>(act: impl FnOnce(Arc<Provider>) -> F) -> Result<T, String>
    where
        E: ToString,
        F: std::future::Future<Output = Result<T, E>>,
    {
        let relay =
            std::env::var("COLMENIS_RELAY_URL").map_err(|_| "COLMENIS_RELAY_URL is not set")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(async {
            let provider = discover(&relay).await.map_err(|e| e.to_string())?;
            let provider = provider.ok_or("no credential provider")?;
            act(provider).await.map_err(|e| e.to_string())
        })
    }

    fn inherited() -> bool {
        std::env::var_os(PROVIDER_ENV).is_some()
    }

    pub(crate) fn git_credential() -> i32 {
        let sign = |event: nostr::EventBuilder| {
            ask(|provider| async move {
                let event = event.build(provider.public_key());
                provider.sign(event).await
            })
        };
        git_credential_nostr::run_with(inherited().then_some(&sign))
    }

    pub(crate) fn git_sign() -> i32 {
        use base64::{engine::general_purpose::STANDARD, Engine};
        #[derive(serde::Deserialize)]
        struct Answer {
            armored: String,
            t: u64,
            pk: String,
        }
        let sign = |payload: &[u8]| {
            let payload = STANDARD.encode(payload);
            let answer = ask(|provider| async move { provider.sign_git_object(payload).await })?;
            let Answer { armored, t, pk } =
                serde_json::from_str(&answer).map_err(|_| "unreadable signature")?;
            Ok(git_sign_nostr::Signed { armored, t, pk })
        };
        git_sign_nostr::run_with(inherited().then_some(&sign))
    }
}

/// Containers are Unix.
#[cfg(not(unix))]
mod disabled {
    pub(crate) struct Guard;

    pub(crate) fn dir() -> Option<std::path::PathBuf> {
        None
    }
    pub(crate) fn start(_: &mut crate::config::Config) -> anyhow::Result<Option<Guard>> {
        Ok(None)
    }
    pub(crate) fn git_credential() -> i32 {
        git_credential_nostr::run()
    }
    pub(crate) fn git_sign() -> i32 {
        git_sign_nostr::run()
    }
}
#[cfg(not(unix))]
pub(crate) use disabled::*;
