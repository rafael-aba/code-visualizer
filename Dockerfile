# The web page
FROM --platform=$BUILDPLATFORM node:24-trixie-slim AS frontend
WORKDIR /src
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend ./
RUN npm run build

# The server. A failing test fails the build, so it never becomes a release.
FROM rust:1-trixie AS backend
WORKDIR /src
COPY backend ./
RUN cargo test --release --locked
RUN cargo build --release --locked

FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git tini \
 && rm -rf /var/lib/apt/lists/*
COPY --from=backend /src/target/release/code-visualizer /usr/local/bin/
COPY --from=frontend /src/dist /app/static
ENV STATIC_DIR=/app/static PORT=33333
# TrueNAS's own unprivileged "apps" user
USER 568:568
EXPOSE 33333
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["code-visualizer", "health"]
# tini cleans up after git, which leaves processes behind when it is cut short
ENTRYPOINT ["tini", "--", "code-visualizer"]
