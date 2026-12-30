const RECENT = 16;
const view = document.getElementById("view");
const stats = document.getElementById("stats");
const network = document.getElementById("network");
const apiNote = document.getElementById("api-note");
document.getElementById("notice").textContent = RscNet.NOTICE;

let drawnKey = "";
let drawing = false;
let redraw = false;
let certified = null;

function rpc(method, params) {
  return RscNet.call(method, params);
}

document.getElementById("search").addEventListener("submit", (event) => {
  event.preventDefault();
  const query = document.getElementById("query").value.trim();
  if (!query) {
    location.hash = "#/";
    return;
  }
  if (/^\d+$/.test(query)) {
    location.hash = "#/block/" + query;
    return;
  }
  location.hash = "#/lookup/" + query.toLowerCase();
});

window.addEventListener("hashchange", () => {
  drawnKey = "";
  draw();
});

function esc(value) {
  return String(value)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function short(value) {
  const text = String(value || "");
  if (text.length <= 22) return text;
  return text.slice(0, 10) + "…" + text.slice(-8);
}

function when(seconds) {
  const date = new Date(Number(seconds) * 1000);
  if (Number.isNaN(date.getTime())) return "—";
  return date.toLocaleString("es");
}

function route() {
  const hash = location.hash || "#/";
  const parts = hash.replace(/^#\/?/, "").split("/").filter(Boolean);
  return { name: parts[0] || "home", id: decodeURIComponent(parts.slice(1).join("/")) };
}

async function draw() {
  if (drawing) {
    redraw = true;
    return;
  }
  drawing = true;
  redraw = false;
  let status;
  let info;
  try {
    [status, info] = await Promise.all([rpc("rsc_getStatus"), rpc("rsc_getNodeInfo")]);
    certified = await RscNet.certifiedFinality();
    apiNote.textContent = "activo " + (RscNet.active() || "—") + " · " + RscNet.endpoints().length + " rpc";
  } catch (error) {
    stats.innerHTML = "";
    view.innerHTML = `<p class="error">${esc(error.message)}</p>`;
    finishDraw();
    return;
  }
  if (info.network_id !== RscNet.TESTNET.network_id || info.chain_id !== RscNet.TESTNET.chain_id) {
    stats.innerHTML = "";
    view.innerHTML = `<p class="error">El RPC no es la public testnet.</p>`;
    finishDraw();
    return;
  }
  network.textContent = info.network_id + " · chain " + info.chain_id + " · altura " + status.latest_height + " · " + (info.currency_symbol || "REESK");
  const current = route();
  const pageKey = current.name === "home"
    ? "home:" + status.latest_height + ":" + (certified ? certified.height : "open")
    : current.name + ":" + current.id;
  const finalLabel = certified ? certified.height : "sin certificado";
  const finalHref = certified ? "#/block/" + certified.height : "";
  stats.innerHTML = [
    stat("Chain", info.chain_id),
    stat("Red", info.network_id),
    stat("Altura", status.latest_height, "#/block/" + status.latest_height),
    stat("Altura finalizada", finalLabel, finalHref),
  ].join("");
  if (pageKey === drawnKey) {
    finishDraw();
    return;
  }
  try {
    if (current.name === "home") await drawHome(status);
    else if (current.name === "block") await drawBlock(current.id);
    else if (current.name === "tx") await drawTx(current.id);
    else if (current.name === "account") await drawAccount(current.id);
    else if (current.name === "lookup") await drawLookup(current.id);
    else view.innerHTML = `<p class="note">Esa página no existe.</p>`;
    const now = route();
    const nowKey = now.name === "home"
      ? "home:" + status.latest_height + ":" + (certified ? certified.height : "open")
      : now.name + ":" + now.id;
    if (nowKey === pageKey) drawnKey = pageKey;
  } catch (error) {
    view.innerHTML = `<p class="error">${esc(error.message)}</p>`;
  }
  finishDraw();
}

function finishDraw() {
  drawing = false;
  if (redraw) draw();
}

function stat(label, value, href) {
  const shown = href
    ? `<a href="${esc(href)}">${esc(value)}</a>`
    : esc(value);
  return `<article class="stat"><span>${esc(label)}</span><strong>${shown}</strong></article>`;
}

async function drawHome(status) {
  const tip = Number(status.latest_height);
  const heights = [];
  for (let height = tip; height >= 0 && heights.length < RECENT; height -= 1) {
    heights.push(height);
  }
  view.innerHTML = `
    <section>
      <h2>Bloques recientes</h2>
      <div class="list">
        ${heights.map((height) => `
          <a class="row" href="#/block/${height}" id="block-${height}">
            <strong>#${height}</strong>
            <span>cargando</span>
            <span></span>
            <span></span>
          </a>
        `).join("") || `<p class="note">Sin bloques.</p>`}
      </div>
    </section>
  `;
  const blocks = await RscNet.batch(heights.map((height) => ({
    method: "rsc_getBlockByHeight",
    params: { height },
  })));
  heights.forEach((height, index) => {
    const block = blocks[index];
    const row = document.getElementById("block-" + height);
    if (!row) return;
    if (!block) {
      row.innerHTML = `<strong>#${height}</strong><span>sin bloque</span><span></span><span></span>`;
      return;
    }
    row.innerHTML = `
      <strong>#${esc(block.height)}</strong>
      <span>${esc(short(block.hash))}</span>
      <span>${esc(when(block.timestamp))}</span>
      <span>${esc((block.transactions || []).length)} tx</span>
    `;
  });
}

async function drawBlock(id) {
  const block = /^\d+$/.test(id)
    ? await rpc("rsc_getBlockByHeight", { height: Number(id) })
    : await rpc("rsc_getBlock", { block_hash: id });
  const final = certified
    && Number(block.height) === certified.height
    && String(block.hash).toLowerCase() === certified.hash
    ? "finalizado con certificado"
    : "no finalizado";
  view.innerHTML = `
    <section>
      <h2>Bloque #${esc(block.height)}</h2>
      <dl class="meta">
        <div><dt>Finalidad</dt><dd>${esc(final)}</dd></div>
        <div><dt>Hash</dt><dd>${esc(block.hash)}</dd></div>
        <div><dt>Padre</dt><dd><a href="#/block/${esc(block.parent_hash)}">${esc(short(block.parent_hash))}</a></dd></div>
        <div><dt>Timestamp</dt><dd>${esc(when(block.timestamp))}</dd></div>
        <div><dt>Tx root</dt><dd>${esc(block.transaction_root)}</dd></div>
      </dl>
      <h3>Transacciones</h3>
      <div class="list">
        ${(block.transactions || []).map((hash) => `
          <a class="row" href="#/tx/${esc(hash)}"><span>${esc(hash)}</span></a>
        `).join("") || `<p class="note">Sin transacciones.</p>`}
      </div>
    </section>
  `;
}

function txState(tx) {
  if (tx.status !== "included" || tx.block_height == null) return tx.status || "no incluida";
  if (certified && Number(tx.block_height) <= certified.height) return "incluida y finalizada";
  return "incluida, sin certificado de finalidad";
}

async function drawTx(id) {
  const tx = await rpc("rsc_getTransaction", { transaction_hash: id });
  view.innerHTML = `
    <section>
      <h2>Transacción</h2>
      <dl class="meta">
        <div><dt>Hash</dt><dd>${esc(tx.hash)}</dd></div>
        <div><dt>Estado</dt><dd>${esc(txState(tx))}</dd></div>
        <div><dt>Bloque</dt><dd>${tx.block_height == null ? "—" : `<a href="#/block/${esc(tx.block_height)}">#${esc(tx.block_height)}</a>`}</dd></div>
        <div><dt>Índice</dt><dd>${esc(tx.index == null ? "—" : tx.index)}</dd></div>
      </dl>
      <pre class="raw">${esc(tx.raw || "")}</pre>
    </section>
  `;
}

async function drawAccount(id) {
  const account = await rpc("rsc_getAccount", { account: id });
  view.innerHTML = `
    <section>
      <h2>Cuenta</h2>
      <dl class="meta">
        <div><dt>ID</dt><dd>${esc(account.account)}</dd></div>
        <div><dt>Balance</dt><dd>${esc(account.balance)}</dd></div>
        <div><dt>Nonce</dt><dd>${esc(account.nonce)}</dd></div>
      </dl>
    </section>
  `;
}

async function drawLookup(id) {
  try {
    await drawBlock(id);
    return;
  } catch (_) {}
  try {
    await drawTx(id);
    return;
  } catch (_) {}
  try {
    await drawAccount(id);
    return;
  } catch (_) {}
  view.innerHTML = `<p class="error">No se encontró ${esc(id)}</p>`;
}

draw();
setInterval(draw, 8000);
