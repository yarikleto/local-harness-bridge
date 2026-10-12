# Reuse a locally built image. No registry pulls or provider invocations.
ARG BASE_IMAGE=llmb-agent:latest
FROM ${BASE_IMAGE}
USER root
RUN printf '#!/bin/sh\nexec /bin/sh "$@"\n' > /usr/local/bin/claude && chmod +x /usr/local/bin/claude
