# Nodo público

Un servidor con IP pública, por ejemplo un droplet Ubuntu. La casa no es esta puerta. El nombre `rpc.reeskova-chain.xyz` apunta a este servidor. Las apps llaman a `https://rpc.reeskova-chain.xyz`. Caddy pide y renueva el certificado solo.

`http://rpc.reeskova-chain.xyz` responde `308` hacia `https://rpc.reeskova-chain.xyz`. Por la IP (`http://<ip>/rpc`) sigue habiendo HTTP para los nodos ya instalados: lectura y transacciones firmadas. Abrir o cambiar la contraseña de una wallet por ahí responde `403 https required`. La frase de una wallet nueva se genera en el cliente; el nodo solo recibe el alta firmada.

Este nodo sella bloques. La wallet se liga dentro del servidor y queda en `/data/chain/operator.json`. Sin esa wallet el nodo no sella. La casa no debe sellar al mismo tiempo.

```sh
docker compose exec chain curl -fsS -X POST http://127.0.0.1:8545/rpc \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"rsc_createNodeLink","params":{}}'
```

La frase sale una sola vez en esa respuesta. `rsc_createNodeLink` y `rsc_linkNodeWallet` responden `unauthorized` desde fuera de la máquina.

## Servidor

1. Ubuntu 24.04, 2 GB de RAM o más.
2. Firewall, TCP de entrada: 22, 80, 443 y 9000.
3. Docker y el plugin Compose.

## DNS

En Porkbun, el registro A de `rpc` pasa a la IPv4 de este servidor. El AAAA que apunta a la casa se borra. Si sigue, parte de las apps entra al router de la casa, y el certificado no se emite.

## Arranque

```sh
cd deploy/digitalocean
cp .env.example .env
docker compose up -d --build
```

`RSC_PUBLIC_IP` puede quedar vacío: el contenedor la lee al arrancar.

```sh
curl -fsS https://rpc.reeskova-chain.xyz/health
curl -fsS https://rpc.reeskova-chain.xyz/peer
```

`/health` responde `{"status":"ok"}`. `/peer` es la dirección del nodo para los demás.

## Límite de peticiones

El gateway cuenta 120 peticiones por minuto por cliente (`RSC_GATEWAY_RATE_PER_MIN`). La IP del cliente sale del `X-Forwarded-For` que pone Caddy.

## Al cambiar de servidor

El volumen sale antes de apagar la máquina:

```sh
docker compose exec chain tar -C /data -cf - chain mobile-state.json community-state.json registry.sqlite registry.token | gzip > rsc-data.tar.gz
```

Ese archivo es la cadena y trae `chain/validator.key`: se guarda como un secreto. El servidor que toma la puerta lo restaura en su `/data`, y el registro A de Porkbun pasa a la IP nueva. Las apps siguen en el mismo nombre.
