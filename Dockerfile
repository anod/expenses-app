# =============================================================================
# Production image: Rust API (api/ + core/) + built Angular SPA (web/) in one
# container. CI publishes it as ghcr.io/anod/expenses-app. Node is used only to
# build the SPA; the runtime has no Node.
# =============================================================================
ARG NODE_IMAGE=node:22-bookworm-slim
ARG RUST_IMAGE=rust:1-bookworm

FROM ${NODE_IMAGE} AS web
WORKDIR /app
COPY package.json package-lock.json ./
COPY shared/package.json shared/
COPY web/package.json web/
RUN npm ci --include=dev --no-audit --no-fund
COPY tsconfig.base.json ./
COPY shared shared
COPY web web
RUN npm run build --workspace=shared \
 && npm run build --workspace=web

FROM ${RUST_IMAGE} AS api
WORKDIR /app
ARG CARGO_BUILD_JOBS=1
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
COPY Cargo.toml Cargo.lock ./
COPY api api
COPY core core
COPY migrations migrations
RUN cargo build --release --locked -p expenses-api

FROM debian:bookworm-slim AS runtime
LABEL org.opencontainers.image.title="expenses-app" \
      org.opencontainers.image.description="Personal cash-flow forecasting app (Angular SPA + Rust API + OneDrive Excel via Microsoft Graph)." \
      org.opencontainers.image.source="https://github.com/anod/expenses-app" \
      org.opencontainers.image.url="https://github.com/anod/expenses-app" \
      org.opencontainers.image.documentation="https://github.com/anod/expenses-app/blob/main/docs/deploy.md" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.vendor="anod"
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tzdata \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 1000 expenses \
 && useradd --uid 1000 --gid expenses --no-create-home --shell /usr/sbin/nologin expenses \
 && mkdir -p /data/dumps /data/backups /app \
 && chown -R expenses:expenses /data /app
WORKDIR /app
COPY --from=api /app/target/release/expenses-api /usr/local/bin/expenses-api
COPY LICENSE core/LICENSE-V8 /usr/share/doc/expenses-api/
COPY --from=web --chown=expenses:expenses /app/web/dist/web/browser /app/web
ENV NODE_ENV=production \
    PORT=4000 \
    SERVE_SPA=true \
    SPA_DIR=/app/web \
    DB_PATH=/data/expenses.db \
    DUMPS_DIR=/data/dumps
USER expenses
EXPOSE 4000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/expenses-api", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/expenses-api"]
CMD ["serve"]
