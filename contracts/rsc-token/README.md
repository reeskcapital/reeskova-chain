# rsc-token

Token fungible para RSC Chain (interfaz compatible con CW20). Es una plantilla
lista para desplegar y para copiar como base de tu propio contrato.

- Transferencias, quema, permisos (`allowance`) y emision opcional con tope.
- Inmutable: una vez desplegado nadie cambia el codigo.
- No acepta `areesk`: si alguien adjunta fondos nativos, la llamada falla.

## Desplegar en 5 minutos

```powershell
# 1. Tu clave (guarda el archivo; quien lo tenga controla la cuenta)
cargo run -p rsc-cli -- keygen --key dev.json
# 2. Envia algo de REESK a la direccion que imprime y comprueba el saldo
cargo run -p rsc-cli -- --key dev.json whoami

# 3. Despliega el token (el WASM ya compilado esta en artifacts/)
cargo run -p rsc-cli -- --key dev.json contract deploy `
  --wasm contracts/rsc-token/artifacts/rsc_token.wasm --label mi-token `
  --msg '{"name":"Mi Token","symbol":"MTK","decimals":6,"initial_balances":[{"address":"<TU_DIRECCION>","amount":"1000000"}],"mint":null}'
# -> imprime { "code_id": N, "contract": "<DIRECCION_DEL_CONTRATO>" }

# 4. Usalo
cargo run -p rsc-cli -- --key dev.json contract execute --contract <CONTRATO> `
  --msg '{"transfer":{"recipient":"<OTRA_DIRECCION>","amount":"250"}}'
cargo run -p rsc-cli -- contract query --contract <CONTRATO> `
  --msg '{"balance":{"address":"<OTRA_DIRECCION>"}}'
```

El nodo se elige con `--rpc` o `RSC_RPC` (por defecto `http://127.0.0.1:8545`).
La clave, con `--key` o `RSC_KEY`.

## Mensajes

| `instantiate` | `name` (3-50), `symbol` (3-12), `decimals` (<=18), `initial_balances` (<=100), `mint` (`{minter, cap}` o `null`) |
|---|---|
| `execute` | `transfer`, `burn`, `increase_allowance`, `decrease_allowance`, `transfer_from`, `burn_from`, `mint` |
| `query` | `balance`, `token_info`, `allowance`, `minter` |

Con `"mint": null` el suministro queda fijo para siempre. Los campos
desconocidos se rechazan.

## Recompilar

```powershell
rustup target add wasm32-unknown-unknown
./scripts/build-contract.ps1 rsc-token   # necesita wasm-opt (binaryen)
```

`wasm-opt` es necesario: el WASM que produce Rust moderno incluye
instrucciones de memoria en bloque que CosmWasm no admite, y `wasm-opt` las
sustituye (y reduce el tamano). Un contrato debe pesar menos de 1 MiB y menos de
128 KiB comprimido para caber en una transaccion.
