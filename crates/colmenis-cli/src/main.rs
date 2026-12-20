#[tokio::main]
async fn main() {
    colmenis_env_compat::promote_legacy_env_and_warn();
    std::process::exit(colmenis_cli::run_from_args(std::env::args()).await);
}
