//! Compatibility for environment variables named before the product became Colmenis.
//!
//! Every binary calls [`promote_legacy_env`] first thing in `main`. A variable named
//! `BUZZ_<NAME>` is copied to `COLMENIS_<NAME>` when that name is not set, and the legacy
//! name is removed so child processes see only the current names. Deployments that still
//! set the legacy names keep working while they move to the new ones.
// TODO(rename-cleanup): remove this crate and its calls once no deployment sets `BUZZ_*`.

use std::ffi::{OsStr, OsString};

/// Prefix of the current variable names.
pub const PREFIX: &str = "COLMENIS_";
/// Prefix of the variable names before the rename.
pub const LEGACY_PREFIX: &str = "BUZZ_";

/// What [`plan`] decided for the process environment.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Current names to set, with the value read from the legacy name.
    pub set: Vec<(OsString, OsString)>,
    /// Legacy names to remove.
    pub remove: Vec<OsString>,
    /// Legacy names that were ignored because the current name is set too.
    pub shadowed: Vec<OsString>,
}

/// The current name for a legacy name, or `None` when `name` is not a legacy name.
pub fn current_name_of(name: &OsStr) -> Option<OsString> {
    let rest = name.to_str()?.strip_prefix(LEGACY_PREFIX)?;
    (!rest.is_empty()).then(|| OsString::from(format!("{PREFIX}{rest}")))
}

/// The current name of a multicall command invoked by its name before the rename.
/// Deployments still exec `buzz-acp`, `buzz-agent`, `buzz-dev-mcp` and `buzz`, so the
/// images keep those names as links; any other name is returned unchanged.
// TODO(rename-cleanup): drop the legacy command names with their image links.
pub fn current_command_name(name: &str) -> &str {
    match name {
        "buzz" => "colmenis",
        "buzz-acp" => "colmenis-acp",
        "buzz-agent" => "colmenis-agent",
        "buzz-dev-mcp" => "colmenis-dev-mcp",
        other => other,
    }
}

/// Decides how to promote the legacy variables in `vars`, without touching the process.
pub fn plan<I>(vars: I) -> Plan
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let vars: Vec<(OsString, OsString)> = vars.into_iter().collect();
    let is_set = |name: &OsStr| vars.iter().any(|(k, _)| k == name);
    let mut plan = Plan::default();
    for (name, value) in &vars {
        let Some(current) = current_name_of(name) else {
            continue;
        };
        if is_set(&current) {
            plan.shadowed.push(name.clone());
        } else {
            plan.set.push((current, value.clone()));
        }
        plan.remove.push(name.clone());
    }
    plan
}

/// Promotes legacy variables in the process environment and returns the legacy names read.
///
/// Call it before any thread that reads the environment starts.
pub fn promote_legacy_env() -> Vec<String> {
    let plan = plan(std::env::vars_os());
    for (name, value) in &plan.set {
        std::env::set_var(name, value);
    }
    for name in &plan.remove {
        std::env::remove_var(name);
    }
    plan.remove
        .iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

/// [`promote_legacy_env`], with one deprecation warning on stderr naming the variables.
pub fn promote_legacy_env_and_warn() {
    let read = promote_legacy_env();
    if !read.is_empty() {
        eprintln!(
            "warning: deprecated environment variables {} were read as {PREFIX}*; rename them",
            read.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn legacy_name_is_copied_to_the_current_name_and_removed() {
        let plan = plan(vars(&[
            ("BUZZ_RELAY_URL", "wss://relay.example"),
            ("PATH", "/bin"),
        ]));
        assert_eq!(
            plan.set,
            vec![(os("COLMENIS_RELAY_URL"), os("wss://relay.example"))]
        );
        assert_eq!(plan.remove, vec![os("BUZZ_RELAY_URL")]);
        assert!(plan.shadowed.is_empty());
    }

    #[test]
    fn current_name_wins_over_the_legacy_name() {
        let plan = plan(vars(&[
            ("BUZZ_PRIVATE_KEY", "old"),
            ("COLMENIS_PRIVATE_KEY", "new"),
        ]));
        assert!(plan.set.is_empty());
        assert_eq!(plan.remove, vec![os("BUZZ_PRIVATE_KEY")]);
        assert_eq!(plan.shadowed, vec![os("BUZZ_PRIVATE_KEY")]);
    }

    #[test]
    fn other_variables_and_the_bare_prefix_are_left_alone() {
        let plan = plan(vars(&[("BUZZ_", "x"), ("XBUZZ_A", "y"), ("buzz_a", "z")]));
        assert_eq!(plan, Plan::default());
    }

    #[test]
    fn promotion_changes_the_process_environment() {
        std::env::set_var("BUZZ_ENV_COMPAT_PROBE", "value");
        std::env::remove_var("COLMENIS_ENV_COMPAT_PROBE");
        let read = promote_legacy_env();
        assert!(read.contains(&"BUZZ_ENV_COMPAT_PROBE".to_owned()));
        assert_eq!(
            std::env::var("COLMENIS_ENV_COMPAT_PROBE").as_deref(),
            Ok("value")
        );
        assert!(std::env::var_os("BUZZ_ENV_COMPAT_PROBE").is_none());
        std::env::remove_var("COLMENIS_ENV_COMPAT_PROBE");
    }

    #[test]
    fn current_name_of_maps_only_legacy_names() {
        assert_eq!(
            current_name_of(OsStr::new("BUZZ_A")),
            Some(os("COLMENIS_A"))
        );
        assert_eq!(current_name_of(OsStr::new("BUZZ_")), None);
        assert_eq!(current_name_of(OsStr::new("COLMENIS_A")), None);
    }

    #[test]
    fn legacy_command_names_map_to_the_current_ones() {
        for (legacy, current) in [
            ("buzz", "colmenis"),
            ("buzz-acp", "colmenis-acp"),
            ("buzz-agent", "colmenis-agent"),
            ("buzz-dev-mcp", "colmenis-dev-mcp"),
            ("colmenis-acp", "colmenis-acp"),
            ("rg", "rg"),
            ("buzz-pi-acp", "buzz-pi-acp"),
        ] {
            assert_eq!(current_command_name(legacy), current, "{legacy}");
        }
    }
}
