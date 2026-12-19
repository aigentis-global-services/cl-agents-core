//! `agent-mcp <name>`: an MCP server on standard input and output, in the
//! agent's container, for one of the gateway's MCP servers the agent was
//! given. It holds no credential: it sends each message to the harness's
//! service, which decides what passes and adds the agent's key.

use std::time::Duration;

use reqwest::header::{HeaderValue, CONTENT_TYPE};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::mcp::{error, Answer};
use crate::{required, SERVICE_ADDRESS_ENV};

const USAGE: &str = "usage: agent-mcp <name>

An MCP server on standard input and output for one of this agent's MCP servers.
The agent's harness starts it; it is not a command for the model.";
/// Longer than the service waits for the gateway.
const TIMEOUT: Duration = Duration::from_secs(75);
const SESSION_HEADER: &str = "mcp-session-id";
/// JSON-RPC, implementation-defined: the call did not get through.
const NOT_DELIVERED: i64 = -32000;

/// Run the command; returns its exit status.
pub fn run() -> i32 {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let name = match args.as_slice() {
        [name] if !name.starts_with('-') => name,
        [flag] if matches!(flag.as_str(), "-h" | "--help") => {
            println!("{USAGE}");
            return 0;
        }
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let result = required(SERVICE_ADDRESS_ENV).and_then(|address| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(relay(
                &address,
                name,
                tokio::io::stdin(),
                tokio::io::stdout(),
            ))
    });
    match result {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("agent-mcp: {why}");
            1
        }
    }
}

/// Pass every line of `input` to the service and write what it answers to
/// `output`, one message per line, until `input` ends.
pub(crate) async fn relay(
    address: &str,
    name: &str,
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let mut url = url::Url::parse(&format!("http://{address}"))
        .map_err(|_| std::io::Error::other(format!("{SERVICE_ADDRESS_ENV} is not an address")))?;
    if let Ok(mut path) = url.path_segments_mut() {
        path.extend(["mcp", name]);
    }
    let client = reqwest::Client::builder()
        // The service is on loopback, whatever proxy the container uses.
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .map_err(std::io::Error::other)?;
    let mut session = None;
    let mut lines = BufReader::new(input).lines();
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        for message in exchange(&client, url.clone(), &mut session, line).await {
            output.write_all(message.to_string().as_bytes()).await?;
            output.write_all(b"\n").await?;
        }
        output.flush().await?;
    }
    Ok(())
}

/// The messages answering `line`; a failure is an error for its request.
async fn exchange(
    client: &reqwest::Client,
    url: url::Url,
    session: &mut Option<HeaderValue>,
    line: &str,
) -> Vec<Value> {
    let id = serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|message| message.get("id").cloned())
        .filter(|id| !id.is_null());
    let failure = |why: &str| -> Vec<Value> {
        id.clone()
            .map(|id| error(id, NOT_DELIVERED, why))
            .into_iter()
            .collect()
    };
    let mut request = client
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .body(line.to_owned());
    if let Some(session) = session.as_ref() {
        request = request.header(SESSION_HEADER, session);
    }
    let Ok(answer) = request.send().await else {
        return failure("the agent's MCP service did not answer");
    };
    if let Some(value) = answer.headers().get(SESSION_HEADER) {
        *session = Some(value.clone());
    }
    let status = answer.status();
    if !status.is_success() {
        let why = answer.text().await.unwrap_or_default();
        let why = if why.is_empty() {
            format!("the agent's MCP service refused it with status {status}")
        } else {
            why
        };
        return failure(&why);
    }
    match answer.json::<Answer>().await {
        Ok(answer) => answer.messages,
        Err(_) => failure("the agent's MCP service gave an unreadable answer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tests::service;
    use serde_json::json;

    async fn talk(address: &str, name: &str, input: &str) -> Vec<Value> {
        let mut output = Vec::new();
        relay(address, name, input.as_bytes(), &mut output)
            .await
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn each_line_gets_its_answers_and_the_session_is_kept() {
        let (service, seen) = service(
            200,
            "text/event-stream",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n",
        )
        .await;
        let address = service.trim_start_matches("http://");
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n\n\
                     {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n";
        let answers = talk(address, "odoo", input).await;
        assert_eq!(
            answers,
            vec![json!({"jsonrpc":"2.0","id":1,"result":{}}); 2]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(!seen[0].1.contains_key(SESSION_HEADER));
        assert_eq!(seen[1].1[SESSION_HEADER], "s-1");
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_for_the_request() {
        let (service, _) = service(202, "application/json", "").await;
        let address = service.trim_start_matches("http://");
        let answers = talk(
            address,
            "finance",
            "{\"jsonrpc\":\"2.0\",\"id\":\"a\",\"method\":\"tools/list\"}\n\
             {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        )
        .await;
        assert_eq!(answers.len(), 1, "{answers:?}");
        assert_eq!(answers[0]["id"], "a");
        assert_eq!(
            answers[0]["error"]["message"],
            "this agent has no MCP server with that name"
        );
    }

    #[tokio::test]
    async fn a_service_that_is_not_there_is_an_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        let answers = talk(&address, "odoo", "{\"id\":3,\"method\":\"ping\"}\n").await;
        assert_eq!(answers[0]["id"], 3);
        assert_eq!(answers[0]["error"]["code"], NOT_DELIVERED);
    }
}
