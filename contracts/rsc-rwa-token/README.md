# rsc-rwa-token

Token fungible regulado para activos del mundo real (RWA): cuotas de fondos,
participaciones inmobiliarias, deuda. Normalmente se crea desde
`rsc-token-factory` (`create_rwa_token`), que deja a su creador como emisor.

## Reglas

- Solo cuentas habilitadas por el emisor (lista KYC) pueden enviar o recibir.
  El emisor y los tenedores iniciales quedan habilitados al crearlo.
- El emisor puede congelar una cuenta (con motivo), pausar todo el token y
  forzar transferencias (orden judicial, clave perdida). La transferencia
  forzada funciona con la cuenta congelada o el token en pausa, pero el
  destino debe estar habilitado; el motivo queda en el evento.
- Tope de suministro opcional (`cap`); `mint` solo hacia cuentas habilitadas.
- Cambio de emisor en dos pasos: `propose_issuer` y `accept_issuer`.
- `can_transfer` dice antes de firmar si una transferencia pasaria y por que no.
- Interfaz compatible con CW20 para saldo, `transfer`, `transfer_from` y
  `allowance`. No acepta fondos y no tiene administrador.

## Mensajes

| `instantiate` | `name`, `symbol`, `decimals`, `issuer`, `initial_balances`, `cap` |
|---|---|
| `execute` (todos) | `transfer`, `transfer_from`, `increase_allowance`, `decrease_allowance`, `burn` |
| `execute` (emisor) | `mint`, `set_whitelist` (1 a 50 cuentas), `freeze`, `unfreeze`, `force_transfer`, `pause`, `unpause`, `propose_issuer` |
| `execute` (emisor propuesto) | `accept_issuer` |
| `query` | `balance`, `token_info`, `allowance`, `minter`, `compliance`, `config`, `can_transfer` |

```powershell
cargo run -p rsc-cli -- --key dev.json contract execute --contract <TOKEN> `
  --msg '{"set_whitelist":{"addresses":["<INVERSOR>"],"allowed":true}}'
```

## Recompilar

```powershell
./scripts/build-contract.ps1 rsc-rwa-token   # necesita wasm-opt (binaryen)
```
