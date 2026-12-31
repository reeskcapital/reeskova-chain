#!/usr/bin/env node
/**
 * Despliega y administra `rsc-p2p-auto`. Guía: docs/P2P_AUTO.md
 *
 *   node scripts/deploy-p2p-auto.mjs --verifier rsc... --verifier-url https://host/p2p-auto
 *   node scripts/deploy-p2p-auto.mjs --exec '{"set_paused":{"paused":true}}'
 *   node scripts/deploy-p2p-auto.mjs --exec-file accion.json
 *
 * La frase se pide oculta en la terminal.
 */
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';
import zlib from 'node:zlib';
import { ASSETS, CHAINS } from '../apps/p2p-verifier/src/chains.mjs';
import {
  contractAddress, executePayload, GAS_PRICE, instantiatePayload, makeRsc, parseAccount, sha256, signerFromSeed, storeCodePayload,
} from '../apps/p2p-verifier/src/rsc.mjs';
import { readHiddenPhrase, seedFromPhrase } from './deploy-p2p-escrow.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PUBLIC_RPC = 'http://137.184.37.72/rpc';
const OFFICIAL_DEPLOYER = 'c934035665b6a12353d2e182b6b373dd8cfee5a2d88d2533bc86d8888b749267';
const LABEL = 'rsc-p2p-auto';
const WASM = path.join(ROOT, 'contracts', LABEL, 'artifacts', 'rsc_p2p_auto.wasm');
const GAS_STORE = 8_000_000n;
const GAS_INIT = 3_000_000n;
const GAS_EXEC = 1_500_000n;
const ADMIN_ACTIONS = ['update_config', 'set_paused', 'add_asset', 'set_asset_enabled', 'propose_admin', 'accept_admin'];
const FLAGS = ['--verifier', '--verifier-url', '--fund-reesk', '--treasury', '--min-trade-reesk', '--max-trade-reesk', '--fixed-fee-reesk',
  '--payment-window-secs', '--settle-grace-secs', '--exec', '--exec-file', '--rpc', '--expect-address', '--app'];

function parseArgs(argv) {
  const args = {};
  for (let i = 0; i < argv.length; i += 2) {
    if (!FLAGS.includes(argv[i])) throw new Error('Argumento desconocido. No pongas claves ni frases en el comando.');
    if (argv[i + 1] === undefined) throw new Error(`Falta el valor de ${argv[i]}`);
    args[argv[i]] = argv[i + 1];
  }
  return args;
}

const SCALE = 10n ** 18n;
function reesk(text) {
  const m = /^(\d+)(?:[.,](\d{1,18}))?$/.exec(String(text).trim());
  if (!m) throw new Error(`Monto REESK inválido: ${text}`);
  return BigInt(m[1]) * SCALE + BigInt((m[2] ?? '').padEnd(18, '0'));
}
function show(v) {
  const n = BigInt(v);
  const f = (n % SCALE).toString().padStart(18, '0').replace(/0+$/, '');
  return `${n / SCALE}${f ? `.${f}` : ''}`;
}
function int(text, name, min, max) {
  const v = Number(text);
  if (!/^\d+$/.test(text) || v < min || v > max) throw new Error(`${name} debe estar entre ${min} y ${max}`);
  return v;
}

function askConfirm(q) {
  const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
  return new Promise((resolve) => {
    rl.on('close', () => resolve(false));
    rl.on('SIGINT', () => rl.close());
    rl.question(`${q} Escribí "si" para continuar: `, (a) => {
      resolve(['si', 'sí', 's'].includes(a.trim().toLowerCase()));
      rl.close();
    });
  });
}

async function findContract(rsc, creator, checksum) {
  for (let i = 1; i <= 50; i += 1) {
    const address = contractAddress(i);
    const info = await rsc.readOrNull('rsc_getContractInfo', { contract: address });
    if (!info) return null;
    if (info.creator !== creator || info.label !== LABEL) continue;
    if ((await rsc.read('rsc_getCodeInfo', { code_id: info.code_id })).checksum === checksum) return address;
  }
  return null;
}

async function findCode(rsc, checksum) {
  for (let id = 1; id <= 50; id += 1) {
    const code = await rsc.readOrNull('rsc_getCodeInfo', { code_id: id });
    if (!code) return null;
    if (code.checksum === checksum) return id;
  }
  return null;
}

