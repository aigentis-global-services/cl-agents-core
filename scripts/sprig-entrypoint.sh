#!/bin/bash
set -euo pipefail

# colmenis-acp owns ephemeral Git setup for both native and MCP shells.
# The harness must receive Kubernetes' termination signal directly.
exec colmenis-acp "$@"
