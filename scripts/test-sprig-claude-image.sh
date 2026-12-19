#!/usr/bin/env bash
# aiGentis addition (not part of upstream aigentis-global-services/cl-agents-core): runtime contract for the
# `sprig-claude` target of Dockerfile.sprig, the sprig image plus Claude Code
# (claude-agent-acp). It reuses the upstream sprig contract, then checks the
# Claude-specific parts. No step contacts a relay or a model provider.
#
# Usage: scripts/test-sprig-claude-image.sh [image]   (SKIP_BUILD=1 to reuse an image)
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
IMAGE="${1:-colmenis-sprig-claude:contract-test}"
if [[ "${SKIP_BUILD:-0}" != 1 ]]; then
    docker build --file "$ROOT/Dockerfile.sprig" --target sprig-claude --tag "$IMAGE" "$ROOT"
fi

ADAPTER_VERSION=$(sed -n 's/.*"@agentclientprotocol\/claude-agent-acp": "\([^"]*\)".*/\1/p' \
    "$ROOT/deploy/sprig-claude/package.json")
[[ "$ADAPTER_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    echo "deploy/sprig-claude/package.json must pin an exact adapter version" >&2
    exit 1
}

# 1. The variant is "colmenis-sprig plus your tools": the upstream runtime ABI holds.
(cd "$ROOT" && SKIP_BUILD=1 ./scripts/test-sprig-image.sh "$IMAGE")

# 2. Claude Code runs on Alpine/musl as the non-root user, with no credentials
#    baked in and with update, telemetry and other non-essential traffic off.
docker run --rm --network none --entrypoint /bin/bash \
    -e ADAPTER_VERSION="$ADAPTER_VERSION" "$IMAGE" -ceu '
  # No credentials or login state in the image (checked before any CLI run
  # can create state).
  for name in ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL CLAUDE_CODE_OAUTH_TOKEN \
              CLAUDE_CODE_USE_BEDROCK AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_BEARER_TOKEN_BEDROCK; do
    test -z "${!name:-}" || { echo "$name is set in the image" >&2; exit 1; }
  done
  test ! -e "$HOME/.claude"
  test ! -e "$HOME/.claude.json"

  test "$(id -un)" = agent
  test "$(id -u)" != 0
  node --version | grep -q "^v22\."
  if command -v npm >/dev/null; then echo "npm must not ship in the runtime image" >&2; exit 1; fi
  test "$(claude-agent-acp --version)" = "$ADAPTER_VERSION"

  # The musl native CLI starts (a glibc build would fail here on Alpine), and
  # the adapter resolves the same binary that CLAUDE_CODE_EXECUTABLE names.
  test "$CLAUDE_CODE_EXECUTABLE" = /usr/local/bin/claude
  cli_version=$(claude --version)
  echo "$cli_version" | grep -Eq "^[0-9]+\.[0-9]+\.[0-9]+ \(Claude Code\)$"
  test "$(claude-agent-acp --cli --version)" = "$cli_version"
  test "$(ls -d /opt/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk-*)" = \
       "$(dirname "$(readlink -f /usr/local/bin/claude)")"
  readlink -f /usr/local/bin/claude | grep -q -- "-musl/claude$"

  # Read-only install: the agent cannot replace its own toolchain.
  test ! -w /opt/claude-agent-acp
  test ! -w "$(readlink -f /usr/local/bin/claude)"

  # Server-pod defaults (operators may override through the pod env).
  test "$DISABLE_AUTOUPDATER" = 1
  test "$DISABLE_UPDATES" = 1
  test "$CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" = 1
  test "$DISABLE_TELEMETRY" = 1
  test "$DISABLE_ERROR_REPORTING" = 1
  test "$CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL" = 1
'

# 3. The adapter answers an ACP initialize request offline: node, the adapter
#    and its dependencies load without network or credentials.
response=$(docker run --rm --network none --entrypoint /bin/bash "$IMAGE" -ceu '
  printf "%s\n" "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{}}}" |
    timeout 30 claude-agent-acp 2>/dev/null | head -n 1
')
grep -q '"id":1' <<<"$response" && grep -q '"protocolVersion":1' <<<"$response" || {
    echo "unexpected ACP initialize response: $response" >&2
    exit 1
}

# 4. agent-launch carries an answer back while its input stays open and both ends are
#    pipes, as the harness runs it. Linux only: `std::io::copy` once held the answer back.
docker run --rm --network none --entrypoint /bin/bash \
  -e COLMENIS_BOUNDARY_DIR=/tmp -e COLMENIS_BOUNDARY_SERVICE=127.0.0.1:4870 \
  -e COLMENIS_BOUNDARY_LAUNCH=127.0.0.1:4871 "$IMAGE" -ceu '
  agent-worker &
  # A held pipe blocks `read` past its own timeout, so end the launch instead.
  coproc AGENT { timeout -k 5 30 agent-launch cat; }
  echo first >&"${AGENT[1]}"
  IFS= read -r -t 20 answer <&"${AGENT[0]}" && test "$answer" = first
  echo second >&"${AGENT[1]}"
  IFS= read -r -t 20 answer <&"${AGENT[0]}" && test "$answer" = second
' || {
    echo "agent-launch did not carry the answer back" >&2
    exit 1
}

# 5. A command of an agent with its own shell finds the knowledge service through the
#    worker's environment and prints what it answers. Node stands in for the harness.
docker run --rm --network none --entrypoint /bin/bash \
  -e COLMENIS_BOUNDARY_DIR=/tmp -e COLMENIS_BOUNDARY_SERVICE=127.0.0.1:4870 \
  -e COLMENIS_BOUNDARY_LAUNCH=127.0.0.1:4871 "$IMAGE" -ceu '
  node -e "
    require(\"http\").createServer((request, response) => {
      const found = request.url === \"/knowledge/hr/search\";
      response.writeHead(found ? 200 : 502, {\"content-type\": \"application/json\"});
      response.end(JSON.stringify({passages: [{source: \"a.pdf\", text: \"Twelve days.\"}]}));
    }).listen(\"/tmp/service.sock\")" &
  agent-worker &
  for _ in {1..50}; do [[ -S /tmp/service.sock ]] && break; sleep 0.1; done
  # agent-launch ends the command when its input ends, so hold it open.
  mkfifo /tmp/open && exec 3<>/tmp/open
  ask() { timeout -k 5 30 agent-launch bash -c "agent-knowledge search $1 days; echo exit \$?" <&3; }
  ask hr | grep -qx "| Twelve days."
  ask hr | grep -qx "exit 0"
  ask other | grep -qx "exit 1"
' || {
    echo "agent-knowledge did not print the passage" >&2
    exit 1
}

# 6. The MCP bridge an agent's harness starts in the worker relays a message to the
#    service and writes the answer as one line. Node stands in for the harness.
docker run --rm --network none --entrypoint /bin/bash \
  -e COLMENIS_BOUNDARY_DIR=/tmp -e COLMENIS_BOUNDARY_SERVICE=127.0.0.1:4870 \
  -e COLMENIS_BOUNDARY_LAUNCH=127.0.0.1:4871 "$IMAGE" -ceu '
  node -e "
    require(\"http\").createServer((request, response) => {
      const found = request.url === \"/mcp/odoo\";
      response.writeHead(found ? 200 : 404, {\"content-type\": \"application/json\"});
      response.end(JSON.stringify({messages: [{jsonrpc: \"2.0\", id: 1, result: {tools: []}}]}));
    }).listen(\"/tmp/service.sock\")" &
  agent-worker &
  for _ in {1..50}; do [[ -S /tmp/service.sock ]] && break; sleep 0.1; done
  echo "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}" > /tmp/list
  mkfifo /tmp/open && exec 3<>/tmp/open
  answer=$(timeout -k 5 30 agent-launch bash -c "agent-mcp odoo < /tmp/list" <&3)
  grep -qF "\"result\":{\"tools\":[]}" <<< "$answer"
  grep -qF "\"id\":1" <<< "$answer"
' || {
    echo "agent-mcp did not relay the message" >&2
    exit 1
}

echo "PASS: Sprig Claude image runtime contract ($IMAGE)"
