# The clients of the cache, apart from Docker's, which is part of BuildKit's image
FROM node:24-slim
ARG SCCACHE_VERSION=0.12.0
RUN apt-get update -qq && apt-get install -qqy --no-install-recommends ca-certificates curl gcc libc6-dev zstd > /dev/null
RUN curl -fsSL "https://github.com/mozilla/sccache/releases/download/v$SCCACHE_VERSION/sccache-v$SCCACHE_VERSION-$(uname -m)-unknown-linux-musl.tar.gz" \
    | tar -xz -C /usr/local/bin --strip-components=1 --wildcards '*/sccache'
WORKDIR /clients
RUN npm install --silent --no-fund --no-audit @actions/cache@5
COPY *.json *.mjs ./
