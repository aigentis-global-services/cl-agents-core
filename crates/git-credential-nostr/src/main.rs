fn main() {
    colmenis_env_compat::promote_legacy_env_and_warn();
    std::process::exit(git_credential_nostr::run());
}
