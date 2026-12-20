fn main() {
    colmenis_env_compat::promote_legacy_env_and_warn();
    if let Err(e) = dispatch() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn dispatch() -> Result<(), String> {
    let argv0 = std::env::args().next().unwrap_or_default();
    let cmd = std::path::Path::new(&argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match colmenis_env_compat::current_command_name(&cmd) {
        "colmenis-acp" | "git-credential-nostr" | "git-sign-nostr" => {
            colmenis_acp::run().map_err(|e| e.to_string())
        }
        "colmenis-agent" => colmenis_agent::run().map_err(|e| e.to_string()),
        "sprig" => match std::env::args().nth(1).as_deref() {
            Some("-V") | Some("--version") => {
                println!("sprig {}", env!("CARGO_PKG_VERSION"));
                Ok(())
            }
            Some("-h") | Some("--help") | None => {
                print_usage();
                if std::env::args().len() <= 1 {
                    Err("error: invoke Sprig via a personality symlink".into())
                } else {
                    Ok(())
                }
            }
            Some(other) => {
                print_usage();
                Err(format!(
                    "error: unknown Sprig option or personality: {other}"
                ))
            }
        },
        // Colmenis: an agent in a container without its credentials.
        #[cfg(unix)]
        "agent-worker" => agent_boundary::worker::run().map_err(|e| e.to_string()),
        #[cfg(unix)]
        "agent-launch" => agent_boundary::launch::run().map_err(|e| e.to_string()),
        #[cfg(unix)]
        "agent-knowledge" => std::process::exit(agent_boundary::search::run()),
        #[cfg(unix)]
        "agent-mcp" => std::process::exit(agent_boundary::bridge::run()),
        // colmenis-dev-mcp handles its utility multicall names: rg, tree, colmenis.
        _ => colmenis_dev_mcp::run().map_err(|e| e.to_string()),
    }
}

fn print_usage() {
    println!(
        "Sprig — all-in-one Colmenis ACP harness, agent, and developer MCP\n\n\
Sprig is a multicall binary. Invoke it through one of the personality names:\n\n\
  colmenis-acp       ACP harness\n  colmenis-agent     ACP-compliant agent\n  colmenis-dev-mcp   Developer MCP server\n\n\
Helper names are also supported: rg, tree, colmenis, git-credential-nostr, git-sign-nostr.\n\
The names buzz-acp, buzz-agent, buzz-dev-mcp and buzz still work as aliases.\n\n\
Installers can create links with:\n  ln -s sprig colmenis-acp\n  ln -s sprig colmenis-agent\n  ln -s sprig colmenis-dev-mcp"
    );
}
