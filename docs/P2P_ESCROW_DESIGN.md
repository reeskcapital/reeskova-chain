# Mercado P2P en Wallet (`rsc-mining` + `rsc_chain`)

Estado: diseño listo para implementar. Sin servidor web externo: todo corre entre `rsc_chain` y la sección **Wallet → P2P** de `rsc-mining`.

## 1. Objetivo

Hacer funcionar el apartado **P2P** que está dentro de **Wallet** en `rsc-mining` (`screens/WalletScreen.tsx`, vista `p2p`), permitiendo comprar y vender REESK entre usuarios contra moneda fiat (Pix, transferencia, Mercado Pago, etc.) sin servidor intermedio:

- **Libro de ofertas, custodia de REESK y reputación:** on-chain, en un contrato CosmWasm (`rsc-p2p-escrow`) sobre `rsc_chain`. Se consulta directo con `rsc_queryContract`.
- **Datos privados del pago (clave Pix/CBU, chat del trade y comprobante):** entre comprador y vendedor usando el buzón directo que el nodo y `rsc-mining` ya tienen (`rsc_putSocialMail`, `rsc_getSocialMailbox`, `rsc_putSocialMedia`), cifrado de extremo a extremo con claves X25519 publicadas en el anuncio/trade.

Ningún dato personal (clave Pix, CPF, nombre real, comprobante) se guarda en el contrato ni viaja en claro por el nodo.

## 2. Qué existe hoy y qué falta

| Pieza | Estado actual | Qué hay que hacer |
| --- | --- | --- |
| Motor CosmWasm en `rsc_chain` (`crates/rsc-contracts` + `network/node/src/contracts.rs`) | Listo. Ejecuta `StoreCode`, `Instantiate`, `Execute`, cobra gas, envía `areesk` con `BankMsg::Send` y expone `rsc_queryContract`. | Nada en el motor. |
| Buzón directo y adjuntos en el nodo (`rsc_putSocialMail`, `rsc_getSocialMailbox`, `rsc_putSocialMedia`) | Listo y ya usado por `D:\rsc-mining\lib\socialChain.ts`. | Cifrar el cuerpo de los mensajes P2P (X25519 + ChaCha20-Poly1305 / AES-GCM) para que el nodo solo vea ciphertext real. |
| Contrato `rsc-p2p-escrow` | No existe en `rsc_chain` (hay una referencia previa en Solidity en `D:\escrow-p2p`). | Escribirlo en Rust/CosmWasm y compilarlo a `.wasm`. |
| Herramienta de despliegue de contratos | No existe fuera de tests. | Binario/script en `rsc_chain` para hacer `StoreCode` + `Instantiate` contra el RPC del nodo. |
| `rsc_getP2pOrders` en el nodo | `rsc-mining` ya lo llama (`lib/chainWallet.ts`), pero el nodo devuelve método inexistente. | Opcional: implementarlo como atajo sobre `TradesByAccount` del contrato, o consultar directo con `rsc_queryContract`. |
| Firma de contratos en `rsc-mining` | `lib/chainTransfer.ts` solo firma `Transfer` (`0x02`). | Crear `lib/chainContract.ts` para firmar `Contract` (`0x04`). |
| Vista **Wallet → P2P** (`D:\rsc-mining\screens\WalletScreen.tsx`) | Maqueta: el botón P2P y las pestañas Comprar/Vender llaman `soon()`. | Conectar ofertas reales, creación de anuncio, toma de oferta, pantalla de trade activo, chat/datos de pago y liberación/disputa. |

## 3. Arquitectura (solo `rsc-mining` + `rsc_chain`)

```mermaid
flowchart LR
  subgraph App["rsc-mining (Wallet → P2P)"]
    UI[Vista P2P en WalletScreen]
    Sign[chainContract.ts ed25519]
    DM[Mensajes P2P cifrados X25519]
  end
  subgraph Node["Nodo rsc_chain"]
    RPC[JSON-RPC]
    CW[Contrato rsc-p2p-escrow]
    Mail[Buzón social + media]
  end
  UI --> Sign -->|rsc_sendTransaction 0x04| RPC --> CW
  UI -->|rsc_queryContract| RPC --> CW
  UI --> DM -->|rsc_putSocialMail / getSocialMailbox| RPC --> Mail
```

No hace falta indexador externo ni base de datos aparte: el contrato mantiene índices paginados de anuncios abiertos y de trades por cuenta.

## 4. Contrato `rsc-p2p-escrow` (CosmWasm)

### 4.1 Estado on-chain

