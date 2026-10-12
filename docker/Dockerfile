# Base image for sandboxed llmb runs. Build: docker build -t llmb-agent docker/
# Project toolchains go in an image built FROM this one, selected per profile.
FROM node:24-bookworm-slim

# Pinned to the host CLI versions the adapters and fixtures were verified against.
ARG CLAUDE_CODE_VERSION=2.1.296
ARG CODEX_VERSION=0.162.0

RUN apt-get update \
 && apt-get install -y --no-install-recommends git ca-certificates curl ripgrep jq procps python3 openssh-client \
 && rm -rf /var/lib/apt/lists/*

RUN npm install -g @anthropic-ai/claude-code@${CLAUDE_CODE_VERSION} @openai/codex@${CODEX_VERSION} \
 && npm cache clean --force

# Bind-mounted repos are owned by the host uid; without this git refuses them as "dubious ownership".
RUN git config --system safe.directory '*'

# Claude refuses bypassPermissions as root, so agents run as the image's unprivileged user.
USER node
ENV HOME=/home/node \
    CLAUDE_CONFIG_DIR=/home/node/.claude \
    CODEX_HOME=/home/node/.codex \
    DISABLE_AUTOUPDATER=1
# Created here so fresh named volumes mounted on them inherit node ownership.
RUN mkdir -p /home/node/.claude /home/node/.codex
WORKDIR /home/node
LABEL llmb.image="1"
