# Releasing Colmenis

This repository publishes container images. The desktop and mobile clients are
released from their own repositories
([cl-agents-desktop](https://github.com/aigentis-global-services/cl-agents-desktop),
[cl-agents-mobile](https://github.com/aigentis-global-services/cl-agents-mobile)).

## Images

`.github/workflows/colmenis-images.yml` builds and pushes every image on each
push to `main` (and on a manual `workflow_dispatch` from `main`):

| Image | Dockerfile and target | ECR repository | Tag |
|---|---|---|---|
| Relay | `Dockerfile`, target `runtime` | `dev-ecr-relay` | `<sha7>` |
| Push gateway | `Dockerfile.push-gateway` | `dev-ecr-push-gateway` | `<sha7>` |
| Sprig (agent pods) | `Dockerfile.sprig`, final stage | `dev-ecr-sprig` | `<sha7>` |
| Sprig with Claude Code | `Dockerfile.sprig`, target `sprig-claude` | `dev-ecr-sprig` | `<sha7>-claude` |

`<sha7>` is the 7-character commit SHA. The repositories are immutable: there
is no `latest` tag, and a re-run for a commit that is already published fails
at the push. Pull requests that touch the sprig image build the
`sprig-claude` target and run `scripts/test-sprig-claude-image.sh` without
pushing.

The workflow signs in to AWS with GitHub OIDC through the role in the
repository variable `AWS_ECR_PUSH_ROLE_ARN`; no static keys are stored.

## Deploying

Deployments are GitOps-driven from
[cl-agents-gitops](https://github.com/aigentis-global-services/cl-agents-gitops):
bump the image tag of the workload in `envs/<env>/workloads/` and let Argo CD
sync it. The relay image tag lives in `envs/<env>/workloads/relay/kustomization.yaml`;
the agent images used by the runtime are `AGENT_IMAGE_*` values in
`envs/<env>/workloads/agent-runtime/kustomization.yaml`.

## Versions

Crate versions in `Cargo.toml` are not release markers; an image is identified
by its commit. Record user-visible changes in [CHANGELOG.md](CHANGELOG.md).