```rust
struct Config {
    admin: Addr,
    pending_admin: Option<Addr>,
    arbiter: Addr,                // cuenta o contrato multisig que resuelve disputas
    arbiter_enc_pubkey: [u8; 32], // X25519 para recibir pruebas cifradas en disputa
    treasury: Addr,               // recibe comisiones
    fixed_fee: Uint128,           // areesk cobrados solo cuando el comprador recibe REESK
    min_trade: Uint128,           // areesk
    max_trade: Uint128,           // areesk
    payment_window_secs: u64,     // ej. 1800 (30 min) para marcar pagado
    dispute_after_secs: u64,      // ej. 900 (15 min) tras marcar pagado para abrir disputa
    max_open_trades_per_buyer: u32,
    paused: bool,
}

struct SellAd {
    id: u64,
    seller: Addr,
    seller_enc_pubkey: [u8; 32],  // X25519 del vendedor para el canal privado
    available: Uint128,           // areesk libres para tomar
    reserved: Uint128,            // areesk bloqueados en trades activos
    min_take: Uint128,            // areesk mínimo por trade
    max_take: Uint128,            // areesk máximo por trade
    fiat_currency: String,        // "BRL", "USD", "ARS", etc. (3–5 chars)
    unit_price_minor: u64,        // precio de 1 REESK en centavos (ej. 502 = 5,02 BRL)
    payment_methods: Vec<String>, // ej. ["pix", "mp", "ted"] (códigos cortos, sin datos personales)
    terms: String,                // nota pública opcional (máx. 160 chars)
    open: bool,
    created_at: Timestamp,
}

struct Trade {
    id: u64,
    ad_id: Option<u64>,
    seller: Addr,
    buyer: Addr,
    seller_enc_pubkey: [u8; 32],
    buyer_enc_pubkey: [u8; 32],
    amount: Uint128,              // areesk en custodia
    fee: Uint128,                 // copia de fixed_fee al abrir el trade
    fiat_currency: String,
    unit_price_minor: u64,
    fiat_amount_minor: u128,      // calculado al tomar: amount * unit_price_minor / 10^18
    payment_method: String,
    status: Status,               // Funded | Paid | Disputed | Released | Refunded | Cancelled
    created_at: Timestamp,
    pay_deadline: Timestamp,
    paid_at: Option<Timestamp>,
}

struct TraderStats {
    completed_trades: u64,
    disputed_trades: u64,
    volume_areesk: Uint128,
}
```

### 4.2 Mensajes de ejecución

| Mensaje | Quién firma | Fondos adjuntos | Qué hace |
| --- | --- | --- | --- |
| `CreateSellAd { seller_enc_pubkey, min_take, max_take, fiat_currency, unit_price_minor, payment_methods, terms }` | Vendedor | REESK a vender (`areesk`) | Crea anuncio abierto con `available = funds`. |
| `UpdateSellAd { ad_id, unit_price_minor?, min_take?, max_take?, payment_methods?, terms? }` | Vendedor | No | Ajusta condiciones para futuros trades (no afecta los ya abiertos). |
| `TopUpAd { ad_id }` | Vendedor | REESK extra | Suma a `available`. |
| `WithdrawAd { ad_id, amount }` | Vendedor | No | Retira de `available`. Nunca toca `reserved`. |
| `CloseAd { ad_id }` | Vendedor | No | Devuelve todo `available` y cierra el anuncio. Los trades activos siguen hasta terminar. |
| `TakeSellAd { ad_id, amount, payment_method, buyer_enc_pubkey }` | Comprador | No | Pasa `amount` de `available` a `reserved` y crea un `Trade` en `Funded` con vencimiento `ahora + payment_window_secs`. |
| `CancelTrade { trade_id }` | Comprador | No | Solo en `Funded`. Devuelve `amount` al anuncio (o al vendedor si cerró). |
| `MarkPaid { trade_id }` | Comprador | No | `Funded → Paid` antes de `pay_deadline`. Congela la expiración: ya no puede vencer solo. |
| `Release { trade_id }` | Vendedor | No | `Paid → Released` (también permitido desde `Funded`). Envía `amount - fee` al comprador, `fee` a `treasury` y suma reputación en `TraderStats`. |
| `Expire { trade_id }` | Cualquiera | No | Solo `Funded` con `ahora >= pay_deadline`. Devuelve `amount` al anuncio o al vendedor. Si un anuncio tiene saldo vencido, la misma app puede disparar `Expire` al abrirlo. |
| `OpenDispute { trade_id }` | Comprador o vendedor | No | Solo `Paid` cuando `ahora >= paid_at + dispute_after_secs`. Pasa a `Disputed`. |
| `ResolveDispute { trade_id, buyer_bps }` | Árbitro | No | Reparte `amount` entre comprador y vendedor (`0..=10000` bps). Comisión solo sobre la parte del comprador. |
| `UpdateConfig`, `Pause`, `Unpause`, `ProposeAdmin`, `AcceptAdmin` | Admin | No | Configuración. Con `paused = true` solo se bloquean entradas nuevas; retiros, liberaciones, expiraciones y resoluciones siguen activos. |

