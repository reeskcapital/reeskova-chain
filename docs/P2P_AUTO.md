# P2P automático con wallets externas (`rsc-p2p-auto`)

Mercado independiente del P2P manual ([P2P_OPERATIONS.md](P2P_OPERATIONS.md)). Los dos conviven.

| Pieza | Ubicación |
| --- | --- |
| Contrato | `contracts/rsc-p2p-auto` |
| Verificador y página de pago | `apps/p2p-verifier` |
| Despliegue y administración | `scripts/deploy-p2p-auto.mjs` |
| App | `lib/p2pAuto.ts`, `lib/evmWallet.ts`, `lib/p2pAutoChains.ts`, `lib/p2pAutoPin.ts`, `components/wallet/WalletP2PAutoSection.tsx` en `rsc-mining` |

## Cómo funciona

1. El usuario conecta MetaMask, Trust Wallet u otra wallet EVM y firma un mensaje que vincula esa wallet con su cuenta RSC. La firma no mueve fondos.
2. El vendedor bloquea REESK en una oferta e indica moneda, red, precio y dirección de cobro.
3. El comprador reserva una cantidad y paga desde su wallet, directo a la del vendedor.
4. El verificador comprueba el pago en al menos dos proveedores RPC: transacción exitosa, misma moneda, mismo origen y destino, monto suficiente, dentro del plazo y con confirmaciones. Después llama a `settle` y el contrato entrega los REESK.
5. Si no hubo pago, el verificador cierra la operación poco después del plazo. Si no puede comprobarlo, cualquiera puede cerrarla al terminar el margen de seguridad (24 h por defecto).

Solo hay ofertas de venta. Quien quiere vender publica una oferta.

El comprador necesita una cuenta en RSC Chain con al menos 0.000008 REESK para reservar: cada acción aparta ese monto para el costo de red y solo se cobra lo que se usa.

Monedas: USDT, USDC y BNB en BNB Smart Chain; USDT, USDC y ETH en Ethereum; USDT, USDC y POL en Polygon; USDC y ETH en Base.

## Confianza y riesgos

- **El verificador decide qué operaciones se liberan.** Quien robe su clave puede abrir operaciones y liberarlas sin pagar. El administrador también puede nombrar otro verificador. Empezá con un `--max-trade-reesk` bajo.
- No hay disputas. Un pago tardío, incompleto o hecho desde otra wallet llega al vendedor y no libera REESK. El vendedor puede liberar a mano mientras la operación siga abierta.
- Si el verificador está caído más allá del margen de seguridad, un pago hecho puede quedar sin liberar. Pausá el contrato: la pausa posterga el reembolso público hasta 7 días.
- La app lee las ofertas del RPC de RSC Chain, que hoy usa HTTP. Alguien en la misma red que el usuario podría alterar la dirección de cobro que ve. Conviene pasar todo a HTTPS.
- No se admiten wallets de contrato (Safe, ERC-4337) ni pagos enviados desde exchanges.
- El contrato no tuvo auditoría externa.

## Puesta en marcha

### 1. HTTPS para el verificador

La app solo acepta una URL `https://`, porque la página de pago arma la transferencia. Hace falta un nombre que apunte a `137.184.37.72`, por ejemplo `p2p.reeskova.com`. Para probar sin dominio propio sirve `p2p.137-184-37-72.sslip.io`, un servicio de terceros.

Copiá `apps/p2p-verifier` y el `docker-compose.yml` actualizado a la droplet. Agregá este bloque al final de `deploy/digitalocean/Caddyfile`, sin tocar el bloque `http://` existente:

```
p2p.reeskova.com {
	@p2p_auto path /p2p-auto /p2p-auto/*
	handle @p2p_auto {
		request_body {
			max_size 8KB
		}
		reverse_proxy p2p-verifier:8787
	}
	handle {
		respond "not found" 404
	}
}
```

### 2. Iniciar el verificador

