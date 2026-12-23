FROM node:24-bookworm-slim
ARG DEBIAN_MIRROR=deb.debian.org
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    sed -i "s/deb.debian.org/${DEBIAN_MIRROR}/g" /etc/apt/sources.list.d/debian.sources \
    && apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates chromium fonts-noto-cjk iptables util-linux \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund && npm cache clean --force
COPY server.mjs render.mjs start.sh ./
RUN sed -i 's/\r$//' start.sh
ENV HOME=/tmp
ENTRYPOINT ["/bin/sh", "/app/start.sh"]
