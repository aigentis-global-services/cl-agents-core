fn main() -> Result<(), Box<dyn std::error::Error>> {
    colmenis_env_compat::promote_legacy_env_and_warn();
    colmenis_dev_mcp::run()
}
