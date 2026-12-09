# Nodo público

Un servidor con IP pública, por ejemplo un droplet Ubuntu. La casa no es esta puerta. El nombre `http://rpc.reeskova-chain.xyz` apunta a este servidor. Las apps llaman a ese nombre. No hay certificado.

Este nodo sella bloques. La wallet se liga con `rsc_createNodeLink` en `http://rpc.reeskova-chain.xyz/rpc` y queda en `/data/chain/operator.json`. Sin esa wallet el nodo no sella. La casa no debe sellar al mismo tiempo.

## Servidor

1. Ubuntu 24.04, 2 GB de RAM o más.
2. Firewall, TCP de entrada: 22, 80 y 9000.
3. Docker y el plugin Compose.

## DNS

En Porkbun, el registro A de `rpc` pasa a la IPv4 de este servidor. El AAAA que apunta a la casa se borra. Si sigue, parte de las apps entra al router de la casa.

## Arranque

```sh
cd deploy/digitalocean
cp .env.example .env
docker compose up -d --build
```

`RSC_PUBLIC_IP` puede quedar vacío: el contenedor la lee al arrancar.

```sh
curl -fsS http://rpc.reeskova-chain.xyz/health
curl -fsS http://rpc.reeskova-chain.xyz/peer
```

`/health` responde `{"status":"ok"}`. `/peer` es la dirección del nodo para los demás.

## Al cambiar de servidor

El volumen sale antes de apagar la máquina:

```sh
docker compose exec chain tar -C /data -cf - chain mobile-state.json community-state.json registry.sqlite registry.token | gzip > rsc-data.tar.gz
```

Ese archivo es la cadena. El servidor que toma la puerta lo restaura en su `/data`, y el registro A de Porkbun pasa a la IP nueva. Las apps siguen en el mismo nombre.
