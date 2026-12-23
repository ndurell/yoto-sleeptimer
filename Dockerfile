# syntax=docker/dockerfile:1
# The builder runs on the machine's own
# CPU and cross-compiles for the image architecture with Debian's aarch64
# gcc, so CI's arm64 job never compiles Rust under QEMU and no third-party
# toolchain is downloaded. TLS roots are compiled in (webpki-roots), crypto
# is ring (plain C, cross-compiles with gcc), so the final image needs no
# CA bundle. Numeric uid 1234 does not need an /etc/passwd entry; compose
# replaces it with PUID:PGID.
#
# BuildKit cache mounts keep the cargo registry and the target dir between
# builds, so a code-only change recompiles this crate, not every
# dependency. They live in the builder's cache, never in the image.

FROM --platform=$BUILDPLATFORM rust:1.100.1-bookworm AS builder
ARG TARGETARCH
WORKDIR /src

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        gcc-aarch64-linux-gnu \
        libc6-dev-arm64-cross \
    && rm -rf /var/lib/apt/lists/*

RUN case "${TARGETARCH:-amd64}" in \
      arm64) rustup target add aarch64-unknown-linux-gnu ;; \
      amd64) rustup target add x86_64-unknown-linux-gnu ;; \
      *) echo "unsupported TARGETARCH=${TARGETARCH}" >&2; exit 1 ;; \
    esac

COPY Cargo.toml Cargo.lock ./
COPY src ./src

# The binary is copied out of the cached target dir in the same step,
# because a cache mount is not part of the layer.
RUN --mount=type=cache,id=yoto-rs-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=yoto-rs-target-${TARGETARCH},target=/src/target \
    mkdir -p /out \
    && case "${TARGETARCH:-amd64}" in \
      arm64) \
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
               CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
        && cargo build --locked --release --target aarch64-unknown-linux-gnu \
        && cp target/aarch64-unknown-linux-gnu/release/yoto-sleeptimer /out/yoto-sleeptimer \
        ;; \
      *) \
        cargo build --locked --release --target x86_64-unknown-linux-gnu \
        && cp target/x86_64-unknown-linux-gnu/release/yoto-sleeptimer /out/yoto-sleeptimer \
        ;; \
    esac

# bookworm-slim already has tzdata, so ACTIVE_HOURS and log times follow
# TZ like the Python watcher, and this stage needs no apt-get (nothing runs
# under QEMU when building for arm64).
FROM debian:bookworm-slim
COPY --from=builder /out/yoto-sleeptimer /usr/local/bin/yoto-sleeptimer
ENV DATA_DIR=/data
USER 1234:1234
VOLUME /data
ENTRYPOINT ["/usr/local/bin/yoto-sleeptimer"]
CMD ["run"]
