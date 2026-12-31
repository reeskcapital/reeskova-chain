import { CHAINS } from './chains.mjs';
import { parseAccount } from './rsc.mjs';

/** `EVM_RPC_56=https://a,https://b` reemplaza los RPC públicos de esa red. */
export function rpcsFor(chainId, env = process.env) {
  const custom = (env[`EVM_RPC_${chainId}`] ?? '').split(',').map((s) => s.trim()).filter(Boolean);
  const list = custom.length ? custom : CHAINS[chainId].rpcs;
  const hosts = new Set();
  for (const u of list) {
    const url = new URL(u);
    if (url.protocol !== 'https:') throw new Error(`EVM_RPC_${chainId}: se requiere https`);
    if (hosts.has(url.host)) throw new Error(`EVM_RPC_${chainId}: ${url.host} está repetido`);
    hosts.add(url.host);
  }
  return list;
}

function int(env, name, def, min, max) {
  const v = env[name] ? Number(env[name]) : def;
  if (!Number.isInteger(v) || v < min || v > max) throw new Error(`${name} debe estar entre ${min} y ${max}`);
  return v;
}

export function loadConfig(env = process.env) {
  const disabled = new Set((env.P2P_DISABLED_CHAINS ?? '').split(',').map((s) => Number(s.trim())).filter(Boolean));
  return {
    rscRpc: env.RSC_RPC_URL || 'http://chain:8544/rpc',
    networkId: env.RSC_NETWORK_ID || 'rsc-public',
    contract: env.P2P_AUTO_CONTRACT ? parseAccount(env.P2P_AUTO_CONTRACT, 'P2P_AUTO_CONTRACT') : null,
    dataDir: env.P2P_DATA_DIR || './data',
    port: int(env, 'PORT', 8787, 1, 65535),
    pollMs: int(env, 'P2P_POLL_SECS', 15, 3, 300) * 1000,
    quorum: int(env, 'P2P_RPC_QUORUM', 2, 2, 5),
    gas: int(env, 'P2P_GAS_LIMIT', 1_500_000, 100_000, 5_000_000),
    chains: Object.keys(CHAINS).map(Number).filter((id) => !disabled.has(id)),
    trustProxy: env.P2P_TRUST_PROXY !== '0',
  };
}
