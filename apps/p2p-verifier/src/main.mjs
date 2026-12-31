#!/usr/bin/env node
import path from 'node:path';
import { CHAINS } from './chains.mjs';
import { loadConfig, rpcsFor } from './config.mjs';
import { EvmChain, httpRpc } from './evm.mjs';
import { makeRsc, signerFromSeed, sleep } from './rsc.mjs';
import { createServer } from './server.mjs';
import { loadOrCreateKey, Store } from './store.mjs';
import { Verifier } from './verifier.mjs';

const cfg = loadConfig();
const seed = loadOrCreateKey(cfg.dataDir);
const signer = signerFromSeed(seed);
seed.fill(0);

if (process.argv[2] === 'address') {
  console.log(`rsc${signer.hex}`);
  process.exit(0);
}

const rsc = makeRsc(cfg.rscRpc);
const chains = new Map(cfg.chains.map((id) => [id, new EvmChain(id, CHAINS[id], rpcsFor(id).map((u) => httpRpc(u)), cfg.quorum)]));
const store = new Store(path.join(cfg.dataDir, 'state.json'), cfg.contract ?? '');
const verifier = new Verifier({ rsc, signer, contract: cfg.contract, chains, store, gas: cfg.gas });

let wake = () => {};
const server = createServer(verifier, { trustProxy: cfg.trustProxy, wake: () => wake() });
server.listen(cfg.port, () => verifier.log(`escuchando en :${cfg.port}, cuenta rsc${signer.hex}`));
for (const sig of ['SIGINT', 'SIGTERM']) process.on(sig, () => process.exit(0));

// Alta de la cuenta en RSC Chain para que pueda recibir saldo.
for (;;) {
  try {
    const info = await rsc.read('rsc_getNodeInfo');
    if (info.network_id !== cfg.networkId) throw new Error(`red inesperada: ${info.network_id}`);
    await rsc.ensureAccount(signer);
    break;
  } catch (err) {
    verifier.problem = 'rsc_unavailable';
    verifier.log(`esperando a RSC Chain: ${err.message}`);
    await sleep(15_000);
  }
}

if (!cfg.contract) {
  verifier.problem = 'no_contract';
  verifier.log(`falta P2P_AUTO_CONTRACT. Desplegá el contrato con --verifier rsc${signer.hex}`);
} else {
  for (;;) {
    try {
      await verifier.tick();
    } catch (err) {
      verifier.problem = verifier.ready ? null : 'rsc_unavailable';
      verifier.log(`ciclo: ${err.message}`);
    }
    await new Promise((resolve) => {
      const timer = setTimeout(resolve, cfg.pollMs);
      wake = () => {
        clearTimeout(timer);
        wake = () => {};
        setTimeout(resolve, 3000);
      };
    });
    wake = () => {};
  }
}