function pinInApp(appDir, values) {
  const file = path.join(appDir, 'lib', 'p2pAutoPin.ts');
  if (!fs.existsSync(file)) return console.log(`No encontré ${file}. Completalo a mano: ${JSON.stringify(values)}`);
  let src = fs.readFileSync(file, 'utf8');
  for (const [k, v] of Object.entries(values)) {
    const re = new RegExp(`(${k}: string = ')[^']*(')`);
    if (!re.test(src)) throw new Error(`No pude actualizar ${k} en ${file}`);
    src = src.replace(re, `$1${v}$2`);
  }
  fs.writeFileSync(file, src);
  console.log(`Datos guardados en ${file}. Llegan a los usuarios con la próxima versión de la app.`);
}

function finish(address, checksum, url, appDir, isPublic) {
  console.log(`\nContrato P2P automático: ${address}`);
  if (!isPublic) return;
  pinInApp(appDir, { P2P_AUTO_CODE_CHECKSUM: checksum, P2P_AUTO_CONTRACT: address, ...(url ? { P2P_AUTO_VERIFIER_URL: url } : {}) });
  console.log('\nEn la droplet, conectá el verificador con este contrato:\n');
  console.log('cd ~/reeskova-chain/deploy/digitalocean');
  console.log("sed -i '/^P2P_AUTO_CONTRACT=/d' .env");
  console.log(`printf '\\nP2P_AUTO_CONTRACT=${address}\\n' >> .env`);
  console.log('docker compose --profile p2p up -d --no-deps --force-recreate p2p-verifier');
}

