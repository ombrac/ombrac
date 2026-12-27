FROM rust:slim AS toolchain

RUN apt update && \
    apt install -y \
      musl-tools \
      cmake \
      clang \
      gcc-x86-64-linux-gnu \
      gcc-aarch64-linux-gnu && \
    rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl && \
    cargo install cargo-chef --version 0.1.79 --locked

ARG TARGETARCH

# Makes the target the default of every cargo command below
RUN case ${TARGETARCH} in \
      "amd64") RUST_TARGET="x86_64-unknown-linux-musl" ;; \
      "arm64") RUST_TARGET="aarch64-unknown-linux-musl" ;; \
      *) echo "Unsupported TARGETARCH: ${TARGETARCH}"; exit 1 ;; \
    esac && \
    echo "Building for RUST_TARGET: ${RUST_TARGET}" && \
    printf '[build]\ntarget = "%s"\n' "${RUST_TARGET}" > "${CARGO_HOME}/config.toml"

WORKDIR /usr/src/ombrac


# Describes the dependencies. The result stays the same when only the source changes
FROM toolchain AS planner
COPY . .
RUN cargo chef prepare --recipe-path /recipe.json


FROM toolchain AS builder

# The dependencies have a layer of their own, which is reused until they change
COPY --from=planner /recipe.json /recipe.json
RUN cargo chef cook --release --features binary --bin ombrac-server --bin ombrac-client --recipe-path /recipe.json

COPY . .

RUN cargo build --release --features binary --bin ombrac-server --bin ombrac-client && \
    mkdir binaries && \
    mv target/*/release/ombrac-server target/*/release/ombrac-client binaries/ && \
    rm -rf target


FROM alpine:latest AS ombrac-server
ARG TARGETARCH
COPY --from=builder /usr/src/ombrac/binaries/ombrac-server /usr/local/bin/
RUN chmod +x /usr/local/bin/ombrac-server
ENTRYPOINT ["/usr/local/bin/ombrac-server"]


FROM alpine:latest AS ombrac-client
ARG TARGETARCH
COPY --from=builder /usr/src/ombrac/binaries/ombrac-client /usr/local/bin/
RUN chmod +x /usr/local/bin/ombrac-client
ENTRYPOINT ["/usr/local/bin/ombrac-client"]
