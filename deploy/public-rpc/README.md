# API en esta máquina

No hay nombre público. Otra persona entra clonando
`https://github.com/rsc-chain/rsc_chain`. En la red local, las mismas rutas
están en `http://<ip-de-este-nodo>:8880`.

## Rutas

| Uso | Método | Ruta |
|-----|--------|------|
| Explorer | GET | `/` |
| RPC JSON-RPC | POST | `/rpc` |
| Health | GET | `/health` |
| Discovery | GET | `/network` |
| Community link | POST | `/community/link` |
| Community unlink | POST | `/community/unlink` |
| Mobile mine (1/4…4/4) | POST | `/mobile/mine` |
| Mobile stop | POST | `/mobile/stop` |

En esta máquina el prefijo es `http://127.0.0.1:8880`. En la red local, `http://<ip-de-este-nodo>:8880`.

## Community

El nodo no cobra hasta que tiene wallet. En la máquina del nodo
(`http://127.0.0.1:8545/rpc`):

```bash
# crear y ligar (la frase sale una sola vez)
curl -X POST http://127.0.0.1:8545/rpc \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"rsc_createNodeLink","params":{}}'

# o conectar una frase que ya existe
curl -X POST http://127.0.0.1:8545/rpc \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"rsc_linkNodeWallet","params":{"seed_phrase":"…"}}'

# o conectar una firma hecha fuera del proceso
curl -X POST http://127.0.0.1:8545/rpc \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"rsc_linkNodeWallet","params":{"address":"rsc…","public_key":"…","signature":"…"}}'
```

`rsc_getNodeLink` dice si ya está ligado. Una segunda wallet distinta se rechaza.
Esa cuenta cobra el día en que mina un bloque: el `proposer` del bloque es
esa wallet y el nodo sigue ligado. Ligado sin bloque no cobra. El mismo
directorio de datos conserva el enlace al reiniciar (`operator.json`, sin la frase).

```bash
curl http://127.0.0.1:8880/community

curl -X POST http://127.0.0.1:8880/community/link \
  -H 'Content-Type: application/json' \
  -d '{"user":"rsc-su-nombre"}'

curl -X POST http://127.0.0.1:8880/community/unlink \
  -H 'Content-Type: application/json' \
  -d '{"user":"rsc-su-nombre"}'
```


## Arranque en este host

```powershell
powershell -File deploy\public-rpc\start-universal-api.ps1
```

Levanta: `rsc-node` + `rsc-mobile-node` + `rsc-community-node` + Caddy.

Prueba local sin TLS: `http://127.0.0.1:8880/...` (mismas rutas).

## Arranque

Caddy recibe HTTP en el puerto 8880 y lo pasa al gateway `127.0.0.1:8544`.
La entrada de otra computadora está en `docs/network-global-connectivity.md`.
