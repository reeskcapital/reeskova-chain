/* Página puente que se abre dentro de MetaMask, Trust Wallet u otra wallet EVM. */
(function () {
  'use strict';
  var q = new URLSearchParams(location.search);
  var lang = (q.get('l') || navigator.language || 'en').slice(0, 2);
  var T = {
    es: {
      loading: 'Cargando…', linkTitle: 'Vincular wallet', linkLead: 'Firmá un mensaje para demostrar que esta wallet es tuya. La firma no mueve fondos ni cuesta gas.',
      account: 'Cuenta de RSC Chain', wallet: 'Wallet', linkWarn: 'Continuá solo si abriste esta página desde tu propia app de ReeskOva. Si alguien te envió este enlace, cerralo.',
      linkBtn: 'Conectar y firmar', linked: 'Wallet vinculada. Volvé a la app de ReeskOva.', back: 'Volver a la app',
      noWallet: 'Abrí esta página en el navegador de tu wallet (MetaMask, Trust Wallet u otra).',
      payTitle: 'Pagar operación #', payLead: 'El pago va directo a la wallet del vendedor.', youPay: 'Pagás', network: 'Red', from: 'Desde tu wallet', to: 'Para el vendedor',
      get: 'Recibís en RSC Chain', left: 'Tiempo para pagar', payBtn: 'Pagar con mi wallet',
      payWarn: 'Revisá el monto y el destino en tu wallet antes de confirmar. Un pago no se puede revertir.',
      sending: 'Confirmá en tu wallet…', pending: 'Pago enviado. Esperando que entre en un bloque…', confirming: 'Confirmando el pago', settling: 'Pago confirmado. Liberando tus REESK…',
      released: 'Listo. Tus REESK ya están en tu wallet de RSC Chain.', refunded: 'La operación venció y los REESK volvieron al vendedor.',
      checking: 'Revisando el pago…', viewTx: 'Ver transacción', rejected: 'Ese pago no es válido para esta operación.',
      wrong: 'Cambiá en tu wallet a la cuenta ', wrongNet: 'Cambiá tu wallet a la red ', funds: 'No tenés saldo suficiente en esta red.',
      cancelled: 'Cancelaste la solicitud en tu wallet.', error: 'No se pudo completar. Intentá de nuevo.',
      session_expired: 'El enlace venció. Volvé a la app e intentá de nuevo.', already_linked: 'Este enlace ya se usó.',
      bad_signature: 'Esta wallet no generó una firma compatible. Usá una cuenta común de MetaMask o Trust Wallet.',
      too_late: 'Queda muy poco tiempo para pagar. Esperá a que venza y abrí otra operación.', too_early: 'Esperá unos segundos e intentá de nuevo.',
      unavailable: 'El servicio no está disponible ahora. No pagues todavía.', in_progress: 'Ya hay un pago en curso para esta operación.',
      invalid_proof: 'La wallet de esta operación no está vinculada correctamente.', bad_grant: 'El enlace venció. Abrilo de nuevo desde la app.',
      not_found: 'No encontramos esta operación.', closed: 'La operación ya está cerrada.', open: 'Abrí esta página desde la app de ReeskOva.'
    },
    en: {
      loading: 'Loading…', linkTitle: 'Link wallet', linkLead: 'Sign a message to prove you own this wallet. Signing moves no funds and costs no gas.',
      account: 'RSC Chain account', wallet: 'Wallet', linkWarn: 'Continue only if you opened this page from your own ReeskOva app. If someone sent you this link, close it.',
      linkBtn: 'Connect and sign', linked: 'Wallet linked. Go back to the ReeskOva app.', back: 'Back to the app',
      noWallet: 'Open this page in your wallet browser (MetaMask, Trust Wallet or similar).',
      payTitle: 'Pay trade #', payLead: 'The payment goes straight to the seller’s wallet.', youPay: 'You pay', network: 'Network', from: 'From your wallet', to: 'To the seller',
      get: 'You receive on RSC Chain', left: 'Time left to pay', payBtn: 'Pay with my wallet',
      payWarn: 'Check the amount and recipient in your wallet before confirming. Payments cannot be reversed.',
      sending: 'Confirm in your wallet…', pending: 'Payment sent. Waiting for it to be included in a block…', confirming: 'Confirming payment', settling: 'Payment confirmed. Releasing your REESK…',
      released: 'Done. Your REESK is now in your RSC Chain wallet.', refunded: 'The trade expired and the REESK went back to the seller.',
      checking: 'Checking the payment…', viewTx: 'View transaction', rejected: 'That payment is not valid for this trade.',
      wrong: 'Switch your wallet to account ', wrongNet: 'Switch your wallet to ', funds: 'You do not have enough balance on this network.',
      cancelled: 'You cancelled the request in your wallet.', error: 'Something went wrong. Please try again.',
      session_expired: 'This link expired. Go back to the app and try again.', already_linked: 'This link was already used.',
      bad_signature: 'This wallet did not produce a supported signature. Use a regular MetaMask or Trust Wallet account.',
      too_late: 'Too little time left to pay. Wait for expiry and open a new trade.', too_early: 'Wait a few seconds and try again.',
      unavailable: 'The service is unavailable right now. Do not pay yet.', in_progress: 'A payment for this trade is already in progress.',
      invalid_proof: 'The wallet for this trade is not linked correctly.', bad_grant: 'This link expired. Open it again from the app.',
      not_found: 'Trade not found.', closed: 'This trade is already closed.', open: 'Open this page from the ReeskOva app.'
    },
    pt: {
      loading: 'Carregando…', linkTitle: 'Vincular wallet', linkLead: 'Assine uma mensagem para provar que esta wallet é sua. A assinatura não move fundos nem custa gas.',
      account: 'Conta da RSC Chain', wallet: 'Wallet', linkWarn: 'Continue apenas se você abriu esta página pelo seu próprio app ReeskOva. Se alguém enviou este link, feche-o.',
      linkBtn: 'Conectar e assinar', linked: 'Wallet vinculada. Volte ao app ReeskOva.', back: 'Voltar ao app',
      noWallet: 'Abra esta página no navegador da sua wallet (MetaMask, Trust Wallet ou outra).',
      payTitle: 'Pagar operação #', payLead: 'O pagamento vai direto para a wallet do vendedor.', youPay: 'Você paga', network: 'Rede', from: 'Da sua wallet', to: 'Para o vendedor',
      get: 'Você recebe na RSC Chain', left: 'Tempo para pagar', payBtn: 'Pagar com minha wallet',
      payWarn: 'Confira o valor e o destino na sua wallet antes de confirmar. Um pagamento não pode ser revertido.',
      sending: 'Confirme na sua wallet…', pending: 'Pagamento enviado. Aguardando entrar em um bloco…', confirming: 'Confirmando o pagamento', settling: 'Pagamento confirmado. Liberando seus REESK…',
      released: 'Pronto. Seus REESK já estão na sua wallet da RSC Chain.', refunded: 'A operação expirou e os REESK voltaram ao vendedor.',
      checking: 'Verificando o pagamento…', viewTx: 'Ver transação', rejected: 'Esse pagamento não é válido para esta operação.',
      wrong: 'Troque na sua wallet para a conta ', wrongNet: 'Troque sua wallet para a rede ', funds: 'Saldo insuficiente nesta rede.',
      cancelled: 'Você cancelou a solicitação na wallet.', error: 'Não foi possível concluir. Tente novamente.',
      session_expired: 'O link expirou. Volte ao app e tente novamente.', already_linked: 'Este link já foi usado.',
      bad_signature: 'Esta wallet não gerou uma assinatura compatível. Use uma conta comum da MetaMask ou Trust Wallet.',
      too_late: 'Resta pouco tempo para pagar. Aguarde expirar e abra outra operação.', too_early: 'Aguarde alguns segundos e tente novamente.',
      unavailable: 'O serviço está indisponível agora. Não pague ainda.', in_progress: 'Já existe um pagamento em andamento para esta operação.',
      invalid_proof: 'A wallet desta operação não está vinculada corretamente.', bad_grant: 'O link expirou. Abra novamente pelo app.',
      not_found: 'Operação não encontrada.', closed: 'A operação já foi encerrada.', open: 'Abra esta página pelo app ReeskOva.'
    }
  };
  if (!T[lang]) lang = 'en';
  var t = T[lang];
  document.documentElement.lang = lang;
  var $ = function (id) { return document.getElementById(id); };
  $('back').textContent = t.back;

  function show(id, text) { var e = $(id); e.textContent = text || ''; e.hidden = !text; }
  function msg(text, kind) { show('msg', text); $('msg').className = 'msg ' + (kind || ''); }
  function rows(list) {
    var dl = $('rows'); dl.textContent = '';
    list.forEach(function (r) {
      var d = document.createElement('div'), dt = document.createElement('dt'), dd = document.createElement('dd');
      dt.textContent = r[0]; dd.textContent = r[1]; if (r[2]) dd.className = 'big';
      d.appendChild(dt); d.appendChild(dd); dl.appendChild(d);
    });
  }
  function button(label, fn) { var b = $('go'); b.hidden = !label; b.textContent = label || ''; b.disabled = false; b.onclick = fn || null; }
  function userError(text) { var e = new Error(text); e.user = text; return e; }
  function isCancel(e) { return e && (e.code === 4001 || e.code === 'ACTION_REJECTED' || /reject|denied|cancel/i.test(e.message || '')); }
  function explain(e) { return e.user || (isCancel(e) ? t.cancelled : t[e.code] || t.error); }

  async function api(path, body) {
    var res = await fetch('api/' + path, body ? { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) } : {});
    var data = await res.json().catch(function () { return {}; });
    if (!res.ok) { var e = new Error(data.error || 'error'); e.code = data.error || 'error'; throw e; }
    return data;
  }

  function provider() {
    return new Promise(function (resolve) {
      var found = function () { return window.ethereum || (window.trustwallet && window.trustwallet.ethereum) || window.trustwallet; };
      var tries = 0;
      (function poll() {
        var p = found();
        if (p && p.request) return resolve(p);
        if (++tries > 15) return resolve(null);
        setTimeout(poll, 200);
      })();
    });
  }
  async function needProvider() { var p = await provider(); if (!p) throw userError(t.noWallet); return p; }
  function rpc(p, method, params) { return p.request({ method: method, params: params || [] }); }
  function toHex(s) { return '0x' + Array.from(new TextEncoder().encode(s)).map(function (b) { return b.toString(16).padStart(2, '0'); }).join(''); }
  function word(v) { return v.replace(/^0x/, '').padStart(64, '0'); }
  function fmt(v, dec) {
    var s = BigInt(v).toString().padStart(dec + 1, '0');
    var f = dec ? s.slice(-dec).replace(/0+$/, '') : '';
    return s.slice(0, s.length - dec) + (f ? '.' + f : '');
  }

  async function run(fn) {
    $('go').disabled = true; msg(t.sending);
    try { await fn(); } catch (e) { msg(explain(e), 'err'); $('go').disabled = false; }
  }

  // ---------- vincular ----------
  async function linkFlow(id) {
    $('title').textContent = t.linkTitle; $('lead').textContent = t.linkLead;
    var s = await api('sessions/' + id);
    var done = function (wallet) {
      rows([[t.account, 'rsc' + s.account], [t.wallet, wallet]]);
      show('note', ''); button(''); msg(t.linked, 'ok'); $('back').hidden = false;
    };
    if (s.link) return done(s.link.wallet);
    rows([[t.account, 'rsc' + s.account]]);
    show('note', t.linkWarn);
    button(t.linkBtn, function () {
      run(async function () {
        var p = await needProvider();
        var wallet = String((await rpc(p, 'eth_requestAccounts'))[0]).toLowerCase();
        var text = ['ReeskOva P2P', 'Link this wallet to your RSC Chain account.', 'This signature does not move funds.', '',
          'Contract: ' + s.contract, 'RSC account: rsc' + s.account, 'Wallet: ' + wallet].join('\n');
        var proof = await rpc(p, 'personal_sign', [toHex(text), wallet]);
        await api('sessions/' + id, { wallet: wallet, proof: proof });
        done(wallet);
      });
    });
  }

  // ---------- pagar ----------
  async function switchChain(p, tr) {
    var want = '0x' + tr.chain_id.toString(16);
    var current = async function () { return Number(await rpc(p, 'eth_chainId')); };
    if ((await current()) === tr.chain_id) return;
    try {
      await rpc(p, 'wallet_switchEthereumChain', [{ chainId: want }]);
    } catch (e) {
      if (isCancel(e)) throw e;
      var code = e.code || (e.data && e.data.originalError && e.data.originalError.code);
      if (code === 4902 || /unrecognized|not added|unknown chain/i.test(e.message || '')) {
        await rpc(p, 'wallet_addEthereumChain', [{ chainId: want, chainName: tr.chain.name, nativeCurrency: { name: tr.chain.native, symbol: tr.chain.native, decimals: 18 }, rpcUrls: [tr.chain.rpc], blockExplorerUrls: [tr.chain.explorer] }]);
        await rpc(p, 'wallet_switchEthereumChain', [{ chainId: want }]).catch(function () {});
      } else throw userError(t.wrongNet + tr.chain.name);
    }
    if ((await current()) !== tr.chain_id) throw userError(t.wrongNet + tr.chain.name);
  }

  async function payFlow(id, grant) {
    var key = 'rsc-p2p-paid-' + id;
    var store = {
      get: function () { try { return localStorage.getItem(key); } catch (e) { return null; } },
      set: function (v) { try { if (v) localStorage.setItem(key, v); else localStorage.removeItem(key); } catch (e) {} }
    };
    var tr, skew = 0, busy = false, sent = store.get(), reported = false, errText = '';

    async function report() {
      if (!sent || reported) return;
      try { await api('trades/' + id + '/payment', { grant: grant, tx_hash: sent }); reported = true; }
      catch (e) { if (e.code === 'closed') reported = true; }
    }

    async function pay() {
      busy = true; errText = ''; $('go').disabled = true; msg(t.sending);
      var intent = null;
      try {
        var p = await needProvider();
        tr = await api('trades/' + id);
        if (tr.blocker) { var be = new Error(tr.blocker); be.code = tr.blocker; throw be; }
        var from = String((await rpc(p, 'eth_requestAccounts'))[0]).toLowerCase();
        if (from !== tr.payer) throw userError(t.wrong + tr.payer);
        await switchChain(p, tr);
        var amount = BigInt(tr.pay_amount);
        var bal = tr.asset.token
          ? await rpc(p, 'eth_call', [{ to: tr.asset.token, data: '0x70a08231' + word(tr.payer) }, 'latest'])
          : await rpc(p, 'eth_getBalance', [tr.payer, 'latest']);
        if (BigInt(bal) < amount) throw userError(t.funds);
        intent = (await api('trades/' + id + '/intent', { grant: grant })).intent;
        var tx = tr.asset.token
          ? { from: tr.payer, to: tr.asset.token, value: '0x0', data: '0xa9059cbb' + word(tr.payee) + word(amount.toString(16)) }
          : { from: tr.payer, to: tr.payee, value: '0x' + amount.toString(16) };
        var hash = String(await rpc(p, 'eth_sendTransaction', [tx])).toLowerCase();
        sent = hash; reported = false; store.set(hash);
        await report();
      } catch (e) {
        if (intent && isCancel(e)) await api('trades/' + id + '/cancel', { grant: grant, intent: intent }).catch(function () {});
        errText = explain(e);
      }
      busy = false;
      await refresh();
    }

    function render() {
      if (!tr || busy) return;
      $('title').textContent = t.payTitle + tr.id; $('lead').textContent = t.payLead;
      var pr = tr.progress || {};
      var left = Math.max(0, Math.floor(tr.pay_until - (Date.now() / 1000 + skew)));
      var list = [];
      if (tr.asset) list.push([t.youPay, fmt(tr.pay_amount, tr.asset.decimals) + ' ' + tr.asset.symbol, true]);
      if (tr.chain) list.push([t.network, tr.chain.name]);
      list.push([t.get, fmt(BigInt(tr.amount) - BigInt(tr.fee), 18) + ' REESK'], [t.from, tr.payer], [t.to, tr.payee]);
      var active = ['pending', 'confirming', 'settling', 'settled', 'checking'].indexOf(pr.state) >= 0;
      var canPay = tr.status === 'open' && !active && !sent && !tr.blocker && left > 0;
      if (canPay) list.push([t.left, Math.floor(left / 60) + ':' + String(left % 60).padStart(2, '0')]);
      rows(list);
      var hash = pr.tx_hash || (tr.status === 'open' ? sent : null);
      var a = $('link');
      a.hidden = !(hash && tr.chain);
      if (!a.hidden) { a.href = tr.chain.explorer + '/tx/' + hash; a.textContent = t.viewTx; }
      show('note', canPay ? t.payWarn : '');
      button(canPay ? t.payBtn : '', pay);
      $('back').hidden = canPay;
      if (tr.status === 'released' || pr.state === 'settled') msg(t.released, 'ok');
      else if (tr.status === 'refunded' || pr.state === 'expired') msg(t.refunded, 'err');
      else if (pr.state === 'confirming') msg(t.confirming + ' (' + pr.confirmations + '/' + pr.required + ')');
      else if (active) msg(t[pr.state]);
      else if (sent) msg(t.pending);
      else if (tr.blocker) msg(t[tr.blocker] || t.error, 'err');
      else if (left <= 0) msg(t.too_late, 'err');
      else if (errText) msg(errText, 'err');
      else if (pr.rejected) msg(t.rejected, 'err');
      else msg('');
    }

    async function refresh() {
      try {
        await report();
        tr = await api('trades/' + id);
        skew = tr.now - Date.now() / 1000;
        var pr = tr.progress || {};
        if (sent && reported && (tr.status !== 'open' || (pr.state === 'waiting' && !tr.blocker))) { sent = null; store.set(null); }
        render();
      } catch (e) {
        if (!tr) throw e;
      }
    }

    await refresh();
    setInterval(render, 1000);
    var timer = setInterval(function () {
      if (tr.status !== 'open') return clearInterval(timer);
      if (!busy) refresh();
    }, 5000);
  }

  $('title').textContent = t.loading;
  var s = q.get('s'), id = q.get('t'), g = q.get('g');
  var job;
  if (s && /^[0-9a-f]{32}$/.test(s)) job = linkFlow(s);
  else if (id && /^\d{1,12}$/.test(id) && g) job = payFlow(id, g);
  else { $('title').textContent = ''; job = Promise.reject(userError(t.open)); }
  job.catch(function (e) { if ($('title').textContent === t.loading) $('title').textContent = ''; msg(explain(e), 'err'); $('back').hidden = false; });
})();
