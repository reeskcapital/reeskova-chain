document.getElementById("notice").textContent = RscNet.NOTICE;

const $ = (id) => document.getElementById(id);
const GAS_TRANSFER = 2000000;
const GAS_CREATE = 5000000;
const PKCS8_ED25519 = "302e020100300506032b657004220420";
const KIND_LABEL = { fungible: "Fungible", nft: "NFT", rwa: "Regulado" };
const encoder = new TextEncoder();

let factory = null;
let config = null;
let nextAfter = null;
const known = new Map();

function hexToBytes(hex) {
  const raw = String(hex).trim().toLowerCase().replace(/^0x/, "").replace(/^rsc/, "");
  if (!/^[0-9a-f]*$/.test(raw) || raw.length % 2) throw new Error("hex inválido");
  const out = new Uint8Array(raw.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(raw.slice(i * 2, i * 2 + 2), 16);
  return out;
}

function bytesToHex(bytes) {
  return [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function id32(text, what) {
  const bytes = hexToBytes(text);
  if (bytes.length !== 32) throw new Error(what + " debe tener 32 bytes en hex");
  return bytes;
}

function concat(parts) {
  const out = new Uint8Array(parts.reduce((n, part) => n + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }
  return out;
}

function be(size, value) {
  const bytes = new Uint8Array(size);
  let rest = BigInt(value);
  if (rest < 0n) throw new Error("valor negativo");
  for (let i = size - 1; i >= 0; i--) {
    bytes[i] = Number(rest & 0xffn);
    rest >>= 8n;
  }
  if (rest !== 0n) throw new Error("valor fuera de rango");
  return bytes;
}

function base64url(text) {
  const bin = atob(text.replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(bin, (c) => c.charCodeAt(0));
}

async function sha256(bytes) {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
}

function note(el, text, bad) {
  el.textContent = text;
  el.className = bad ? "error" : "note";
}

function integer(text, what) {
  const value = String(text).trim();
  if (!/^(0|[1-9][0-9]*)$/.test(value)) throw new Error(what + " debe ser un entero sin signos");
  return value;
}

/** Clave Ed25519 desde la semilla de 32 bytes, y su clave pública. */
async function signer(seedHex) {
  const seed = id32(seedHex, "la clave de firma");
  const key = await crypto.subtle.importKey(
    "pkcs8",
    concat([hexToBytes(PKCS8_ED25519), seed]),
    { name: "Ed25519" },
    true,
    ["sign"],
  );
  const jwk = await crypto.subtle.exportKey("jwk", key);
  return { key, publicKey: base64url(jwk.x) };
}

/** `ContractCall` Execute: version 1 || gas || 3 || contrato || fondos || len || msg. */
function executeCall(contractHex, msg, funds, gas) {
  const body = encoder.encode(JSON.stringify(msg));
  return concat([
    Uint8Array.of(1),
    be(8, gas),
    Uint8Array.of(3),
    id32(contractHex, "el contrato"),
    be(16, funds),
    be(4, body.length),
    body,
  ]);
}

/** Transacción v2: cuerpo || clave pública || firma, con el sobre de firma de `rsc-crypto`. */
async function signedContractTx(seedHex, senderHex, nonce, call) {
  const { key, publicKey } = await signer(seedHex);
  const unsigned = concat([
    be(4, 2),
    id32(senderHex, "la cuenta"),
    be(8, nonce),
    Uint8Array.of(0x04),
    be(4, call.length),
    call,
  ]);
  const payload = concat([Uint8Array.of(0x52, 0x53, 0x43, 0x01, 0x00, 0x01), unsigned]);
  const signature = new Uint8Array(await crypto.subtle.sign({ name: "Ed25519" }, key, payload));
  if (signature.length !== 64 || publicKey.length !== 32) throw new Error("firma inválida");
  const hash = await sha256(concat([encoder.encode("RSC-LEDGER-TX-ID\0"), unsigned]));
  return { raw: bytesToHex(concat([unsigned, publicKey, signature])), hash: bytesToHex(hash) };
}

function account() {
  return bytesToHex(id32($("account").value, "la cuenta"));
}

async function waitReceipt(hash, stateEl) {
  for (let attempt = 0; attempt < 20; attempt++) {
    await new Promise((resolve) => setTimeout(resolve, 1500));
    try {
      return await RscNet.call("rsc_getContractReceipt", { tx_hash: hash });
    } catch (error) {
      if (error.code !== -32000) throw error;
      note(stateEl, "Enviada. Hash " + hash + ". Esperando a que un bloque la incluya…");
    }
  }
  throw new Error("Enviada, pero ningún nodo muestra su recibo todavía. Hash " + hash);
}

async function submit(contract, msg, funds, gas, stateEl) {
  const sender = account();
  const acct = await RscNet.call("rsc_getAccount", { account: sender });
  const signed = await signedContractTx($("key").value, acct.account, acct.nonce, executeCall(contract, msg, funds, gas));
  const submitted = await RscNet.call("rsc_sendTransaction", { signed_transaction: signed.raw });
  if (!submitted || submitted.transaction_hash !== signed.hash) {
    throw new Error("el nodo no devolvió el hash firmado");
  }
  note(stateEl, "Enviada. Hash " + signed.hash + ". Esperando a que un bloque la incluya…");
  const receipt = await waitReceipt(signed.hash, stateEl);
  if (!receipt.success) throw new Error("La cadena la rechazó: " + (receipt.error || "sin motivo") + ". Comisión cobrada: " + receipt.fee);
  return receipt;
}

function attribute(receipt, key) {
  for (const event of receipt.events || []) {
    for (const pair of event.attributes || []) {
      if (pair[0] === key) return pair[1];
    }
  }
  return null;
}

function cell(row, label, text) {
  const td = document.createElement("td");
  td.dataset.label = label;
  td.textContent = text;
  row.appendChild(td);
  return td;
}

function safeLink(uri) {
  return typeof uri === "string" && /^(https:\/\/|ipfs:\/\/)[^\s]+$/.test(uri);
}

function short(hex) {
  return hex.slice(0, 10) + "…" + hex.slice(-6);
}

function showToken(token) {
  known.set(token.address, token);
  const row = document.createElement("tr");
  cell(row, "#", String(token.id));
  const name = cell(row, "Activo", token.symbol + " · " + token.name);
  if (token.metadata && token.metadata.description) {
    const small = document.createElement("div");
    small.className = "muted";
    small.textContent = token.metadata.description;
    name.appendChild(small);
  }
  cell(row, "Tipo", KIND_LABEL[token.kind] || token.kind);
  cell(row, "Contrato", short(token.address)).title = token.address;
  const doc = cell(row, "Documento", "");
  const meta = token.metadata || {};
  if (meta.document_sha256) {
    const hash = document.createElement("div");
    hash.className = "hash";
    hash.textContent = "sha256 " + meta.document_sha256;
    doc.appendChild(hash);
  }
  if (safeLink(meta.document_uri)) {
    const link = document.createElement("a");
    link.href = meta.document_uri;
    link.rel = "noopener noreferrer";
    link.target = "_blank";
    link.textContent = "ver documento";
    doc.appendChild(link);
  }
  $("registry").appendChild(row);

  const option = document.createElement("option");
  option.value = token.address;
  option.textContent = token.symbol + " (" + (KIND_LABEL[token.kind] || token.kind) + ")";
  $("send-token").appendChild(option);
}

async function loadRegistry() {
  const page = await RscNet.call("rsc_listTokens", nextAfter == null ? {} : { start_after: nextAfter });
  factory = page.factory;
  config = page.config;
  for (const token of page.tokens) showToken(token);
  nextAfter = page.tokens.length ? page.tokens[page.tokens.length - 1].id : nextAfter;
  $("more").hidden = page.tokens.length < 25;
  note($("factory-note"), "Fábrica verificada por el nodo: " + factory + " · " + config.token_count + " activos registrados.");
  const fee = config.creation_fee === "0"
    ? "Tarifa de creación: gratis."
    : "Tarifa de creación: " + config.creation_fee + " areesk, que van a " + config.treasury + ".";
  note($("new-fee"), fee);
  syncSendForm();
}

async function loadBalances() {
  const body = $("balances");
  body.textContent = "";
  let after = null;
  for (let pages = 0; pages < 20; pages++) {
    const page = await RscNet.call("rsc_getTokenBalances", after == null ? { account: account() } : { account: account(), start_after: after });
    for (const item of page.balances) {
      if (item.balance === "0") continue;
      const row = document.createElement("tr");
      cell(row, "Activo", item.symbol + " · " + item.name);
      cell(row, "Saldo", item.kind === "nft" ? item.balance + " piezas: " + (item.nft_ids || []).join(", ") : item.balance);
      const compliance = item.compliance;
      cell(row, "Estado", !compliance ? "—" : compliance.frozen ? "Congelada por el emisor" : compliance.whitelisted ? "Habilitada" : "No habilitada");
      body.appendChild(row);
    }
    if (page.next_start_after == null) break;
    after = page.next_start_after;
  }
  if (!body.children.length) {
    const row = document.createElement("tr");
    cell(row, "Activo", "Esta cuenta no tiene activos del registro.");
    body.appendChild(row);
  }
}

function syncSendForm() {
  const token = known.get($("send-token").value);
  const nft = token && token.kind === "nft";
  $("send-amount-label").firstChild.textContent = nft ? "Id de la pieza" : "Cantidad (unidades mínimas)";
}

function syncCreateForm() {
  const nft = $("new-kind").value === "nft";
  for (const el of document.querySelectorAll(".fungible-only")) el.hidden = nft;
}

let documentHash = null;

$("new-document").addEventListener("change", async () => {
  const file = $("new-document").files[0];
  documentHash = null;
  if (!file) {
    note($("new-hash"), "Sin documento.");
    return;
  }
  const digest = await sha256(new Uint8Array(await file.arrayBuffer()));
  documentHash = bytesToHex(digest);
  note($("new-hash"), "SHA-256 de " + file.name + ": " + documentHash);
});

$("send").addEventListener("click", async () => {
  const stateEl = $("send-state");
  try {
    const token = known.get($("send-token").value);
    if (!token) throw new Error("elige un activo del registro");
    const to = bytesToHex(id32($("send-to").value, "el destino"));
    let msg;
    if (token.kind === "nft") {
      const id = $("send-amount").value.trim();
      if (!id) throw new Error("indica el id de la pieza");
      msg = { transfer_nft: { recipient: to, token_id: id } };
    } else {
      const amount = integer($("send-amount").value, "la cantidad");
      if (amount === "0") throw new Error("la cantidad debe ser mayor que cero");
      if (token.kind === "rwa") {
        const check = await RscNet.call("rsc_queryContract", {
          contract: token.address,
          msg: { can_transfer: { from: account(), recipient: to, amount } },
        });
        if (!check.allowed) throw new Error("El emisor no permite esta transferencia: " + check.reason);
      }
      msg = { transfer: { recipient: to, amount } };
    }
    await submit(token.address, msg, 0, GAS_TRANSFER, stateEl);
    note(stateEl, "Transferencia incluida en la cadena.");
    await loadBalances();
  } catch (error) {
    note(stateEl, error.message, true);
  }
});

$("create").addEventListener("click", async () => {
  const stateEl = $("create-state");
  try {
    if (!factory || !config) throw new Error("todavía no hay una fábrica verificada en esta red");
    const kind = $("new-kind").value;
    const name = $("new-name").value.trim();
    const symbol = $("new-symbol").value.trim();
    const metadata = {};
    const description = $("new-description").value.trim();
    if (description) metadata.description = description;
    if (documentHash) metadata.document_sha256 = documentHash;
    let msg;
    if (kind === "nft") {
      msg = { create_collection: { name, symbol, metadata } };
    } else {
      const decimals = Number(integer($("new-decimals").value, "los decimales"));
      if (decimals > 18) throw new Error("como máximo 18 decimales");
      const supply = integer($("new-supply").value, "el suministro");
      const initial = supply === "0" ? [] : [{ address: account(), amount: supply }];
      msg = kind === "rwa"
        ? { create_rwa_token: { name, symbol, decimals, initial_balances: initial, cap: null, metadata } }
        : { create_token: { name, symbol, decimals, initial_balances: initial, mint: null, metadata } };
    }
    const receipt = await submit(factory, msg, config.creation_fee, GAS_CREATE, stateEl);
    note(stateEl, "Activo creado en " + (attribute(receipt, "token_address") || "la cadena") + ".");
    $("registry").textContent = "";
    $("send-token").textContent = "";
    known.clear();
    nextAfter = null;
    await loadRegistry();
  } catch (error) {
    note(stateEl, error.message, true);
  }
});

$("more").addEventListener("click", () => loadRegistry().catch((error) => note($("factory-note"), error.message, true)));
$("balances-load").addEventListener("click", () => loadBalances().catch((error) => note($("send-state"), error.message, true)));
$("send-token").addEventListener("change", syncSendForm);
$("new-kind").addEventListener("change", syncCreateForm);
syncCreateForm();

RscNet.call("rsc_getNodeInfo", {})
  .then((info) => {
    $("network").textContent = info.network_id + " · chain " + info.chain_id + " · moneda " + (info.currency_symbol || "REESK");
    $("api-note").textContent = "activo " + (RscNet.active() || "—");
    if (info.currency_name || info.currency_symbol) {
      $("currency-name").textContent = (info.currency_name || "Reeskova") + " · " + (info.currency_symbol || "REESK");
    }
    if (typeof info.currency_logo === "string" && /^[a-z0-9._-]+$/i.test(info.currency_logo)) {
      $("currency-logo").src = info.currency_logo;
    }
    if (info.currency_decimals != null) {
      $("currency-note").textContent = "Moneda nativa de Reeskova Chain · " + info.currency_decimals + " decimales.";
    }
  })
  .catch(() => {});

RscNet.call("rsc_getAssets", {})
  .then((assets) => {
    const native = (assets || []).find((asset) => asset.symbol === "REESK");
    if (native && typeof native.logo === "string" && /^[a-z0-9._-]+$/i.test(native.logo)) {
      $("currency-logo").src = native.logo;
    }
  })
  .catch(() => {});

loadRegistry().catch((error) => {
  note($("factory-note"), error.code === -32000
    ? "Esta red todavía no tiene una fábrica de tokens verificada."
    : error.message, true);
});
