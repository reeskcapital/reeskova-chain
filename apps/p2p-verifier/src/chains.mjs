/**
 * Redes y monedas que el verificador acepta. El contrato puede listar otras,
 * pero el verificador solo atiende las que coinciden exactamente con esta tabla.
 * La app tiene la misma tabla en `lib/p2pAutoChains.ts`.
 */

export const CHAINS = {
  56: {
    name: 'BNB Smart Chain',
    native: 'BNB',
    explorer: 'https://bscscan.com',
    confirmations: 30,
    blockSecs: 0.45,
    logChunk: 500,
    rpcs: ['https://bsc-rpc.publicnode.com', 'https://bsc-dataseed.bnbchain.org', 'https://1rpc.io/bnb', 'https://bsc.drpc.org'],
  },
  1: {
    name: 'Ethereum',
    native: 'ETH',
    explorer: 'https://etherscan.io',
    confirmations: 12,
    blockSecs: 12,
    logChunk: 500,
    rpcs: ['https://ethereum-rpc.publicnode.com', 'https://mainnet.gateway.tenderly.co', 'https://rpc.mevblocker.io'],
  },
  137: {
    name: 'Polygon',
    native: 'POL',
    explorer: 'https://polygonscan.com',
    confirmations: 64,
    blockSecs: 2,
    logChunk: 300,
    rpcs: ['https://polygon-bor-rpc.publicnode.com', 'https://polygon.gateway.tenderly.co', 'https://rpc-mainnet.matic.quiknode.pro'],
  },
  8453: {
    name: 'Base',
    native: 'ETH',
    explorer: 'https://basescan.org',
    confirmations: 60,
    blockSecs: 2,
    logChunk: 300,
    rpcs: ['https://base-rpc.publicnode.com', 'https://base.gateway.tenderly.co', 'https://mainnet.base.org'],
  },
};

const asset = (id, chain_id, token, decimals, symbol) => ({ id, chain_id, token, decimals, symbol });

export const ASSETS = [
  asset('usdt-bsc', 56, '0x55d398326f99059ff775485246999027b3197955', 18, 'USDT'),
  asset('usdc-bsc', 56, '0x8ac76a51cc950d9822d68b83fe1ad97b32cd580d', 18, 'USDC'),
  asset('bnb', 56, null, 18, 'BNB'),
  asset('usdt-eth', 1, '0xdac17f958d2ee523a2206206994597c13d831ec7', 6, 'USDT'),
  asset('usdc-eth', 1, '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48', 6, 'USDC'),
  asset('eth', 1, null, 18, 'ETH'),
  asset('usdt-polygon', 137, '0xc2132d05d31c914a87c6611c10748aeb04b58e8f', 6, 'USDT'),
  asset('usdc-polygon', 137, '0x3c499c542cef5e3811e1192ce70d8cc03d5c3359', 6, 'USDC'),
  asset('pol', 137, null, 18, 'POL'),
  asset('usdc-base', 8453, '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913', 6, 'USDC'),
  asset('eth-base', 8453, null, 18, 'ETH'),
];

/** Devuelve la moneda conocida si la del contrato coincide en todo. */
export function knownAsset(a, table = ASSETS) {
  if (!a) return null;
  return (
    table.find(
      (k) =>
        k.id === a.id &&
        k.chain_id === a.chain_id &&
        k.token === (a.token ?? null) &&
        k.decimals === a.decimals &&
        k.symbol === a.symbol,
    ) ?? null
  );
}
