# syntax=docker/dockerfile:1.7

# The rust tag must match RUST_TOOLCHAIN in .github/workflows/ci.yml;
# tests/policy enforces it. Bump both, plus the digest, in one change.
# The build stage runs on the build host and cross-compiles for each target
# platform, so arm64 images do not compile Rust under QEMU.
FROM --platform=$BUILDPLATFORM rust:1.98.1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS build

ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-gnu > /rust-target; gcc_pkg=gcc-x86-64-linux-gnu; libc_pkg=libc6-dev-amd64-cross ;; \
      arm64) echo aarch64-unknown-linux-gnu > /rust-target; gcc_pkg=gcc-aarch64-linux-gnu; libc_pkg=libc6-dev-arm64-cross ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac && \
    if [ "$(dpkg --print-architecture)" != "$TARGETARCH" ]; then \
      apt-get update && apt-get install --no-install-recommends -y "$gcc_pkg" "$libc_pkg" && \
      rm -rf /var/lib/apt/lists/*; \
    fi && \
    rustup target add "$(cat /rust-target)"

ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY version.txt ./
COPY crates ./crates

ARG VERSION=""
ARG BUILD_DATE=""
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=impartus-target-${TARGETARCH} \
    IMPARTUS_BUILD_VERSION="$VERSION" IMPARTUS_BUILD_DATE="${BUILD_DATE:-unknown}" \
    cargo build --release --locked -p impartus-cli --features server --target "$(cat /rust-target)" && \
    install -D -m 0755 "target/$(cat /rust-target)/release/impartus" /out/impartus

# Dated tag plus digest so Dependabot sees each Debian point refresh as a new
# version. A rolling bookworm-slim tag let one closed digest PR suppress every
# later update (#304).
FROM debian:bookworm-20261123-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

ARG VERSION=""
ARG BUILD_DATE=""
ARG COMMIT=unknown

LABEL org.opencontainers.image.title="impartus-cli"
LABEL org.opencontainers.image.description="Rust CLI and loopback HTTP API for downloading Impartus lecture recordings."
LABEL org.opencontainers.image.url="https://github.com/rabesss/impartus-cli"
LABEL org.opencontainers.image.source="https://github.com/rabesss/impartus-cli"
LABEL org.opencontainers.image.licenses="MIT"
LABEL org.opencontainers.image.version="${VERSION}"
LABEL org.opencontainers.image.created="${BUILD_DATE}"
LABEL org.opencontainers.image.revision="${COMMIT}"

# Upgrade every base package, not a hand-picked list: the publish scan fails
# on any fixable advisory, including ones in packages nobody listed.
RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get upgrade -y --no-install-recommends && \
    DEBIAN_FRONTEND=noninteractive apt-get install --no-install-recommends -y \
      ca-certificates ffmpeg tzdata && \
    rm -rf /var/lib/apt/lists/*

RUN useradd --create-home --shell /usr/sbin/nologin impartus && \
    install -d -o impartus -g impartus -m 0750 \
      /work /work/temp /work/downloads

WORKDIR /work

COPY --from=build /out/impartus /usr/local/bin/impartus

USER impartus

ENTRYPOINT ["impartus"]
CMD ["--help"]
