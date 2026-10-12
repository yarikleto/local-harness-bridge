# Minimal CI base: no provider installation or subscription credentials required.
FROM node:24-bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends git \
 && rm -rf /var/lib/apt/lists/* \
 && git config --system safe.directory '*'
USER node
ENV HOME=/home/node
WORKDIR /home/node
