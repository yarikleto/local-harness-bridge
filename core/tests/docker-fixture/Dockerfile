# Credential-free native runner fixture. Build from the repository root:
# docker build -t hbridge-test-provider -f core/tests/docker-fixture/Dockerfile .
FROM python:3.12-slim-bookworm
RUN apt-get update \
 && apt-get install -y --no-install-recommends git procps \
 && rm -rf /var/lib/apt/lists/*
COPY core/tests/fixtures/fake-provider.py /usr/local/bin/claude
RUN chmod +x /usr/local/bin/claude \
 && ln -s /usr/local/bin/claude /usr/local/bin/codex \
 && mkdir -p /home/node
ENV HOME=/home/node
WORKDIR /home/node
