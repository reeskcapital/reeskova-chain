# rsc-nft

Coleccion de piezas unicas (CW721) para RSC Chain: escrituras, certificados,
obras, lotes. Normalmente se crea desde `rsc-token-factory`
(`create_collection`), que deja a su creador como unico acunador.

- Cada pieza tiene un id de 1 a 64 caracteres `[A-Za-z0-9._:-]`, un
  `token_uri` opcional y una extension con descripcion, imagen y SHA-256 del
  documento.
- Aprobaciones por pieza (maximo 10) y operadores por cuenta. Las
  aprobaciones se borran al transferir.
- `renounce_minter` cierra la coleccion para siempre.
- No acepta fondos y no tiene administrador.

## Mensajes

| `instantiate` | `name`, `symbol`, `minter` |
|---|---|
| `execute` | `mint`, `transfer_nft`, `send_nft`, `approve`, `revoke`, `approve_all`, `revoke_all`, `burn`, `renounce_minter` |
| `query` | `owner_of`, `nft_info`, `all_nft_info`, `num_tokens`, `contract_info`, `minter`, `tokens`, `all_tokens`, `operator` |

`send_nft` entrega la pieza a un contrato y lo llama con
`{"receive_nft":{"sender","token_id","msg"}}`. Las listas se paginan con
`start_after` y `limit` (por defecto 25, maximo 100).

```powershell
cargo run -p rsc-cli -- --key dev.json contract execute --contract <COLECCION> `
  --msg '{"mint":{"token_id":"lote-1","owner":"<DIRECCION>","token_uri":null,
          "extension":{"description":"Lote 1","image":null,"document_sha256":"<SHA256_HEX>"}}}'
```

## Recompilar

```powershell
./scripts/build-contract.ps1 rsc-nft   # necesita wasm-opt (binaryen)
```
