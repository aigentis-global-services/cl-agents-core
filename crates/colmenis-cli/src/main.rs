#[tokio::main]
async fn main() {
    std::process::exit(colmenis_cli::run_from_args(std::env::args()).await);
}