export async function run(argv, io = {}) {
  const args = parseArgs(argv);
  const rpcUrl = args['--rpc'] ?? PUBLIC_RPC;
  const me = parseAccount(args['--expect-address'] ?? OFFICIAL_DEPLOYER, '--expect-address');
  const isPublic = rpcUrl === PUBLIC_RPC && me === OFFICIAL_DEPLOYER;
  const appDir = args['--app'] ?? 'D:\\rsc-mining';
  const rsc = makeRsc(rpcUrl, { pollMs: io.pollMs ?? 2500, waitMs: io.waitMs ?? 180_000, retries: 5 });

  let url = null;
  if (args['--verifier-url']) {
    url = args['--verifier-url'].replace(/\/+$/, '');
    if (!/^https:\/\/[a-z0-9.-]+(:\d+)?(\/[\w./-]*)?$/i.test(url)) throw new Error('--verifier-url debe ser una dirección https://');
  }
  const execText = args['--exec-file'] ? fs.readFileSync(args['--exec-file'], 'utf8') : args['--exec'];
  let action = null;
  if (execText) {
    action = JSON.parse(execText.replace(/^\uFEFF/, ''));
    const keys = Object.keys(action);
    if (keys.length !== 1 || !ADMIN_ACTIONS.includes(keys[0])) throw new Error(`Acción no admitida. Usá una de: ${ADMIN_ACTIONS.join(', ')}`);
  }

  const raw = fs.readFileSync(WASM);
  const checksum = sha256(raw).toString('hex');
  const info = await rsc.read('rsc_getNodeInfo');
  if (isPublic && (info.network_id !== 'rsc-public' || String(info.chain_id) !== '3')) throw new Error('Red inesperada.');
  const account = await rsc.account(me);
  if (!account) throw new Error(`La cuenta rsc${me} no existe.`);
  const balance = BigInt(account.balance);
  console.log(`Red:    ${info.network_id} (${rpcUrl})\nWallet: rsc${me}\nSaldo:  ${show(balance)} REESK\n`);

  const unlock = async (need) => {
    if (balance < need) throw new Error(`Saldo insuficiente: hacen falta ${show(need)} REESK.`);
    console.log(`\nGasto máximo: ${show(need)} REESK\n`);
    const seed = seedFromPhrase(await (io.promptPhrase ?? readHiddenPhrase)());
    const signer = signerFromSeed(seed);
    seed.fill(0);
    if (signer.hex !== me) throw new Error(`Esa frase es de otra wallet (rsc${signer.hex}). No se envió nada.`);
    if (!(await (io.confirm ?? askConfirm)('¿Enviar a la red?'))) throw new Error('Cancelado. No se envió nada.');
    return signer;
  };

  const existing = await findContract(rsc, me, checksum);
  if (action) {
    // Tras transferir la administración, el creador sigue siendo la wallet original.
    const target = existing ?? (await findContract(rsc, OFFICIAL_DEPLOYER, checksum));
    if (!target) throw new Error('No hay un contrato desplegado.');
    console.log(`Acción sobre ${target}:\n${JSON.stringify(action, null, 2)}`);
    const signer = await unlock(GAS_EXEC * GAS_PRICE);
    const r = await rsc.sendContract(signer, executePayload(GAS_EXEC, target, action));
    console.log(`Confirmado: ${r.tx_hash}`);
    return target;
  }
  if (existing) {
    console.log('El contrato ya está desplegado. No se envía nada.');
    console.log(await rsc.query(existing, { config: {} }));
    finish(existing, checksum, url, appDir, isPublic);
    return existing;
  }

  if (!args['--verifier']) throw new Error('Falta --verifier. Iniciá primero el verificador y copiá su dirección (docs/P2P_AUTO.md).');
  if (isPublic && !url) throw new Error('Falta --verifier-url con la dirección https del verificador.');
  const verifier = parseAccount(args['--verifier'], '--verifier');
  if (verifier === me) throw new Error('El verificador debe ser una cuenta distinta de la administradora.');
  const vAcct = await rsc.account(verifier);
  if (!vAcct) throw new Error('La cuenta del verificador no existe en la red. Iniciá el servicio y esperá un minuto.');
  if (url) {
    const health = await (io.fetchHealth ?? (async (u) => (await fetch(`${u}/api/health`, { signal: AbortSignal.timeout(15_000) })).json()))(url);
    if (health.verifier !== verifier) throw new Error(`${url} responde con otro verificador (${health.verifier}).`);
  }

  const fee = reesk(args['--fixed-fee-reesk'] ?? '0.0000001');
  const min = reesk(args['--min-trade-reesk'] ?? '0.00001');
  const max = reesk(args['--max-trade-reesk'] ?? '50000');
  if (min <= fee || max < min) throw new Error('Límites inválidos: el mínimo debe superar la comisión y no el máximo.');
  const fund = reesk(args['--fund-reesk'] ?? '1');
  const config = {
    admin: me,
    verifier,
    treasury: parseAccount(args['--treasury'] ?? me, '--treasury'),
    fixed_fee: fee.toString(),
    min_trade: min.toString(),
    max_trade: max.toString(),
    payment_window_secs: int(args['--payment-window-secs'] ?? '1200', '--payment-window-secs', 600, 3600),
    settle_grace_secs: int(args['--settle-grace-secs'] ?? '86400', '--settle-grace-secs', 3600, 604800),
    max_open_trades_per_buyer: 3,
    max_open_offers_per_seller: 5,
    assets: ASSETS,
  };
  console.log('Se va a desplegar el P2P automático:');
  console.log(`  Verificador:   rsc${verifier}`);
  console.log(`  Saldo inicial: ${show(fund)} REESK para el verificador`);
  console.log(`  Límites:       ${show(min)} a ${show(max)} REESK, comisión ${show(fee)}`);
  console.log(`  Plazo de pago: ${config.payment_window_secs / 60} min`);
  console.log(`  Monedas:       ${ASSETS.map((a) => `${a.symbol}/${CHAINS[a.chain_id].name}`).join(', ')}`);
  console.log('\nQuien controle la clave del verificador puede liberar los REESK de las operaciones abiertas.');

  let codeId = await findCode(rsc, checksum);
  const signer = await unlock(((codeId ? 0n : GAS_STORE) + GAS_INIT) * GAS_PRICE + fund);
  if (!codeId) {
    const gz = `${WASM}.gz`;
    const packed = fs.existsSync(gz) ? fs.readFileSync(gz) : zlib.gzipSync(raw, { level: 9 });
    if (!zlib.gunzipSync(packed).equals(raw)) throw new Error('El .wasm.gz no corresponde al .wasm');
    console.log('Subiendo el código…');
    codeId = (await rsc.sendContract(signer, storeCodePayload(GAS_STORE, packed))).code_id;
  }
  if (fund > 0n) {
    console.log('Enviando saldo al verificador…');
    await rsc.transfer(signer, verifier, fund);
  }
  console.log('Creando el contrato…');
  const { contract } = await rsc.sendContract(signer, instantiatePayload(GAS_INIT, codeId, LABEL, config));
  finish(contract, checksum, url, appDir, isPublic);
  return contract;
}

if (process.argv[1] && fs.existsSync(process.argv[1]) && fs.realpathSync(process.argv[1]).toLowerCase() === fs.realpathSync(fileURLToPath(import.meta.url)).toLowerCase()) {
  run(process.argv.slice(2)).catch((err) => {
    console.error(`\nError: ${err.message || err}`);
    process.exitCode = 1;
  });
}
