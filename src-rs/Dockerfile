# syntax=docker/dockerfile:1
# The Rust port. Build context is this directory: docker build -t rule-engine-service-rs src-rs
# The compiler runs on the build machine and cross-compiles: an emulated arm64 build takes far longer.
FROM --platform=$BUILDPLATFORM rust:1.100.1-bookworm AS build
ARG TARGETARCH
RUN set -e; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu; gnu=x86-64-linux-gnu ;; \
      arm64) target=aarch64-unknown-linux-gnu; gnu=aarch64-linux-gnu ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends cmake "gcc-$gnu" "g++-$gnu" "libc6-dev-$TARGETARCH-cross"; \
    rustup target add "$target"; \
    echo "$target" > /target-triple
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    set -e; \
    target=$(cat /target-triple); \
    if [ "$TARGETARCH" = arm64 ]; then gnu=aarch64-linux-gnu; else gnu=x86_64-linux-gnu; fi; \
    env="$(echo "$target" | tr - _)"; \
    export "CC_$env=$gnu-gcc" "CXX_$env=$gnu-g++" "CARGO_TARGET_$(echo "$env" | tr a-z A-Z)_LINKER=$gnu-gcc"; \
    cargo build --release --locked --target "$target"; \
    cp "target/$target/release/rule-engine" /rule-engine

FROM gcr.io/distroless/cc-debian12:nonroot
ARG VERSION=0.0.0
ARG REVISION=unknown
LABEL org.opencontainers.image.title="rule-engine-service-rs" \
      org.opencontainers.image.source="https://github.com/bklooste/rule-engine-service" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="$VERSION" \
      org.opencontainers.image.revision="$REVISION"
WORKDIR /app
COPY --from=build /rule-engine /app/rule-engine
# The same user as the .NET image, so mounted files stay readable after a swap.
USER 1654
ENV ASPNETCORE_HTTP_PORTS=8080
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 CMD ["/app/rule-engine", "--healthcheck"]
ENTRYPOINT ["/app/rule-engine"]
