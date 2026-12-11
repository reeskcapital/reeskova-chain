/** Cliente de la public testnet. Solo muestra lo que un RPC verificado responde. */
const RscNet = (() => {
  const TESTNET = { network_id: "rsc-public", chain_id: "3" };
  const NOTICE = "Public testnet. Estos activos no tienen valor monetario.";
  const SEEDS = location.protocol === "file:"
    ? ["http://127.0.0.1:8545/rpc"]
    : [new URL("/rpc", location.origin).href];
  const COOLDOWN_MS = 8000;
  const endpoints = [];
  const downUntil = new Map();
  const rejectedUntil = new Map();
  const verified = new Map();
  let active = null;
  let seq = 1;

  function normalize(url) {
    const trimmed = String(url || "").trim().replace(/\/+$/, "");
    if (!/^https?:\/\//i.test(trimmed)) return null;
    return /\/rpc$/i.test(trimmed) ? trimmed : trimmed + "/rpc";
  }

  function remember(list) {
    for (const raw of list) {
      const url = normalize(typeof raw === "string" ? raw : raw && raw.url);
      if (url && !endpoints.includes(url)) endpoints.push(url);
    }
  }

  remember(SEEDS);

  async function post(url, body) {
    let response;
    try {
      response = await fetch(url, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      });
    } catch (_) {
      const error = new Error("el RPC no respondió");
      error.transport = true;
      throw error;
    }
    if (response.status === 429) {
      const error = new Error("el RPC limitó las consultas");
      error.transport = true;
      throw error;
    }
    if (!response.ok) {
      const error = new Error("el RPC no respondió");
      error.transport = true;
      throw error;
    }
    return response.json();
  }

  async function once(url, method, params) {
    const body = await post(url, {
      jsonrpc: "2.0",
      id: seq++,
      method,
      params: params || {},
    });
    if (body.error) {
      const error = new Error(body.error.message || "error");
      error.code = body.error.code;
      throw error;
    }
    if (!Object.prototype.hasOwnProperty.call(body, "result")) {
      const error = new Error("respuesta sin resultado");
      error.transport = true;
      throw error;
    }
    return body.result;
  }

  function matches(info, chainId) {
    return info
      && info.network_id === TESTNET.network_id
      && info.chain_id === TESTNET.chain_id
      && chainId === TESTNET.chain_id;
  }

  async function accept(url) {
    const cached = verified.get(url);
    if (cached) return cached;
    const info = await once(url, "rsc_getNodeInfo", {});
    const chainId = await once(url, "rsc_chainId", {});
    if (!matches(info, chainId)) {
      const error = new Error("el RPC no es la public testnet");
      error.identity = true;
      throw error;
    }
    verified.set(url, info);
    return info;
  }

  function order() {
    const now = Date.now();
    const live = [];
    const cooling = [];
    const urls = active ? [active].concat(endpoints.filter((url) => url !== active)) : endpoints.slice();
    for (const url of urls) {
      if ((rejectedUntil.get(url) || 0) > now) continue;
      if ((downUntil.get(url) || 0) > now) cooling.push(url);
      else live.push(url);
    }
    return live.concat(cooling);
  }

  async function call(method, params) {
    let last = new Error("ningún RPC de la testnet respondió");
    for (const url of order()) {
      try {
        await accept(url);
        const result = await once(url, method, params);
        downUntil.delete(url);
        rejectedUntil.delete(url);
        active = url;
        if (method !== "rsc_getRpcEndpoints") {
          once(url, "rsc_getRpcEndpoints", {}).then((listed) => {
            if (Array.isArray(listed)) remember(listed);
          }).catch(() => {});
        }
        return result;
      } catch (error) {
        last = error;
        if (error.code === -32000) throw error;
        if (error.identity) {
          verified.delete(url);
          rejectedUntil.set(url, Date.now() + 60000);
          continue;
        }
        if (error.transport || error.code === -32004) {
          verified.delete(url);
          downUntil.set(url, Date.now() + COOLDOWN_MS);
          continue;
        }
        throw error;
      }
    }
    throw last;
  }

  async function batch(calls) {
    let last = new Error("ningún RPC de la testnet respondió");
    for (const url of order()) {
      try {
        await accept(url);
        const ids = calls.map(() => seq++);
        const body = await post(url, calls.map((item, index) => ({
          jsonrpc: "2.0",
          id: ids[index],
          method: item.method,
          params: item.params || {},
        })));
        const rows = Array.isArray(body) ? body : [body];
        const byId = new Map(rows.map((row) => [row && row.id, row]));
        active = url;
        downUntil.delete(url);
        return ids.map((id) => {
          const row = byId.get(id);
          if (!row || row.error) return null;
          return row.result;
        });
      } catch (error) {
        last = error;
        if (error.transport) {
          verified.delete(url);
          downUntil.set(url, Date.now() + COOLDOWN_MS);
          continue;
        }
        throw error;
      }
    }
    throw last;
  }

  async function certifiedFinality() {
    let finality;
    try {
      finality = await call("rsc_getFinality", {});
    } catch (_) {
      return null;
    }
    const prepare = String(finality.prepare || "");
    const precommit = String(finality.precommit || "");
    const commit = String(finality.commit || "");
    const hex = /^[0-9a-f]+$/i;
    if (![prepare, precommit, commit].every((value) => value.length >= 2 && value.length % 2 === 0 && hex.test(value))) {
      return null;
    }
    if (typeof finality.finalized_height !== "number" || !finality.finalized_hash) return null;
    let block;
    try {
      block = await call("rsc_getBlockByHeight", { height: finality.finalized_height });
    } catch (_) {
      return null;
    }
    if (!block || Number(block.height) !== finality.finalized_height) return null;
    if (String(block.hash).toLowerCase() !== String(finality.finalized_hash).toLowerCase()) return null;
    return {
      height: finality.finalized_height,
      hash: String(block.hash).toLowerCase(),
      epoch: finality.epoch,
      view: finality.view,
    };
  }

  return {
    TESTNET,
    NOTICE,
    call,
    batch,
    certifiedFinality,
    endpoints: () => endpoints.slice(),
    active: () => active,
    identity: () => verified.get(active) || null,
  };
})();
