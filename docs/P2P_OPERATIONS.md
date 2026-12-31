# Operación del contrato P2P (`rsc-p2p-escrow`)

Guía para administrar el contrato P2P desplegado en la red pública. El diseño original está en [P2P_ESCROW_DESIGN.md](P2P_ESCROW_DESIGN.md).

Última revisión: 30 de diciembre de 2026.

> **Nunca guardes la frase de 12 palabras en este archivo, en el repositorio ni en un chat.** Todo lo que figura acá es información pública.

## 1. Datos del contrato

| Dato | Valor |
| --- | --- |
| Red | `rsc-public` (chain id 3) |
| API | `http://137.184.37.72/rpc` |
| Contrato | `63a8a2b5c0a8b3d0641ee2f235eddcf544ee131a9ad10a0fdf5bb758581aa49b` |
| Etiqueta | `rsc-p2p-escrow` |
| Código | `code_id` 1 |
| Checksum del código (SHA-256) | `f29434390e17caa5dbc36842c346b6be0c781e8e6794e8bd62b67fce15f8decf` |
| Creado | Bloque 243238, 30/12/2026 20:07 (UTC-3) |
| Transacción de subida del código | `ce0e9161831d003beb403fc91c5a0b565305b226bda06142461ee4e52ebac200` |
| Transacción de creación | `2c3f964d6f106d19d98122ce8dc6d0e07b501707f1c0dbe89208124f801e34fb` |

## 2. Wallet que controla el contrato

`rscc934035665b6a12353d2e182b6b373dd8cfee5a2d88d2533bc86d8888b749267`

Es la wallet vinculada al nodo público y hoy cumple todos los roles:

- **Creadora:** desplegó el contrato. La app solo acepta contratos creados por ella.
- **Administradora:** cambia límites, comisión, árbitro y destino de las comisiones, y puede pausar el mercado.
- **Árbitro:** es la única que puede resolver disputas y repartir los REESK de esas operaciones.
- **Tesorería:** recibe la comisión de cada operación completada.

Clave pública de cifrado del árbitro: `da96d1005cbc8cc3e477e66de3592b59a3272b3daee8cc9174afd0ad702f8870`. Se deriva de la misma frase, así que no hace falta guardarla aparte.

### Cuidado de la frase

- Guardá las 12 palabras fuera de la PC, por ejemplo en papel y en dos lugares seguros.
- Escribila solo cuando el script la pida en la terminal. El script la oculta y no la guarda.
- Mantené algo de saldo en esta wallet para pagar el costo de red de las tareas de administración.
- Evitá usarla para operar en el P2P, porque el árbitro terminaría resolviendo sus propias disputas.

**Si se pierde la frase,** nadie puede resolver disputas, cambiar la configuración ni pausar el contrato. Los REESK de las operaciones en disputa quedan bloqueados para siempre.

**Si alguien roba la frase,** puede quedarse con el saldo de la wallet, nombrar otro árbitro y decidir a quién van los REESK en disputa. El administrador no tiene una función para retirar directamente los fondos en custodia.

## 3. Configuración inicial

| Parámetro | Valor | Campo del contrato |
| --- | --- | --- |
| Mínimo por operación | 0.00001 REESK | `min_trade` = `10000000000000` |
| Máximo por operación | 50000 REESK | `max_trade` = `50000000000000000000000` |
| Comisión por operación | 0.0000001 REESK | `fixed_fee` = `100000000000` |
| Plazo para pagar | 30 minutos | `payment_window_secs` = 1800 |
| Espera antes de abrir una disputa | 15 minutos | `dispute_after_secs` = 900 |
| Operaciones abiertas por comprador | 3 | `max_open_trades_per_buyer` |
| Anuncios abiertos por cuenta | 5 | `max_open_ads_per_account` |

El contrato guarda los montos en `areesk`: 1 REESK = 10^18 areesk. La comisión se descuenta de lo que recibe el comprador.

### Consultar el estado actual

En PowerShell:

```powershell
$body = '{"jsonrpc":"2.0","id":1,"method":"rsc_getP2pMarket","params":{}}'
(Invoke-RestMethod -Uri http://137.184.37.72/rpc -Method Post -ContentType 'application/json' -Body $body).result | ConvertTo-Json -Depth 5
```

En la droplet o en Linux:

```bash
curl -s -H 'content-type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"rsc_getP2pMarket","params":{}}' http://137.184.37.72/rpc
```

`contract` debe coincidir con la dirección de la sección 1. `stats.total_custody` muestra, en areesk, cuánto hay en custodia.

## 4. Cambiar límites y comisión

Desde `D:\rsc_chain`, en PowerShell:

