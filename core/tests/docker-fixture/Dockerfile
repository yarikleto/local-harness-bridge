# Credential-free native runner fixture. Build from the repository root:
# docker build -t hbridge-test-provider --build-arg AGENT_UID="$(id -u)" -f core/tests/docker-fixture/Dockerfile .
# The agent takes your user ID so that it can write to workspaces you own on Linux.
FROM python:3.12-slim-bookworm
RUN apt-get update \
 && apt-get install -y --no-install-recommends git procps nftables curl \
 && rm -rf /var/lib/apt/lists/*
COPY core/tests/fixtures/fake-provider.py /usr/local/bin/claude
RUN chmod +x /usr/local/bin/claude \
 && ln -s /usr/local/bin/claude /usr/local/bin/codex \
 && git config --system safe.directory '*'
# Matches the real agent image: an unprivileged user that owns its home.
ARG AGENT_UID=1000
RUN useradd --create-home --home-dir /home/node --uid ${AGENT_UID} node
USER node
ENV HOME=/home/node
WORKDIR /home/node
