#!/usr/bin/env bash
# La red no tiene un servidor donde anotarse.
# Este comando arranca el programa en esta computadora. El programa busca otros nodos.
set -euo pipefail

DATA="${HOME}/.rsc-chain/data"
mkdir -p "${DATA}"
NODE="${RSC_NODE:-rsc-node}"

echo "RSC Chain"
echo "Nadie se anota en un servidor. El programa de esta computadora busca otros nodos."

if ! command -v "${NODE}" >/dev/null 2>&1; then
  echo "Falta el programa rsc-node en esta computadora." >&2
  echo "Cuando lo tengas, la primera vez pasale la dirección que imprime el otro nodo:" >&2
  echo "  rsc-node --data-dir ${DATA} --network-id rsc-public --chain-id 3 --peer /ip4/.../p2p/..." >&2
  exit 1
fi

exec "${NODE}" --data-dir "${DATA}" --network-id rsc-public --chain-id 3 "$@"
