# The web page
FROM --platform=$BUILDPLATFORM node:24-trixie-slim AS frontend
WORKDIR /src
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend ./
RUN npm run build

# The server. A failing test fails the build, so it never becomes a release.
FROM golang:1.27-trixie AS server
WORKDIR /src
COPY server/go.mod server/go.sum ./
RUN go mod download
COPY server ./
RUN go vet ./... && go test ./...
RUN go build -trimpath -ldflags="-s -w" -o /code-visualizer .

FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git tini \
 && rm -rf /var/lib/apt/lists/*
COPY --from=server /code-visualizer /usr/local/bin/
COPY --from=frontend /src/dist /app/static
# Go tidies up its memory harder when it gets close to the 4 GB that
# truenas.yaml allows.
ENV STATIC_DIR=/app/static PORT=33333 GOMEMLIMIT=3500MiB
# TrueNAS's own unprivileged "apps" user
USER 568:568
EXPOSE 33333
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["code-visualizer", "health"]
# tini cleans up after git, which leaves processes behind when it is cut short
ENTRYPOINT ["tini", "--", "code-visualizer"]
