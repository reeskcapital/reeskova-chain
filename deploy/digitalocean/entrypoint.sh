#!/bin/sh
# Primer nodo. Los datos quedan en /data para poder sacarlos del droplet.
set -eu

HOST="${RSC_PUBLIC_HOST:-rpc.reeskova-chain.xyz}"
PUBLIC="https://${HOST}"

if [ -z "${RSC_PUBLIC_IP:-}" ]; then
    RSC_PUBLIC_IP="$(curl -4 -fsS --max-time 8 https://ifconfig.me || true)"
fi
case "${RSC_PUBLIC_IP}" in
    *.*.*) ;;
    *)
        echo "falta la IPv4 pública (RSC_PUBLIC_IP)" >&2
        exit 1
        ;;
esac
export RSC_PUBLIC_IP
export RSC_PUBLIC_HOST="$HOST"
export RSC_NETWORK_ID=rsc-public
export RSC_CHAIN_ID=3
export RSC_REGISTRY_URL=http://127.0.0.1:8550
export RSC_REGISTRY_BIND=127.0.0.1:8550
export RSC_REGISTRY_DB=/data/registry.sqlite
export RSC_REGISTRY_RPC_HOSTS="$HOST"
export RSC_RPC_PUBLIC_URL="${PUBLIC}/rpc"
export RSC_GATEWAY_BIND=0.0.0.0:8544
export RSC_GATEWAY_RPC_BACKEND=http://127.0.0.1:8545
export RSC_GATEWAY_MOBILE_BACKEND=http://127.0.0.1:8546
export RSC_GATEWAY_COMMUNITY_BACKEND=http://127.0.0.1:8547
# Caddy corre en otro contenedor de la red de Docker: su X-Forwarded-For es el cliente real.
export RSC_GATEWAY_TRUST_PRIVATE_PROXY=1
export RSC_GATEWAY_SECRETS_NEED_TLS=1
export RSC_BLOCK_PRODUCER=1

mkdir -p /data/chain /data/logs
if [ ! -f /data/registry.token ]; then
    umask 077
    head -c 32 /dev/urandom | base64 > /data/registry.token
    umask 022
fi
TOKEN="$(tr -d '\r\n' < /data/registry.token)"

RSC_REGISTRY_ADMIN_TOKEN="$TOKEN" rsc-registry >> /data/logs/registry.log 2>&1 &
pid_registry=$!

ready=0
i=0
while [ "$i" -lt 25 ]; do
    if curl -fsS --max-time 1 http://127.0.0.1:8550/health >/dev/null 2>&1; then
        ready=1
        break
    fi
    i=$((i + 1))
    sleep 1
done
if [ "$ready" -ne 1 ]; then
    echo "el registro no respondió; ver /data/logs/registry.log" >&2
    kill "$pid_registry" 2>/dev/null || true
    exit 1
fi

rsc-gateway >> /data/logs/gateway.log 2>&1 &
pid_gateway=$!
RSC_MOBILE_STATE=/data/mobile-state.json rsc-node \
    --data-dir /data/chain \
    --network-id rsc-public \
    --chain-id 3 \
    --genesis /opt/rsc/genesis.json \
    --listen /ip4/0.0.0.0/tcp/9000 \
    --rpc-bind 127.0.0.1:8545 \
    --rpc-public-url "${PUBLIC}/rpc" \
    --rpc-seed "${PUBLIC}/rpc" \
    --registry-url http://127.0.0.1:8550 \
    --rpc-cors "$PUBLIC" \
    --rpc-cors "http://${HOST}" \
    >> /data/logs/node.log 2>&1 &
pid_node=$!
RSC_SERVICE_URL="${PUBLIC}/mobile" rsc-mobile-node \
    --api "${PUBLIC}/rpc" \
    --bind 127.0.0.1:8546 \
    --state /data/mobile-state.json \
    >> /data/logs/mobile.log 2>&1 &
pid_mobile=$!
RSC_SERVICE_URL="${PUBLIC}/community" rsc-community-node \
    --api "${PUBLIC}/rpc" \
    --bind 127.0.0.1:8547 \
    --state /data/community-state.json \
    >> /data/logs/community.log 2>&1 &
pid_community=$!

stop() {
    kill "$pid_registry" "$pid_gateway" "$pid_node" "$pid_mobile" "$pid_community" 2>/dev/null || true
}
trap 'stop; exit 0' TERM INT

echo "puerta ${PUBLIC}  ip ${RSC_PUBLIC_IP}"

write_peer() {
    id="$(grep "nodo en la red " /data/logs/node.log | head -n 1 | sed 's#.*/p2p/##')"
    if [ -z "$id" ]; then
        return 1
    fi
    printf '/ip4/%s/tcp/9000/p2p/%s\n' "$RSC_PUBLIC_IP" "$id" > /data/peer.txt.tmp
    mv /data/peer.txt.tmp /data/peer.txt
    chmod 644 /data/peer.txt
}

while true; do
    for pid in "$pid_registry" "$pid_gateway" "$pid_node" "$pid_mobile" "$pid_community"; do
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "un proceso terminó; ver /data/logs" >&2
            stop
            exit 1
        fi
    done
    write_peer || true
    sleep 2
done
