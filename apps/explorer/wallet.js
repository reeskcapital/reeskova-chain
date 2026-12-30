document.getElementById("notice").textContent = RscNet.NOTICE;

const accountEl = document.getElementById("account");
const keyEl = document.getElementById("key");
const balanceEl = document.getElementById("balance");
const stateEl = document.getElementById("send-state");
const apiNote = document.getElementById("api-note");

function hexToBytes(hex) {
  const raw = String(hex).trim().toLowerCase().replace(/^0x/, "").replace(/^rsc/, "");
  if (!/^[0-9a-f]+$/.test(raw) || raw.length % 2) throw new Error("hex inválido");
  const out = new Uint8Array(raw.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(raw.slice(i * 2, i * 2 + 2), 16);
  return out;
}

function bytesToHex(bytes) {
  return [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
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

function be(bytes, value) {
  let rest = BigInt(value);
  for (let i = bytes.length - 1; i >= 0; i--) {
    bytes[i] = Number(rest & 0xffn);
    rest >>= 8n;
  }
  if (rest !== 0n) throw new Error("importe fuera de rango");
  return bytes;
}

async function sha256(bytes) {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
}

async function signedTransfer(seedHex, senderHex, recipientHex, nonce, amount) {
  const seed = hexToBytes(seedHex);
  const sender = hexToBytes(senderHex);
  const recipient = hexToBytes(recipientHex);
  if (seed.length !== 32 || sender.length !== 32 || recipient.length !== 32) {
    throw new Error("la cuenta, la clave y el destino son 32 bytes");
  }
  if (!/^[1-9][0-9]*$/.test(amount)) throw new Error("el importe es un entero mayor que cero");
  const unsigned = concat([
    be(new Uint8Array(4), 1),
    sender,
    be(new Uint8Array(8), nonce),
    Uint8Array.of(0x02),
    recipient,
    be(new Uint8Array(16), amount),
  ]);
  const payload = concat([
    Uint8Array.of(0x52, 0x53, 0x43, 0x01, 0x00, 0x01),
    unsigned,
  ]);
  let key;
  try {
    const prefix = Uint8Array.of(0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20);
    const wrapped = concat([prefix, seed]);
    key = await crypto.subtle.importKey("pkcs8", wrapped, { name: "Ed25519" }, false, ["sign"]);
  } catch (_) {
    key = await crypto.subtle.importKey("raw", seed, { name: "Ed25519" }, false, ["sign"]);
  }
  const signature = new Uint8Array(await crypto.subtle.sign({ name: "Ed25519" }, key, payload));
  if (signature.length !== 64) throw new Error("firma inválida");
  const canonical = concat([unsigned, signature]);
  const hash = await sha256(concat([new TextEncoder().encode("RSC-LEDGER-TX-ID\0"), unsigned]));
  return { raw: bytesToHex(canonical), hash: bytesToHex(hash) };
}

function note(el, text, bad) {
  el.textContent = text;
  el.className = bad ? "error" : "note";
}

function showBalance(text, bad) {
  balanceEl.className = bad ? "error" : "note balance-line";
  balanceEl.textContent = "";
  if (!bad) {
    const img = document.createElement("img");
    img.className = "coin coin-sm";
    img.src = "reesk-logo.png";
    img.alt = "REESK";
    img.width = 28;
    img.height = 28;
    balanceEl.appendChild(img);
  }
  const span = document.createElement("span");
  span.textContent = text;
  balanceEl.appendChild(span);
}

async function showIdentity() {
  const info = await RscNet.call("rsc_getNodeInfo", {});
  document.getElementById("network").textContent =
    info.network_id + " · chain " + info.chain_id + " · moneda " + (info.currency_symbol || "REESK");
  apiNote.textContent = "activo " + (RscNet.active() || "—");
}

document.getElementById("create").addEventListener("click", async () => {
  let phrase = "";
  try {
    const wallet = await RscWalletLocal.create();
    phrase = wallet.seed_phrase;
    accountEl.value = wallet.account_id || "";
    keyEl.value = wallet.signing_key || "";
    note(stateEl, "Wallet creada en este navegador. Frase: " + phrase);
    const opened = await RscNet.call("rsc_createWallet", {
      public_key: wallet.public_key,
      signed_transaction: wallet.signed_transaction,
    });
    accountEl.value = opened.account_id || wallet.account_id || "";
    note(stateEl, "Wallet creada en este navegador. El alta se incluye cuando un bloque la confirme. Frase: " + phrase);
    await loadBalance();
  } catch (error) {
    note(stateEl, phrase ? error.message + ". Frase: " + phrase : error.message, true);
  }
});

async function loadBalance() {
  const account = accountEl.value.trim();
  if (!account) return;
  try {
    const balance = await RscNet.call("rsc_getBalance", { account });
    showBalance("Saldo de prueba: " + balance.balance + " REESK, sin valor monetario");
  } catch (error) {
    showBalance(error.code === -32000 ? "La cuenta todavía no está en el estado." : error.message, true);
  }
}

document.getElementById("refresh").addEventListener("click", () => loadBalance().catch((error) => note(balanceEl, error.message, true)));

document.getElementById("send").addEventListener("click", async () => {
  try {
    await showIdentity();
    const account = await RscNet.call("rsc_getAccount", { account: accountEl.value.trim() });
    const signed = await signedTransfer(
      keyEl.value,
      account.account,
      document.getElementById("to").value,
      account.nonce,
      document.getElementById("amount").value.trim(),
    );
    const submitted = await RscNet.call("rsc_sendTransaction", { signed_transaction: signed.raw });
    if (!submitted || submitted.transaction_hash !== signed.hash) {
      throw new Error("el nodo no devolvió el hash firmado");
    }
    note(stateEl, "Enviada a " + RscNet.active() + ". Hash " + signed.hash + ". Aún no está incluida.");
    await watch(signed.hash);
  } catch (error) {
    note(stateEl, error.message, true);
  }
});

async function watch(hash) {
  for (let attempt = 0; attempt < 8; attempt++) {
    await new Promise((resolve) => setTimeout(resolve, 1500));
    try {
      const tx = await RscNet.call("rsc_getTransaction", { transaction_hash: hash });
      if (tx.status !== "included" || tx.block_height == null) {
        note(stateEl, "El nodo respondió, pero la transacción no figura incluida.");
        continue;
      }
      const finality = await RscNet.certifiedFinality();
      const final = finality && Number(tx.block_height) <= finality.height;
      note(stateEl, "Incluida en el bloque " + tx.block_height + (final ? " y cubierta por certificado." : ". Sin certificado de finalidad todavía."));
      await loadBalance();
      return;
    } catch (error) {
      if (error.code !== -32000) note(stateEl, error.message, true);
    }
  }
  note(stateEl, "Enviada. Ningún nodo la muestra incluida todavía.", true);
}

showIdentity().catch((error) => note(stateEl, error.message, true));