```bash
cd ~/reeskova-chain/deploy/digitalocean
docker compose --profile p2p up -d --build --no-deps p2p-verifier
docker compose up -d --force-recreate --no-deps caddy
docker compose exec p2p-verifier node src/main.mjs address
docker compose exec p2p-verifier node src/check.mjs
```

La clave se genera sola dentro del volumen `p2p-verifier-data`. No la copies ni la muestres. Si se pierde, se crea otra y se cambia el verificador (ver Administración).

Comprobá que `https://p2p.reeskova.com/p2p-auto/api/health` responda con esa dirección.

### 3. Desplegar el contrato

Desde `D:\rsc_chain`:

```powershell
node scripts/deploy-p2p-auto.mjs --verifier rsc... --verifier-url https://p2p.reeskova.com/p2p-auto --max-trade-reesk 100
```

El script pide la frase de la wallet oficial, envía 1 REESK al verificador (`--fund-reesk`), crea el contrato y completa `lib/p2pAutoPin.ts`. Ejecutá en la droplet los comandos que imprime. `api/health` debe pasar a `"ok": true`.

Opciones: `--min-trade-reesk`, `--max-trade-reesk`, `--fixed-fee-reesk`, `--payment-window-secs` (1200), `--settle-grace-secs` (86400), `--treasury`.

### 4. Probar y publicar

Hacé una compra chica entre dos cuentas en cada red que vayas a ofrecer y publicá la app.

## Proveedores RPC

Los RPC públicos limitan las consultas, sobre todo en BNB Smart Chain. Para producción configurá en `.env` al menos dos proveedores independientes por red:

```
EVM_RPC_56=https://proveedor-a/...,https://proveedor-b/...
P2P_DISABLED_CHAINS=137,8453
```

`node src/check.mjs 56 https://a https://b` prueba proveedores antes de usarlos. Sin buenos RPC los pagos informados por la página siguen funcionando, pero las operaciones sin pagar pueden tardar hasta el fin del margen en devolverse.

## Administración

Guardá la acción en un archivo y ejecutá `node scripts/deploy-p2p-auto.mjs --exec-file accion.json`.

| Acción | JSON |
| --- | --- |
| Pausar / reanudar | `{"set_paused":{"paused":true}}` |
| Cambiar verificador | `{"update_config":{"verifier":"<hex sin rsc>"}}` |
| Cambiar máximo | `{"update_config":{"max_trade":"100000000000000000000"}}` |
| Desactivar moneda | `{"set_asset_enabled":{"id":"usdt-eth","enabled":false}}` |
| Transferir administración | `{"propose_admin":{"new_admin":"<hex>"}}` y luego `{"accept_admin":{}}` con `--expect-address` |

Una moneda nueva requiere agregarla en `apps/p2p-verifier/src/chains.mjs`, en `lib/p2pAutoChains.ts` y con `add_asset`. Usá solo tokens sin comisión por transferencia.

| `problem` en `/api/health` | Qué hacer |
| --- | --- |
| `no_contract` | Falta `P2P_AUTO_CONTRACT` en `.env` |
| `wrong_verifier` | El contrato tiene otro verificador |
| `low_balance` | Enviá REESK a la cuenta del verificador |
| `rsc_unavailable` | Revisá que el contenedor `chain` responda |

Registros: `docker compose logs -f p2p-verifier`.

**Clave comprometida:** pausá el contrato, recreá el volumen del verificador, fondeá la cuenta nueva, cambiá el verificador y reanudá.

## Pruebas

```powershell
cargo test -p rsc-p2p-auto --lib
cargo test -p rsc-contracts --test p2p_escrow p2p_auto -- --nocapture
node --test apps/p2p-verifier/test/verifier.test.mjs scripts/deploy-p2p-auto.test.mjs
```

Conservá `contracts/rsc-p2p-auto/artifacts/rsc_p2p_auto.wasm`: el script y la app reconocen el contrato por su checksum.
