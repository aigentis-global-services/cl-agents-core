fn main() {
    colmenis_env_compat::promote_legacy_env_and_warn();
    if let Err(e) = colmenis_agent::run() {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}
