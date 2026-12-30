# rsc-token-factory

Fabrica y registro de activos tokenizados para RSC Chain. Con una sola
transaccion crea el contrato del activo y lo anota en un registro publico que
wallets, exploradores y el RPC del nodo (`rsc_listTokens`,
`rsc_getTokenBalances`) pueden consultar.

| Tipo | Mensaje | Contrato creado | Etiqueta |
|---|---|---|---|
| Fungible | `create_token` | `rsc-token` (CW20) | `rsc-token:SIMBOLO` |
| NFT | `create_collection` | `rsc-nft` (CW721) | `rsc-nft:SIMBOLO` |
| Regulado (RWA) | `create_rwa_token` | `rsc-rwa-token` | `rsc-rwa:SIMBOLO` |

- El simbolo es unico dentro de la fabrica (sin distinguir mayusculas), para
  los tres tipos.
- Metadatos opcionales: descripcion, logo, URI del documento y su SHA-256, que
  prueba que documento respalda el activo tokenizado.
- Tarifa de creacion opcional en `areesk`, exacta, enviada a una tesoreria.
- Inmutable: los `code_id` y la tarifa quedan fijos al desplegarla. Un tipo
  sin `code_id` queda desactivado.
- El contrato creado no tiene administrador: nadie puede cambiarlo despues.
- Quien crea una coleccion NFT es su unico acunador; quien crea un token
  regulado es su emisor.

## Desplegar

```powershell
# 1. Sube los tres contratos hijos y anota sus code_id
cargo run -p rsc-cli -- --key dev.json contract store --wasm contracts/rsc-token/artifacts/rsc_token.wasm
cargo run -p rsc-cli -- --key dev.json contract store --wasm contracts/rsc-nft/artifacts/rsc_nft.wasm
cargo run -p rsc-cli -- --key dev.json contract store --wasm contracts/rsc-rwa-token/artifacts/rsc_rwa_token.wasm

# 2. Despliega la fabrica apuntando a esos code_id (tarifa: 1 REESK)
cargo run -p rsc-cli -- --key dev.json contract deploy `
  --wasm contracts/rsc-token-factory/artifacts/rsc_token_factory.wasm --label rsc-token-factory `
  --msg '{"token_code_id":<TOKEN>,"nft_code_id":<NFT>,"rwa_code_id":<RWA>,
          "creation_fee":"1000000000000000000","treasury":"<TESORERIA>"}'
```

### Como la encuentra el nodo

El nodo no confia en la etiqueta `rsc-token-factory` (cualquiera puede
desplegar un contrato con esa etiqueta). Acepta solo una fabrica cuyo codigo
coincide byte a byte (SHA-256) con el artefacto compilado dentro del binario
del nodo, y cuyos `code_id` apuntan a los artefactos oficiales de
`rsc-token`, `rsc-nft` y `rsc-rwa-token`. Si hay varias, gana la mas antigua.
El operador puede fijarla con `RSC_TOKEN_FACTORY_CONTRACT=<direccion>`; aun
asi se verifica.

Por eso, si se recompila algun contrato, hay que desplegar el binario del nodo
con los mismos artefactos.

## Crear activos

Adjunta exactamente la tarifa (`--funds`, en `areesk`):

```powershell
# Fungible
cargo run -p rsc-cli -- --key dev.json contract execute --contract <FABRICA> --funds 1000000000000000000 `
  --msg '{"create_token":{"name":"Casa Centro SP","symbol":"CASA1","decimals":0,
          "initial_balances":[{"address":"<TU_DIRECCION>","amount":"1000"}],"mint":null,
          "metadata":{"description":"Departamento 3B","document_sha256":"<SHA256_HEX>"}}}'

# Coleccion NFT (luego se acuna con `mint` en la coleccion)
  --msg '{"create_collection":{"name":"Escrituras SP","symbol":"DEED","metadata":{}}}'

# Token regulado con tope de suministro
  --msg '{"create_rwa_token":{"name":"Fondo Inmobiliario","symbol":"FII1","decimals":0,
          "initial_balances":[{"address":"<TU_DIRECCION>","amount":"1000"}],"cap":"5000",
          "metadata":{"description":"Cuotas del fondo"}}}'
```

El activo queda en una direccion nueva; la fabrica la devuelve en el atributo
`token_address` y en sus consultas.

## Mensajes

| `instantiate` | `token_code_id`, `nft_code_id`, `rwa_code_id`, `creation_fee`, `treasury` (obligatorio si la tarifa no es 0) |
|---|---|
| `execute` | `create_token`, `create_collection`, `create_rwa_token` |
| `query` | `config`, `token`, `token_by_symbol`, `tokens`, `tokens_by_creator` |

Las listas se paginan con `start_after` (id) y `limit` (por defecto 25, maximo 50).

## Recompilar

```powershell
./scripts/build-contract.ps1 rsc-token-factory   # necesita wasm-opt (binaryen)
```
