# Primer nodo de RSC Chain para un droplet Linux.
# La imagen compila en el servidor: en Windows el control de aplicaciones bloquea el build local.

FROM rust:1.95-bookworm AS build

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        clang \
        cmake \
        libclang-dev \
        pkg-config \
        protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo .cargo
COPY crates crates
COPY network network
COPY contracts contracts
COPY deploy/digitalocean/genesis.json deploy/public-rpc/var/genesis.json

RUN cargo build --locked --release \
    -p rsc-node \
    -p rsc-mobile-node \
    -p rsc-community-node \
    -p rsc-registry --features server

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        libbz2-1.0 \
        libgcc-s1 \
        liblz4-1 \
        libsnappy1v5 \
        libstdc++6 \
        libzstd1 \
        zlib1g \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/target/release/rsc-node /usr/local/bin/rsc-node
COPY --from=build /src/target/release/rsc-mobile-node /usr/local/bin/rsc-mobile-node
COPY --from=build /src/target/release/rsc-community-node /usr/local/bin/rsc-community-node
COPY --from=build /src/target/release/rsc-registry /usr/local/bin/rsc-registry
COPY --from=build /src/target/release/rsc-gateway /usr/local/bin/rsc-gateway
COPY deploy/digitalocean/genesis.json /opt/rsc/genesis.json
COPY deploy/digitalocean/entrypoint.sh /opt/rsc/entrypoint.sh

RUN chmod 755 /opt/rsc/entrypoint.sh && mkdir -p /data

ENV RSC_PUBLIC_HOST=rpc.reeskova-chain.xyz
EXPOSE 8544 9000
VOLUME ["/data"]
ENTRYPOINT ["/opt/rsc/entrypoint.sh"]
