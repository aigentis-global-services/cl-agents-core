fn main() -> anyhow::Result<()> {
    colmenis_env_compat::promote_legacy_env_and_warn();
    colmenis_acp::run()
}
