# Base image for sandboxed runs. Build it with `hbridge docker build`, which also matches AGENT_UID to you on Linux.
# Project toolchains go in an image built FROM this one, selected per profile.
FROM node:24-bookworm-slim

# Pinned to the provider versions covered by the captured protocol fixtures.
ARG CLAUDE_CODE_VERSION=2.1.296
ARG CODEX_VERSION=0.162.0

# nftables applies the network restrictions; see firewall.sh.
RUN apt-get update \
 && apt-get install -y --no-install-recommends nftables git ca-certificates curl ripgrep jq procps python3 openssh-client \
 && rm -rf /var/lib/apt/lists/*

RUN npm install -g @anthropic-ai/claude-code@${CLAUDE_CODE_VERSION} @openai/codex@${CODEX_VERSION} \
 && npm cache clean --force

# Bind-mounted repos are owned by the host uid; without this git refuses them as "dubious ownership".
RUN git config --system safe.directory '*'

# Bind mounts keep host ownership on Linux, so the agent user takes the ID of whoever runs hbridge.
ARG AGENT_UID=1000
ARG AGENT_GID=1000
RUN groupmod --non-unique --gid ${AGENT_GID} node \
 && usermod --non-unique --uid ${AGENT_UID} --gid ${AGENT_GID} node \
 && chown -R ${AGENT_UID}:${AGENT_GID} /home/node

# Claude refuses bypassPermissions as root, so agents run as the image's unprivileged user.
USER node
ENV HOME=/home/node \
    CLAUDE_CONFIG_DIR=/home/node/.claude \
    CODEX_HOME=/home/node/.codex \
    DISABLE_AUTOUPDATER=1
# Created here so fresh named volumes mounted on them inherit node ownership.
RUN mkdir -p /home/node/.claude /home/node/.codex
WORKDIR /home/node
LABEL hbridge.image="1"
