# syntax=docker/dockerfile:1

# The builder always runs on the machine's own CPU and cross-compiles for
# the image's architecture with Debian's gcc, so building for arm64 on an
# amd64 machine (as CI does) never compiles Rust under emulation.
FROM --platform=$BUILDPLATFORM rust:1.100.1-bookworm AS builder
ARG BUILDARCH
ARG TARGETARCH
WORKDIR /src

RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu; gcc=x86-64-linux-gnu ;; \
      arm64) target=aarch64-unknown-linux-gnu; gcc=aarch64-linux-gnu ;; \
      *) echo "unsupported architecture: $TARGETARCH (need amd64 or arm64)" >&2; exit 1 ;; \
    esac; \
    echo "$target" > /target; \
    if [ "$BUILDARCH" != "$TARGETARCH" ]; then \
      apt-get update; \
      apt-get install -y --no-install-recommends "gcc-$gcc" "libc6-dev-$TARGETARCH-cross"; \
      rm -rf /var/lib/apt/lists/*; \
      rustup target add "$target"; \
    fi

# Only used for the architecture that is not the builder's own.
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc

COPY Cargo.toml Cargo.lock ./
COPY src ./src

# Cache mounts keep downloaded crates and compiled dependencies between
# builds, so an update recompiles only this program. They live in the
# builder's cache, never in the image, so the binary is copied out in the
# same step. `touch` makes cargo rebuild it whatever the files' dates say.
RUN --mount=type=cache,id=yoto-sleeptimer-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=yoto-sleeptimer-target-$TARGETARCH,target=/src/target,sharing=locked \
    set -eu; \
    target="$(cat /target)"; \
    find src -name '*.rs' -exec touch {} +; \
    cargo build --locked --release --target "$target"; \
    cp "target/$target/release/yoto-sleeptimer" /yoto-sleeptimer

# Nothing is run in this stage, so it needs no emulation either. The base
# image has the time zone database that TZ needs, and the TLS root
# certificates are compiled into the program.
FROM debian:bookworm-slim
COPY --from=builder --chmod=755 /yoto-sleeptimer /usr/local/bin/yoto-sleeptimer
ENV DATA_DIR=/data \
    LOGIN_BIND=0.0.0.0

# No secrets in the image: the client ID comes from the environment and the
# refresh token lives in the /data volume. It runs as any user; compose sets
# PUID:PGID.
VOLUME /data
ENTRYPOINT ["/usr/local/bin/yoto-sleeptimer"]
CMD ["run"]