### 4.3 Consultas (`rsc_queryContract`)

- `Config {}` → parámetros actuales.
- `Ad { ad_id }` → un anuncio.
- `Ads { fiat_currency?, payment_method?, start_after?, limit? }` → libro público de anuncios abiertos + `TraderStats` de cada vendedor.
- `Trade { trade_id }` → detalle de un trade.
- `TradesByAccount { account, role?, include_closed?, start_after?, limit? }` → trades activos e históricos del usuario.
- `TraderStats { account }` → operaciones completadas, disputas y volumen.

## 5. Canal privado de pago y comprobante (sobre el buzón del nodo)

Cuando existe un `Trade` activo (`trade_id`):

1. La app deriva una clave compartida X25519 entre `seller_enc_pubkey` y `buyer_enc_pubkey` (la semilla X25519 se deriva con HKDF desde la `signing_key` local de la wallet, sin pedir otra frase semilla al usuario).
2. El vendedor guarda en su teléfono sus datos de cobro (ej. clave Pix / alias / banco) y, en cuanto detecta un trade nuevo (o al crear el anuncio dejando una plantilla local), la app envía automáticamente un sobre `rsc_putSocialMail` cifrado al comprador con `{ kind: "p2p_payment_info", trade_id, method, details }`.
3. Comprador y vendedor chatean y adjuntan captura del comprobante (`rsc_putSocialMedia` cifrado antes de subir, referenciado por hash en el mensaje) dentro de la misma vista del trade.
4. Si alguien abre disputa, la app reenvía el historial y el comprobante cifrados con `arbiter_enc_pubkey` al buzón del árbitro.

## 6. Cambios en `rsc-mining` (Wallet → P2P)

1. **`lib/chainContract.ts`**: serializa y firma transacciones `TransactionPayload::Contract` (`0x04`) con `@noble/ed25519`, reutilizando la sesión de `lib/chainWallet.ts`:
   ```text
   body = u32be(1) || sender[32] || u64be(nonce) || 0x04 || u32be(call.len) || call
   call = 0x01 || u64be(gas_limit) || 0x03 || contract[32] || u128be(funds) || u32be(msg.len) || msg_utf8
   ```
2. **`lib/p2pEscrow.ts`**: funciones tipadas de lectura (`listAds`, `getMyTrades`, `getTrade`, `getTraderStats`) vía `rsc_queryContract`, de escritura (`createSellAd`, `takeSellAd`, `markPaid`, `releaseTrade`, `cancelTrade`, `expireTrade`, `openDispute`) y de mensajería cifrada del trade.
3. **`screens/WalletScreen.tsx` (vista `p2p`)**:
   - Quitar `soon()` del botón **P2P** de la home de Wallet (`setView('p2p')`).
   - **Pestaña Comprar:** filtros de moneda/método/monto, tarjetas de anuncios abiertos con precio, límites y reputación del vendedor, y botón **Comprar** que abre el modal de monto y ejecuta `TakeSellAd`.
   - **Pestaña Vender:** formulario para publicar anuncio bloqueando REESK (`CreateSellAd`) y lista de mis anuncios para recargar, retirar o cerrar.
   - **Pestaña Mis órdenes:** trades activos con cuenta regresiva, datos de pago descifrados, chat + adjunto de comprobante, botón **Ya pagué** (comprador), **Liberar REESK** (vendedor) y **Abrir disputa**.
   - Ajustar el texto de subtítulo a REESK en V1 (o sumar USDT más adelante si se habilita en contratos).

## 7. Orden de implementación

1. **Contrato `contracts/rsc-p2p-escrow`** en `rsc_chain` + tests completos de flujos, permisos, plazos e invariantes de saldo contra `ContractEngine`.
2. **CLI/script de despliegue** (`StoreCode` + `Instantiate`) y prueba real levantando el nodo local/testnet, guardando la dirección del contrato.
3. **Opcional en `network/node`:** conectar `rsc_getP2pOrders` al contrato configurado para que `chainView.ts` también reciba las órdenes sin cambios extra.
4. **`chainContract.ts` + `p2pEscrow.ts` + UI de `WalletScreen.tsx`** en `rsc-mining`, con mensajería cifrada sobre `rsc_putSocialMail`.
5. Prueba de punta a punta con dos wallets (vendedor publica → comprador toma → datos Pix cifrados → comprador marca pagado → vendedor libera → comprador recibe REESK).