```powershell
node scripts/deploy-p2p-escrow.mjs --update --min-trade-reesk 0.001 --fixed-fee-reesk 0.000001
```

- Opciones disponibles: `--min-trade-reesk`, `--max-trade-reesk` y `--fixed-fee-reesk`. Los valores que no indiques quedan como están.
- El mínimo tiene que ser mayor que la comisión. La comisión puede ser 0.
- El script muestra los valores actuales y los nuevos, pide la frase oculta y espera que escribas `si`.
- Los cambios no afectan los montos ni la comisión de las operaciones ya abiertas. Sí se aplican a las operaciones nuevas, incluso sobre anuncios publicados antes. Si subís el mínimo o bajás el máximo, algunos anuncios existentes pueden quedar inutilizables.
- Después de un cambio, actualizá la tabla de la sección 3.

Ejecutar `node scripts/deploy-p2p-escrow.mjs` sin opciones solo muestra el contrato existente y vuelve a escribir su dirección en la app.

**Si el script propone desplegar un contrato nuevo, cancelá.** Significa que no encontró el actual. Revisá los archivos de la sección 5.

## 5. Archivos que hay que conservar

En `contracts/rsc-p2p-escrow/artifacts/`:

- `rsc_p2p_escrow.wasm`
- `rsc_p2p_escrow.wasm.gz`

El script usa el checksum de estos archivos para encontrar el contrato, también con `--update`. No los sobrescribas con una recompilación. Si el checksum cambia, el script cree que el contrato no existe y propone crear otro. Si se modifican por error, recuperalos con:

```powershell
git checkout -- contracts/rsc-p2p-escrow/artifacts
```

## 6. Protección de la dirección oficial

Cualquiera puede crear un contrato con la etiqueta `rsc-p2p-escrow`. Por eso la dirección oficial está fijada en dos lugares.

### En la app

`D:\rsc-mining\lib\p2pContractPin.ts` guarda la dirección, la wallet creadora y el checksum. La app comprueba los tres antes de usar el contrato. Los cambios en ese archivo llegan a los usuarios con la siguiente versión publicada.

La variable `EXPO_PUBLIC_P2P_ESCROW_CONTRACT` saltea esa comprobación. Dejala vacía en las versiones de producción.

### En el servidor

La variable `RSC_P2P_ESCROW_CONTRACT` está en `~/reeskova-chain/deploy/digitalocean/.env`. Ese archivo no se guarda en git. Sin la variable, el nodo anuncia el contrato más nuevo con esa etiqueta, que podría ser de otra persona.

Para volver a fijarla, por ejemplo después de mudar el servidor:

```bash
cd ~/reeskova-chain/deploy/digitalocean
sed -i '/^RSC_P2P_ESCROW_CONTRACT=/d' .env
printf '\nRSC_P2P_ESCROW_CONTRACT=63a8a2b5c0a8b3d0641ee2f235eddcf544ee131a9ad10a0fdf5bb758581aa49b\n' >> .env
docker compose up -d --no-build --no-deps --force-recreate chain
```

Para comprobarla:

```bash
docker compose exec chain printenv RSC_P2P_ESCROW_CONTRACT
```

## 7. Cambio manual en Caddy

La app y los nodos usan `http://137.184.37.72`. El `Caddyfile` de la droplet se modificó a mano el 30/12/2026 para que esa dirección responda por HTTP. El archivo del repositorio redirige a HTTPS el tráfico de `RSC_PUBLIC_HOST`, y eso cortaba el acceso por IP.

En la droplet se borraron los bloques finales y quedó solo este:

```
http:// {
	import rsc_site
}
```

La copia anterior está en `/root/Caddyfile.bak`. Un `git reset --hard`, un `git checkout` de ese archivo o una instalación nueva deshacen el cambio. Para reaplicarlo sobre la versión del repositorio (esto reemplaza `/root/Caddyfile.bak`):

```bash
cd ~/reeskova-chain/deploy/digitalocean
cp Caddyfile /root/Caddyfile.bak
sed -i '/^# HTTP del nombre/,$d' Caddyfile
printf 'http:// {\n\timport rsc_site\n}\n' >> Caddyfile
docker compose up -d --force-recreate --no-deps caddy
```

Esperá unos segundos y comprobá desde otra máquina que `http://137.184.37.72/health` responda `{"status":"ok"}`.

## 8. Cómo funciona una operación

1. El comprador abre la operación y los REESK quedan en custodia.
2. Tiene 30 minutos para pagar y marcar el pago. Antes de marcarlo puede cancelar. Si vence el plazo, cualquiera puede cerrar la operación y los REESK vuelven al vendedor o a su anuncio.
3. El vendedor confirma que recibió el pago y libera los REESK. Una operación marcada como pagada no vence.
4. Pasados 15 minutos desde que se marcó el pago, cualquiera de las dos partes puede abrir una disputa. Desde ese momento solo el árbitro puede cerrarla.

