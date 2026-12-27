FROM node:20-alpine AS builder
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci
COPY tsconfig.json ./
COPY src ./src
RUN npm run build

FROM node:20-bookworm-slim AS runtime
ARG APP_UID=100
ARG APP_GID=101
RUN apt-get update \
 && apt-get install -y --no-install-recommends tini bash postgresql-client unzip osmium-tool ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd -g ${APP_GID} app \
 && useradd -u ${APP_UID} -g app -M -s /usr/sbin/nologin app
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev
COPY --from=builder /app/dist ./dist
COPY healthcheck.js ./
RUN chmod +x healthcheck.js && mkdir -p /state /map-data && chown -R app:app /state /map-data
USER app
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["node", "dist/main.js"]