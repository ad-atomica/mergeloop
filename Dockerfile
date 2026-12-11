# Three images from one file:
#   --target orchestrator  the queue, the dashboard, and the GitHub App key. Starts jobs with Docker.
#   --target job           runs one rebase job: untrusted repo code and an agent. No GitHub write access.
#   --target kelos-job     the job image as a Kelos Task, started with the job's link.

FROM node:24-bookworm-slim AS ui
WORKDIR /src/ui
RUN corepack enable
COPY ui/package.json ui/pnpm-lock.yaml ui/pnpm-workspace.yaml ./
RUN pnpm install --frozen-lockfile
COPY ui/ ./
RUN pnpm build

# cargo-chef splits the dependencies into their own layer, so a source change only recompiles
# the workspace's crates.
FROM rust:1-slim-bookworm AS chef
RUN cargo install cargo-chef@0.1.78 --locked
WORKDIR /src

FROM chef AS plan
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY rust-toolchain.toml ./
COPY --from=plan /src/recipe.json recipe.json
RUN cargo chef cook --release --locked -p mergepatrol --recipe-path recipe.json
COPY . .
COPY --from=ui /src/ui/dist ui/dist
# The binary moves out and target goes in the same step: the registry cache keeps every layer,
# and this one changes every deploy, so only the binary is worth exporting.
RUN cargo build --release --locked -p mergepatrol \
    && mv target/release/mergepatrol /usr/local/bin/mergepatrol && rm -rf target

FROM debian:bookworm-slim AS orchestrator
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=docker:cli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=build /usr/local/bin/mergepatrol /usr/local/bin/mergepatrol
ENV MERGEPATROL_DATA_DIR=/data MERGEPATROL_BIND=0.0.0.0:8080
VOLUME /data
EXPOSE 8080
# Root, to use the host's Docker socket: the orchestrator is trusted, the jobs are not.
ENTRYPOINT ["mergepatrol"]

FROM node:24-bookworm-slim AS toolchains
# What both job images share: git, and common toolchains for verify commands and generators. Each
# adds the CLIs on top, so a new CLI release reuses these layers.
RUN apt-get update && apt-get install -y --no-install-recommends \
        git ca-certificates build-essential pkg-config python3 python3-pip python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && corepack enable
COPY --from=golang:1-bookworm /usr/local/go /usr/local/go
COPY --from=rust:1-slim-bookworm /usr/local/rustup /usr/local/rustup
COPY --from=rust:1-slim-bookworm /usr/local/cargo /usr/local/cargo
COPY --from=ghcr.io/astral-sh/uv:latest /uv /uvx /usr/local/bin/
COPY --from=oven/bun:1-debian /usr/local/bin/bun /usr/local/bin/bun
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/home/node/.cargo \
    PATH=/usr/local/cargo/bin:/usr/local/go/bin:/home/node/go/bin:$PATH

FROM toolchains AS job
# The default job image: the toolchains, and the Claude and Codex CLIs.
# Deploys pass the versions npm calls latest, so a cached layer never holds an old CLI.
ARG CLAUDE_CODE_VERSION=latest CODEX_VERSION=latest
RUN npm install -g @anthropic-ai/claude-code@${CLAUDE_CODE_VERSION} @openai/codex@${CODEX_VERSION}
COPY --from=build /usr/local/bin/mergepatrol /usr/local/bin/mergepatrol
RUN mkdir /out && chown node /out
USER node
WORKDIR /home/node
ENTRYPOINT ["mergepatrol"]

FROM toolchains AS kelos-job
# The job image as a Kelos Task: `/kelos_entrypoint.sh <job link>`, as UID 61100, which Kelos's
# images use and its git-clone and plugin init containers run as. Codex is pinned to the version
# Kelos 0.65.0's own Codex image runs. Kelos puts no tini in front of a custom image's
# entrypoint, so the entrypoint starts the job under its own.
RUN apt-get update && apt-get install -y --no-install-recommends tini \
    && rm -rf /var/lib/apt/lists/*
ARG CLAUDE_CODE_VERSION=latest KELOS_CODEX_VERSION=0.171.0
RUN npm install -g @anthropic-ai/claude-code@${CLAUDE_CODE_VERSION} @openai/codex@${KELOS_CODEX_VERSION} \
    && npm cache clean --force \
    && test "$(codex --version)" = "codex-cli ${KELOS_CODEX_VERSION}"
COPY --from=build /usr/local/bin/mergepatrol /usr/local/bin/mergepatrol
RUN useradd -u 61100 -m -s /bin/bash agent \
    && mkdir -p /home/agent/.codex /home/agent/.cargo /home/agent/go \
    && chown -R agent:agent /home/agent
COPY --chmod=755 deploy/kelos/kelos_entrypoint.sh /kelos_entrypoint.sh
ENV CARGO_HOME=/home/agent/.cargo GOPATH=/home/agent/go \
    PATH=/usr/local/cargo/bin:/usr/local/go/bin:/home/agent/go/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
USER 61100
WORKDIR /home/agent
ENTRYPOINT ["/kelos_entrypoint.sh"]