### Montos chicos y costo de red

- El total a pagar se redondea hacia abajo y tiene que ser al menos una unidad mínima de la moneda: 0.01 en BRL, USD, ARS, MXN, COP y EUR, o 0.000001 en USDT. Con un precio de 1 USD por REESK, la operación más chica posible es de 0.01 REESK.
- Cada acción en la app reserva entre 0.000008 y 0.000012 REESK para el costo de red. Solo se cobra lo que se usa. Quien vende necesita esa reserva además de los REESK que deposita.

## 9. Reemplazar el contrato

El código desplegado no se puede modificar. Una versión nueva es otro contrato, con otra dirección.

1. Guardá una copia de los artefactos actuales.
2. Compilá la versión nueva. La transacción de subida no puede superar los 128 KiB. La actual ocupa unos 126 KiB.
3. Desplegala con `node scripts/deploy-p2p-escrow.mjs`.
4. Actualizá `P2P_OFFICIAL_CODE_CHECKSUM` y `P2P_PINNED_CONTRACT` en `lib/p2pContractPin.ts`. El script solo actualiza la dirección, y si el checksum no coincide la app no muestra el mercado.
5. Actualizá `RSC_P2P_ESCROW_CONTRACT` en el servidor.
6. Publicá una versión nueva de la app y actualizá este documento.

Los fondos del contrato anterior no se mueven solos. Siguen ahí hasta que cada dueño cierre sus anuncios y terminen las operaciones abiertas. La app usa un solo contrato a la vez, así que conviene avisar a los usuarios antes del cambio o mantener en la app una forma de retirar del contrato anterior.

## 10. Pendientes al 30/12/2026

### Disputas

Hoy no hay una herramienta para resolver disputas entre otros usuarios.

- La app tiene los botones del árbitro en `components/wallet/WalletP2PSection.tsx`, pero solo lista las operaciones en las que la wallet conectada compra o vende.
- El chat y los comprobantes solo viajan entre comprador y vendedor. El reenvío al árbitro descrito en el diseño no está implementado.
- El contrato no tiene una consulta que liste disputas. Hay que recorrer las operaciones por número, de 1 a `stats.total_trades`, con `{"trade":{"trade_id":N}}`.

### Acciones de administración sin herramienta

El contrato admite estas acciones, pero ni el script ni la app las ofrecen:

| Acción | Mensaje |
| --- | --- |
| Resolver una disputa (`buyer_bps` de 0 a 10000) | `{"resolve_dispute":{"trade_id":1,"buyer_bps":10000}}` |
| Pausar y reanudar | `{"pause":{}}` y `{"unpause":{}}` |
| Cambiar árbitro, tesorería, plazos y cupos | `{"update_config":{...}}` |
| Transferir la administración | `{"propose_admin":{"new_admin":"..."}}` y luego `{"accept_admin":{}}` desde la nueva wallet |

La pausa impide crear anuncios, agregar fondos y abrir operaciones. Las operaciones abiertas pueden terminar y los anuncios se pueden cerrar.

Si se transfiere la administración a otra wallet, hay que adaptar `--update`, porque el script busca el contrato creado por la misma wallet que firma.

### Wallets en la app por HTTP

El servidor rechaza con `403 https required` las llamadas `rsc_createNamedWallet`, `rsc_openWallet` y `rsc_resetWalletPassword` cuando llegan por HTTP.

- Crear una wallet nueva desde la app falla.
- Al entrar con la frase sin indicar la dirección, la app envía la frase y la contraseña sin cifrar antes de que el servidor las rechace. Después intenta recuperar la wallet en el teléfono. Si se indica la dirección `rsc…`, la recuperación ocurre solo en el teléfono.
- Restablecer la contraseña también envía la frase y falla cuando el nombre de la wallet está registrado en el nodo.

La solución más segura es generar y recuperar las wallets en el teléfono, sin enviar la frase ni la contraseña al servidor.

### Respaldo y publicación

- `scripts/deploy-p2p-escrow.mjs`, `scripts/deploy-p2p-escrow.test.mjs` y este documento tienen cambios sin commit.
- El código P2P de `D:\rsc-mining` (`lib/p2pEscrow.ts`, `lib/p2pContractPin.ts`, `lib/chainContract.ts`, `components/wallet/WalletP2PSection.tsx` y sus pruebas) no está en git.
- Falta hacer una operación de prueba entre dos wallets y publicar la versión de la app que incluye la protección del contrato.
