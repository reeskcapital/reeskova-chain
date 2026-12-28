/** Wallet creada en este navegador. La frase y la clave no se envían al nodo. */
const RscWalletLocal = (() => {
  const te = new TextEncoder();

  function hex(bytes) {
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

  async function words() {
    if (typeof process !== "undefined" && process.versions && process.versions.node) {
      const fs = await import("node:fs");
      const path = await import("node:path");
      const text = fs.readFileSync(path.join(__dirname, "bip39-english.txt"), "utf8");
      return text.split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
    }
    const response = await fetch("bip39-english.txt");
    if (!response.ok) throw new Error("no se pudo leer la lista de palabras");
    const text = await response.text();
    return text.split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
  }

  function phraseFromEntropy(entropy, list) {
    if (list.length !== 2048 || entropy.length !== 16) throw new Error("entropía inválida");
    return sha256(entropy).then((digest) => {
      const checksum = digest[0] >> 4;
      const indices = [];
      let acc = 0;
      let bits = 0;
      const pieces = [...entropy, checksum << 4];
      const widths = [...entropy].map(() => 8).concat([4]);
      for (let i = 0; i < pieces.length; i++) {
        acc = (acc << widths[i]) | (pieces[i] >> (8 - widths[i]));
        bits += widths[i];
        while (bits >= 11) {
          const shift = bits - 11;
          indices.push((acc >> shift) & 0x7ff);
          acc &= shift === 0 ? 0 : (1 << shift) - 1;
          bits -= 11;
        }
      }
      if (indices.length !== 12 || bits !== 0) throw new Error("frase inválida");
      return indices.map((index) => list[index]).join(" ");
    });
  }

  async function seedFromPhrase(phrase) {
    const material = await crypto.subtle.importKey("raw", te.encode(phrase), "PBKDF2", false, ["deriveBits"]);
    const bits = await crypto.subtle.deriveBits(
      { name: "PBKDF2", hash: "SHA-512", salt: te.encode("mnemonic"), iterations: 2048 },
      material,
      512,
    );
    return new Uint8Array(bits);
  }

  function domainPayload(domain, data) {
    const out = new Uint8Array(3 + 2 + 1 + data.length);
    out.set(te.encode("RSC"), 0);
    out[3] = 1;
    out[4] = 0;
    out[5] = domain;
    out.set(data, 6);
    return out;
  }

  function nodeCrypto() {
    if (typeof process === "undefined" || !process.versions || !process.versions.node) return null;
    return require("node:crypto");
  }

  function nodePrivate(seed) {
    const cryptoNode = nodeCrypto();
    const prefix = Uint8Array.of(0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20);
    const key = cryptoNode.createPrivateKey({ key: Buffer.from(concat([prefix, seed])), format: "der", type: "pkcs8" });
    const spki = cryptoNode.createPublicKey(key).export({ type: "spki", format: "der" });
    return { key, publicKey: new Uint8Array(spki.subarray(spki.length - 32)) };
  }

  function pkcs8(seed) {
    const prefix = Uint8Array.of(0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20);
    return concat([prefix, seed]);
  }

  async function identity(seed) {
    let key;
    let raw;
    try {
      try {
        key = await crypto.subtle.importKey("pkcs8", pkcs8(seed), { name: "Ed25519" }, true, ["sign"]);
      } catch (_) {
        key = await crypto.subtle.importKey("raw", seed, { name: "Ed25519" }, true, ["sign"]);
      }
      const jwk = await crypto.subtle.exportKey("jwk", key);
      const padded = jwk.x.replace(/-/g, "+").replace(/_/g, "/");
      raw = Uint8Array.from(atob(padded + "===".slice((padded.length + 3) % 4)), (c) => c.charCodeAt(0));
    } catch (_) {
      if (!nodeCrypto()) throw new Error("este navegador no puede firmar Ed25519");
      const made = nodePrivate(seed);
      key = made.key;
      raw = made.publicKey;
    }
    if (raw.length !== 32) throw new Error("clave pública inválida");
    const keyId = await sha256(domainPayload(0, concat([te.encode("KEY-ID"), raw])));
    const account = await sha256(concat([te.encode("RSC/STATE/ACCOUNT-ID/V1"), keyId]));
    return { key, publicKey: raw, keyId, account };
  }

  async function signDomain(key, domain, message) {
    const payload = domainPayload(domain, message);
    let signature;
    if (typeof CryptoKey !== "undefined" && key instanceof CryptoKey) {
      signature = new Uint8Array(await crypto.subtle.sign({ name: "Ed25519" }, key, payload));
    } else if (nodeCrypto()) {
      signature = new Uint8Array(nodeCrypto().sign(null, Buffer.from(payload), key));
    } else {
      throw new Error("no hay forma de firmar");
    }
    if (signature.length !== 64) throw new Error("firma inválida");
    return signature;
  }

  async function create() {
    const list = await words();
    const entropy = new Uint8Array(16);
    crypto.getRandomValues(entropy);
    const phrase = await phraseFromEntropy(entropy, list);
    const seed = (await seedFromPhrase(phrase)).slice(0, 32);
    const id = await identity(seed);
    const unsigned = concat([
      be(new Uint8Array(4), 1),
      id.account,
      be(new Uint8Array(8), 0),
      Uint8Array.of(0x01),
      id.keyId,
    ]);
    const signature = await signDomain(id.key, 1, unsigned);
    return {
      seed_phrase: phrase,
      signing_key: hex(seed),
      public_key: hex(id.publicKey),
      account_id: hex(id.account),
      address: "rsc" + hex(id.account),
      signed_transaction: hex(concat([unsigned, signature])),
    };
  }

  async function nameClaim(wallet, name) {
    const display = String(name || "").trim().split(/\s+/).join(" ");
    const seed = Uint8Array.from(wallet.signing_key.match(/../g).map((byte) => parseInt(byte, 16)));
    const id = await identity(seed);
    const message = te.encode("RSC/WALLET_NAME/V1\n" + wallet.address + "\n" + display);
    const signature = await signDomain(id.key, 8, message);
    const prefix = te.encode("RSC/WALLET-NAME/V1\n");
    return hex(concat([prefix, signature, id.publicKey, message]));
  }

  return { create, nameClaim };
})();

if (typeof module !== "undefined") module.exports = RscWalletLocal;
