# syntax=docker/dockerfile:1.7
# Static musl build -> distroless/static, non-root.
# Base images are pinned by multi-arch index digest (the tag is for readers); dependabot refreshes both.
FROM --platform=$BUILDPLATFORM rust:1.100-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS builder
ARG TARGETARCH
ARG VERSION=dev
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools gcc-aarch64-linux-gnu libc6-dev-arm64-cross gcc-x86-64-linux-gnu libc6-dev-amd64-cross \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# Map docker arch to Rust musl target and a cross linker (ring needs the cross libc headers).
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) T=x86_64-unknown-linux-musl; L=x86_64-linux-gnu-gcc ;; \
      arm64) T=aarch64-unknown-linux-musl; L=aarch64-linux-gnu-gcc ;; \
      *) echo "unsupported TARGETARCH=$TARGETARCH" >&2; exit 1 ;; \
    esac; \
    echo "$T" > /target.txt; \
    rustup target add "$T"; \
    export "CARGO_TARGET_$(echo "$T" | tr 'a-z-' 'A-Z_')_LINKER=$L"; \
    cargo build --release --locked -p openspans --target "$T"; \
    install -D "target/$T/release/openspans" /out/openspans

FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="openspans" \
      org.opencontainers.image.description="Stateless router for LLM/agent OpenTelemetry traces" \
      org.opencontainers.image.source="https://github.com/aperiodic-io/openspans" \
      org.opencontainers.image.url="https://github.com/aperiodic-io/openspans" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"
COPY --from=builder /out/openspans /usr/local/bin/openspans
USER nonroot:nonroot
EXPOSE 4318 4317 8888 9464
ENTRYPOINT ["/usr/local/bin/openspans"]
CMD ["run"]
