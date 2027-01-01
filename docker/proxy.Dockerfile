# The provider proxy sidecar (docs/proxy-sidecar.md §5.3).
# Build from the repository root:  docker build -f docker/proxy.Dockerfile -t clanker-proxy .

# ─── Build: a static binary (Alpine's Rust targets musl and links statically) ───
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# Cache mounts keep downloaded crates and compiled dependencies between builds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p clanker-provider-proxy \
 && cp target/release/clanker-provider-proxy /clanker-provider-proxy

# ─── Run: nothing but the binary and the CA bundle rustls verifies against ───
FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /clanker-provider-proxy /clanker-provider-proxy
ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    CLANKER_PROXY_CONFIG=/trace/config.toml
# The CLI runs it as the host user (--user) so it can read a 0600 key file;
# this is only the fallback.
USER 65534:65534
EXPOSE 8080
ENTRYPOINT ["/clanker-provider-proxy"]
