FROM node:24-bookworm-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202 AS console
WORKDIR /src/web
COPY web/package*.json ./
RUN npm ci --ignore-scripts
COPY web/ ./
RUN npm run build

FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build

RUN apt-get update && apt-get install -y --no-install-recommends lld musl-tools \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-unknown-linux-musl

WORKDIR /src
COPY rust/Cargo.toml rust/Cargo.lock ./rust/
RUN mkdir -p rust/src rust/examples \
    && printf 'fn main() {}\n' > rust/src/main.rs \
    && printf 'fn main() {}\n' > rust/examples/mikrotik_read.rs \
    && CC_x86_64_unknown_linux_musl=musl-gcc \
       CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld" \
       cargo build --manifest-path rust/Cargo.toml --release --locked \
       --bin sixtyops-manager --target x86_64-unknown-linux-musl \
    && rm -rf rust/src rust/examples \
       rust/target/x86_64-unknown-linux-musl/release/.fingerprint/sixtyops-manager-* \
       rust/target/x86_64-unknown-linux-musl/release/sixtyops-manager
COPY rust/build.rs ./rust/
COPY --from=console /src/web/build ./web/build
COPY rust/src ./rust/src
COPY rust/examples ./rust/examples
COPY rust/migrations ./rust/migrations
COPY static/favicon.svg ./static/
RUN CC_x86_64_unknown_linux_musl=musl-gcc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld" \
    cargo build --manifest-path rust/Cargo.toml --release --locked \
    --bin sixtyops-manager --target x86_64-unknown-linux-musl

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 manager \
    && useradd --system --uid 10001 --gid manager --home-dir /app --no-create-home manager \
    && install -d -o manager -g manager -m 0700 /app/data /app/keys

WORKDIR /app
COPY --from=build --chown=manager:manager \
    /src/rust/target/x86_64-unknown-linux-musl/release/sixtyops-manager \
    /usr/local/bin/sixtyops-manager

ENV MANAGER_HOST=127.0.0.1 \
    MANAGER_PORT=8000 \
    MANAGER_DB_PATH=/app/data/manager.db
EXPOSE 8000
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/sixtyops-manager"]
