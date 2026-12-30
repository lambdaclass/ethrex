# Live Mainnet Metrics & Benchmarks

Real-time Ethereum Mainnet execution telemetry from [Eth PandaOps Labs](https://lab.ethpandaops.io/) alongside production MPBC validation share, storage & Snap Sync footprint, real-time ZK proving performance, and formal verification coverage.

---

## 1. Live Eth PandaOps Labs `engine_newPayload` Telemetry

Directly queries the public Eth PandaOps Labs Mainnet API (`eip7870-block-builder` cohort, last ~40 minutes of `VALID` Mainnet blocks) from your browser. If the API is unreachable or offline, the dashboard falls back to a clearly labeled reference snapshot.

<style>
.ethrex-dash {
  --em-card-bg: var(--quote-bg, rgba(127, 127, 127, 0.08));
  --em-border: var(--table-border-color, rgba(127, 127, 127, 0.28));
  --em-accent: #047857;
  --em-accent-bar: #10b981;
  --em-accent-soft: rgba(4, 120, 87, 0.14);
  --em-peer: #64748b;
  --em-peer-fast: #2563eb;
  --em-warn: #92400e;
  --em-warn-soft: rgba(146, 64, 14, 0.12);
  font-family: inherit;
  font-size: 1em;
  margin: 1.4rem 0 2.2rem 0;
}
html.coal .ethrex-dash,
html.navy .ethrex-dash,
html.ayu .ethrex-dash {
  --em-accent: #34d399;
  --em-accent-bar: #10b981;
  --em-accent-soft: rgba(52, 211, 153, 0.16);
  --em-peer-fast: #60a5fa;
  --em-warn: #fbbf24;
  --em-warn-soft: rgba(251, 191, 36, 0.14);
}
.ethrex-dash-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 0.75em;
  margin-bottom: 1em;
  padding: 0.75em 1em;
  border: 1px solid var(--em-border);
  border-radius: 10px;
  background: var(--em-card-bg);
}
.ethrex-dash-status-wrap {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.6em;
  font-size: 0.92em;
}
.ethrex-badge {
  display: inline-flex;
  align-items: center;
  gap: 0.35em;
  padding: 0.22em 0.65em;
  border-radius: 999px;
  font-size: 0.84em;
  font-weight: 700;
  border: 1px solid var(--em-border);
}
.ethrex-badge-live {
  background: var(--em-accent-soft);
  border-color: var(--em-accent);
  color: var(--em-accent);
}
.ethrex-badge-fallback {
  background: var(--em-warn-soft);
  border-color: var(--em-warn);
  color: var(--em-warn);
}
.ethrex-btn {
  appearance: none;
  border: 1px solid var(--em-accent);
  background: var(--em-accent-soft);
  color: var(--em-accent);
  font: inherit;
  font-size: 0.88em;
  font-weight: 700;
  padding: 0.42em 0.9em;
  border-radius: 8px;
  cursor: pointer;
}
.ethrex-btn:hover:not(:disabled) {
  background: #047857;
  border-color: #047857;
  color: #ffffff;
}
.ethrex-btn:disabled {
  opacity: 0.55;
  cursor: wait;
}
.ethrex-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
  gap: 1.1em;
}
.ethrex-card {
  border: 1px solid var(--em-border);
  border-radius: 12px;
  padding: 1em 1.1em;
  background: var(--em-card-bg);
  display: flex;
  flex-direction: column;
  gap: 0.85em;
  min-width: 0;
}
.ethrex-card-head {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  justify-content: space-between;
  gap: 0.4em;
  border-bottom: 1px solid var(--em-border);
  padding-bottom: 0.55em;
}
.ethrex-card-title {
  font-size: 1.12em;
  font-weight: 700;
  margin: 0;
}
.ethrex-card-sub {
  font-size: 0.84em;
  opacity: 0.88;
}
.ethrex-kpis {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(105px, 1fr));
  gap: 0.55em;
}
.ethrex-kpi {
  border: 1px solid var(--em-border);
  border-radius: 8px;
  padding: 0.5em 0.65em;
  background: var(--bg, transparent);
}
.ethrex-kpi-label {
  font-size: 0.76em;
  text-transform: uppercase;
  letter-spacing: 0.03em;
  opacity: 0.85;
}
.ethrex-kpi-val {
  font-size: 1.06em;
  font-weight: 700;
  margin-top: 0.14em;
}
.ethrex-kpi-accent {
  color: var(--em-accent);
}
.ethrex-bars {
  display: flex;
  flex-direction: column;
  gap: 0.45em;
}
.ethrex-bar-row {
  display: grid;
  grid-template-columns: 92px 1fr 74px;
  align-items: center;
  gap: 0.5em;
  font-size: 0.88em;
}
.ethrex-bar-label {
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.ethrex-bar-track {
  height: 14px;
  border-radius: 7px;
  background: rgba(127, 127, 127, 0.18);
  overflow: hidden;
}
.ethrex-bar-fill {
  height: 100%;
  border-radius: 7px;
  background: var(--em-peer);
}
.ethrex-bar-fill-ethrex {
  background: var(--em-accent-bar);
}
.ethrex-bar-val {
  text-align: right;
  font-variant-numeric: tabular-nums;
  font-size: 0.86em;
}
.ethrex-spark-box {
  border: 1px solid var(--em-border);
  border-radius: 8px;
  padding: 0.55em 0.65em;
  background: var(--bg, transparent);
}
.ethrex-spark-head {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: center;
  gap: 0.4em;
  font-size: 0.82em;
  margin-bottom: 0.35em;
}
.ethrex-legend {
  display: inline-flex;
  gap: 0.75em;
  align-items: center;
}
.ethrex-legend-item {
  display: inline-flex;
  align-items: center;
  gap: 0.3em;
}
.ethrex-swatch {
  display: inline-block;
  width: 10px;
  height: 3px;
  border-radius: 2px;
}
.ethrex-table-wrap {
  overflow-x: auto;
}
.ethrex-mini-table {
  width: 100%;
  border-collapse: collapse;
  font-size: 0.84em;
  font-variant-numeric: tabular-nums;
}
.ethrex-mini-table th,
.ethrex-mini-table td {
  padding: 0.35em 0.45em;
  border-bottom: 1px solid var(--em-border);
  text-align: right;
  white-space: nowrap;
}
.ethrex-mini-table th:first-child,
.ethrex-mini-table td:first-child,
.ethrex-mini-table th:last-child,
.ethrex-mini-table td:last-child {
  text-align: left;
}
.ethrex-row-hl {
  background: var(--em-accent-soft);
  font-weight: 600;
}
.ethrex-ver-cell {
  max-width: 140px;
  overflow: hidden;
  text-overflow: ellipsis;
  font-family: monospace;
  font-size: 0.82em;
}
.ethrex-static-bars {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(min(100%, 290px), 1fr));
  gap: 1em;
  margin: 1.2rem 0 1.8rem 0;
  font-size: 1em;
}
.ethrex-static-card {
  border: 1px solid var(--table-border-color, rgba(127, 127, 127, 0.28));
  border-radius: 10px;
  padding: 0.9em 1em;
  background: var(--quote-bg, rgba(127, 127, 127, 0.08));
}
.ethrex-static-title {
  font-weight: 700;
  font-size: 0.98em;
  margin-bottom: 0.65em;
}
.ethrex-static-row {
  margin-bottom: 0.55em;
}
.ethrex-static-row:last-child {
  margin-bottom: 0;
}
.ethrex-static-meta {
  display: flex;
  justify-content: space-between;
  font-size: 0.86em;
  margin-bottom: 0.24em;
  gap: 0.5em;
}
.ethrex-static-track {
  height: 12px;
  border-radius: 6px;
  background: rgba(127, 127, 127, 0.18);
  overflow: hidden;
}
.ethrex-static-fill {
  height: 100%;
  border-radius: 6px;
}
</style>

<div id="ethrex-labs-dashboard" class="ethrex-dash">
  <div class="ethrex-dash-toolbar">
    <div class="ethrex-dash-status-wrap">
      <span id="ethrex-labs-badge" class="ethrex-badge">Loading live telemetry...</span>
      <span id="ethrex-labs-meta">Querying Eth PandaOps Labs (eip7870-block-builder)...</span>
    </div>
    <button id="ethrex-labs-refresh" class="ethrex-btn" type="button">Refresh Live Data</button>
  </div>
  <div id="ethrex-labs-grid" class="ethrex-grid">
    <div class="ethrex-card">
      <div class="ethrex-card-head">
        <div class="ethrex-card-title">SIGMA (6c / 32 GiB)</div>
        <div class="ethrex-card-sub">Loading Mainnet slots...</div>
      </div>
    </div>
    <div class="ethrex-card">
      <div class="ethrex-card-head">
        <div class="ethrex-card-title">UTILITY (16c / 64 GiB)</div>
        <div class="ethrex-card-sub">Loading Mainnet slots...</div>
      </div>
    </div>
  </div>
</div>

<noscript>
<p><em>JavaScript is disabled. View live Mainnet <code>engine_newPayload</code> metrics directly on <a href="https://lab.ethpandaops.io/">Eth PandaOps Labs</a>. Reference snapshot (195 matched Mainnet slots, eip7870-block-builder): SIGMA (6c / 32 GiB) ethrex 21.0 ms mean (18 ms p50, 48.7% win/tie) #1 vs Reth 23.3 ms, Nethermind 24.4 ms, Geth 49.8 ms, Besu 55.3 ms; UTILITY (16c / 64 GiB) ethrex 14 ms p50 (tied #1, 40.5% win/tie, 36 ms p95) alongside Nethermind 14 ms p50 and Reth 16 ms p50.</em></p>
</noscript>

<script>
(function () {
  "use strict";
  var LAB_ORIGIN = "https://lab.ethpandaops.io";
  var API_PATH = "/api/v1/mainnet/int_engine_new_payload";
  var WINDOW_SECONDS = 2400;
  var PAGE_SIZE = 2500;
  var MAX_PAGES = 2;
  var FETCH_TIMEOUT_MS = 12000;
  var CLUSTERS = [
    { key: "sigma", prefix: "sigma-mainnet-", title: "SIGMA", spec: "6 cores / 32 GiB RAM (EIP-7870)" },
    { key: "utility", prefix: "utility-mainnet-", title: "UTILITY", spec: "16 cores / 64 GiB RAM (EIP-7870)" }
  ];
  var FALLBACK_SNAPSHOT = {
    sourceLabel: "Reference snapshot (API unreachable)",
    updatedText: "Measured from Eth PandaOps Labs eip7870-block-builder cohort (195 matched Mainnet slots)",
    clusters: {
      sigma: {
        matchedSlots: 195,
        ethrexWinTiePct: 48.7,
        clients: [
          { name: "ethrex", n: 195, mean: 21.0, p50: 18, p95: 46, version: "33.0.0-0e0580fa" },
          { name: "Reth", n: 195, mean: 23.3, p50: 21, p95: 46, version: "2.12.1-20549598" },
          { name: "Nethermind", n: 195, mean: 24.4, p50: 20, p95: 55, version: "2.4.0-preview+bf66b9b0" },
          { name: "Geth", n: 195, mean: 49.8, p50: 44, p95: 94, version: "1.17.12-unstable" },
          { name: "Besu", n: 195, mean: 55.3, p50: 46, p95: 110, version: "26.12-develop" }
        ],
        series: []
      },
      utility: {
        matchedSlots: 195,
        ethrexWinTiePct: 40.5,
        clients: [
          { name: "Reth", n: 195, mean: 18.3, p50: 16, p95: 35, version: "2.12.1-20549598" },
          { name: "ethrex", n: 195, mean: 32.1, p50: 14, p95: 36, version: "33.0.0-0e0580fa" },
          { name: "Nethermind", n: 195, mean: 32.3, p50: 14, p95: 36, version: "2.4.0-preview+bf66b9b0" },
          { name: "Erigon", n: 195, mean: 33.3, p50: 31, p95: 61, version: "3.10.0-dev" },
          { name: "Besu", n: 195, mean: 34.9, p50: 31, p95: 74, version: "26.12-develop" },
          { name: "Geth", n: 195, mean: 41.2, p50: 38, p95: 77, version: "1.17.12-unstable" }
        ],
        series: []
      }
    }
  };
  var inFlight = false;
  function normalizeClientName(raw) {
    var s = String(raw || "").trim();
    var low = s.toLowerCase();
    if (low === "go-ethereum" || low === "geth") return "Geth";
    if (low === "ethrex") return "ethrex";
    if (low === "nethermind") return "Nethermind";
    if (low === "reth") return "Reth";
    if (low === "besu") return "Besu";
    if (low === "erigon") return "Erigon";
    return s || "Unknown";
  }
  function percentile(sorted, p) {
    if (!sorted.length) return 0;
    var idx = Math.min(sorted.length - 1, Math.floor(sorted.length * p));
    return sorted[idx];
  }
  function median(nums) {
    if (!nums.length) return 0;
    var copy = nums.slice().sort(function (a, b) { return a - b; });
    var mid = Math.floor(copy.length / 2);
    return copy.length % 2 ? copy[mid] : (copy[mid - 1] + copy[mid]) / 2;
  }
  function el(tag, className, text) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }
  function svgEl(tag, attrs) {
    var node = document.createElementNS("http://www.w3.org/2000/svg", tag);
    if (attrs) {
      Object.keys(attrs).forEach(function (k) {
        node.setAttribute(k, String(attrs[k]));
      });
    }
    return node;
  }
  function aggregateCluster(rows, prefix) {
    var slotClientMap = Object.create(null);
    var latestVersion = Object.create(null);
    var validObservations = 0;
    for (var i = 0; i < rows.length; i++) {
      var r = rows[i];
      if (!r || typeof r !== "object" || r.status !== "VALID") continue;
      var cname = typeof r.meta_client_name === "string" ? r.meta_client_name : "";
      if (cname.indexOf(prefix) === -1) continue;
      if (typeof r.duration_ms !== "number" || !Number.isFinite(r.duration_ms) || r.duration_ms < 0) continue;
      if (typeof r.slot !== "number" || !Number.isFinite(r.slot) || r.slot < 0) continue;
      if (typeof r.meta_execution_implementation !== "string" || !r.meta_execution_implementation.trim()) continue;
      var dur = r.duration_ms;
      var slot = r.slot;
      var slotTs = (typeof r.slot_start_date_time === "number" && Number.isFinite(r.slot_start_date_time)) ? r.slot_start_date_time : 0;
      var evTs = (typeof r.event_date_time === "number" && Number.isFinite(r.event_date_time)) ? r.event_date_time : slotTs;
      var client = normalizeClientName(r.meta_execution_implementation);
      var ver = typeof r.meta_execution_version === "string" ? r.meta_execution_version : "";
      validObservations++;
      if (!latestVersion[client] || slotTs >= latestVersion[client].ts) {
        latestVersion[client] = { ts: slotTs, ver: ver };
      }
      if (!slotClientMap[slot]) {
        slotClientMap[slot] = { slot: slot, ts: slotTs, byClient: Object.create(null) };
      }
      var prev = slotClientMap[slot].byClient[client];
      if (!prev || evTs >= prev.evTs) {
        slotClientMap[slot].byClient[client] = { dur: dur, evTs: evTs };
      }
    }
    var slots = Object.keys(slotClientMap).map(function (k) { return slotClientMap[k]; });
    slots.sort(function (a, b) { return a.slot - b.slot; });
    var matchedList = [];
    for (var m = 0; m < slots.length; m++) {
      var sEntry = slots[m];
      if (sEntry.byClient.ethrex && Object.keys(sEntry.byClient).length >= 2) {
        matchedList.push(sEntry);
      }
    }
    // Use matched slots (where ethrex and >=1 peer both reported VALID) for apples-to-apples
    // rankings whenever available; fall back to all valid slots only if no matched slots exist.
    var rankingSlots = matchedList.length > 0 ? matchedList : slots;
    var byClient = Object.create(null);
    for (var rs = 0; rs < rankingSlots.length; rs++) {
      var rEntry = rankingSlots[rs];
      var rClients = Object.keys(rEntry.byClient);
      for (var c = 0; c < rClients.length; c++) {
        var name = rClients[c];
        if (!byClient[name]) byClient[name] = [];
        byClient[name].push(rEntry.byClient[name].dur);
      }
    }
    var matchedSlots = matchedList.length;
    var ethrexWinsOrTies = 0;
    var series = [];
    for (var s = 0; s < matchedList.length; s++) {
      var entry = matchedList[s];
      var clientsInSlot = Object.keys(entry.byClient);
      var eDur = entry.byClient.ethrex.dur;
      var peerDurs = [];
      for (var p = 0; p < clientsInSlot.length; p++) {
        var pn = clientsInSlot[p];
        if (pn !== "ethrex") peerDurs.push(entry.byClient[pn].dur);
      }
      var fastestPeer = Math.min.apply(null, peerDurs);
      if (eDur <= fastestPeer) ethrexWinsOrTies++;
      series.push({
        slot: entry.slot,
        ethrex: eDur,
        fastestPeer: fastestPeer,
        cohortMedian: median(peerDurs.concat([eDur]))
      });
    }
    var clientStats = Object.keys(byClient).map(function (name) {
      var arr = byClient[name].slice().sort(function (a, b) { return a - b; });
      var sum = 0;
      for (var j = 0; j < arr.length; j++) sum += arr[j];
      return {
        name: name,
        n: arr.length,
        mean: sum / arr.length,
        p50: percentile(arr, 0.50),
        p95: percentile(arr, 0.95),
        version: latestVersion[name] ? latestVersion[name].ver : ""
      };
    });
    clientStats.sort(function (a, b) { return a.mean - b.mean; });
    var recentSeries = series.length > 60 ? series.slice(series.length - 60) : series;
    return {
      validObservations: validObservations,
      matchedSlots: matchedSlots,
      ethrexWinTiePct: matchedSlots > 0 ? (100 * ethrexWinsOrTies) / matchedSlots : null,
      clients: clientStats,
      series: recentSeries
    };
  }
  function buildSparkline(series) {
    var box = el("div", "ethrex-spark-box");
    var head = el("div", "ethrex-spark-head");
    head.appendChild(el("span", null, "Last " + series.length + " matched Mainnet slots (ms)"));
    var legend = el("span", "ethrex-legend");
    var items = [
      { label: "ethrex", color: "#10b981" },
      { label: "Fastest peer", color: "#3b82f6" },
      { label: "Cohort median", color: "#94a3b8" }
    ];
    items.forEach(function (it) {
      var li = el("span", "ethrex-legend-item");
      var sw = el("span", "ethrex-swatch");
      sw.style.background = it.color;
      li.appendChild(sw);
      li.appendChild(document.createTextNode(it.label));
      legend.appendChild(li);
    });
    head.appendChild(legend);
    box.appendChild(head);
    var W = 420, H = 96, padL = 28, padR = 8, padT = 8, padB = 16;
    var vals = [];
    series.forEach(function (pt) { vals.push(pt.ethrex, pt.fastestPeer, pt.cohortMedian); });
    vals.sort(function (a, b) { return a - b; });
    var yMax = Math.max(20, Math.ceil(percentile(vals, 0.96) / 10) * 10);
    var svg = svgEl("svg", {
      viewBox: "0 0 " + W + " " + H,
      width: "100%",
      height: H,
      role: "img",
      "aria-label": "Recent Mainnet newPayload latency chart"
    });
    [0, Math.round(yMax / 2), yMax].forEach(function (tick) {
      var y = padT + (H - padT - padB) * (1 - tick / yMax);
      svg.appendChild(svgEl("line", {
        x1: padL, y1: y.toFixed(1), x2: W - padR, y2: y.toFixed(1),
        stroke: "currentColor", "stroke-opacity": "0.14", "stroke-width": "1"
      }));
      var txt = svgEl("text", {
        x: padL - 4, y: (y + 3).toFixed(1), "text-anchor": "end",
        fill: "currentColor", "fill-opacity": "0.85", "font-size": "10"
      });
      txt.textContent = String(tick);
      svg.appendChild(txt);
    });
    function makePath(getter, color, width, dash) {
      var d = "";
      var spanX = W - padL - padR;
      var spanY = H - padT - padB;
      for (var i = 0; i < series.length; i++) {
        var x = series.length === 1 ? padL + spanX / 2 : padL + (spanX * i) / (series.length - 1);
        var v = Math.min(yMax, getter(series[i]));
        var y = padT + spanY * (1 - v / yMax);
        d += (i === 0 ? "M" : "L") + x.toFixed(1) + " " + y.toFixed(1) + " ";
      }
      var attrs = { d: d.trim(), fill: "none", stroke: color, "stroke-width": width, "stroke-linejoin": "round" };
      if (dash) attrs["stroke-dasharray"] = dash;
      return svgEl("path", attrs);
    }
    svg.appendChild(makePath(function (p) { return p.cohortMedian; }, "#94a3b8", "1.4", "3 2"));
    svg.appendChild(makePath(function (p) { return p.fastestPeer; }, "#3b82f6", "1.6", null));
    svg.appendChild(makePath(function (p) { return p.ethrex; }, "#10b981", "2.2", null));
    var firstSlot = svgEl("text", { x: padL, y: H - 2, fill: "currentColor", "fill-opacity": "0.85", "font-size": "10" });
    firstSlot.textContent = "slot " + series[0].slot;
    var lastSlot = svgEl("text", { x: W - padR, y: H - 2, "text-anchor": "end", fill: "currentColor", "fill-opacity": "0.85", "font-size": "10" });
    lastSlot.textContent = "slot " + series[series.length - 1].slot;
    svg.appendChild(firstSlot);
    svg.appendChild(lastSlot);
    box.appendChild(svg);
    return box;
  }
  function renderClusterCard(meta, stats) {
    var card = el("div", "ethrex-card");
    var head = el("div", "ethrex-card-head");
    head.appendChild(el("div", "ethrex-card-title", meta.title));
    head.appendChild(el("div", "ethrex-card-sub", meta.spec));
    card.appendChild(head);
    var ethrexRow = null;
    var ethrexRank = null;
    for (var i = 0; i < stats.clients.length; i++) {
      if (stats.clients[i].name === "ethrex") {
        ethrexRow = stats.clients[i];
        ethrexRank = i + 1;
        break;
      }
    }
    var kpis = el("div", "ethrex-kpis");
    function addKpi(label, value, accent) {
      var box = el("div", "ethrex-kpi");
      box.appendChild(el("div", "ethrex-kpi-label", label));
      box.appendChild(el("div", accent ? "ethrex-kpi-val ethrex-kpi-accent" : "ethrex-kpi-val", value));
      kpis.appendChild(box);
    }
    addKpi("ethrex Rank", ethrexRank ? ("#" + ethrexRank + " of " + stats.clients.length) : "N/A", ethrexRank === 1);
    addKpi("ethrex Mean", ethrexRow ? (ethrexRow.mean.toFixed(1) + " ms") : "N/A", true);
    addKpi("ethrex p50 / p95", ethrexRow ? (Math.round(ethrexRow.p50) + " / " + Math.round(ethrexRow.p95) + " ms") : "N/A", false);
    addKpi("Win / Tie %", stats.ethrexWinTiePct !== null ? (stats.ethrexWinTiePct.toFixed(1) + "%") : "N/A", false);
    addKpi("Matched Slots", String(stats.matchedSlots), false);
    card.appendChild(kpis);
    var maxMean = 1;
    stats.clients.forEach(function (c) { if (c.mean > maxMean) maxMean = c.mean; });
    var bars = el("div", "ethrex-bars");
    stats.clients.forEach(function (c) {
      var row = el("div", "ethrex-bar-row");
      var lbl = el("div", "ethrex-bar-label", c.name);
      if (c.name === "ethrex") lbl.style.color = "var(--em-accent)";
      var track = el("div", "ethrex-bar-track");
      var fill = el("div", c.name === "ethrex" ? "ethrex-bar-fill ethrex-bar-fill-ethrex" : "ethrex-bar-fill");
      fill.style.width = Math.max(4, Math.round((c.mean / maxMean) * 100)) + "%";
      track.appendChild(fill);
      var val = el("div", "ethrex-bar-val", c.mean.toFixed(1) + " ms");
      row.appendChild(lbl);
      row.appendChild(track);
      row.appendChild(val);
      bars.appendChild(row);
    });
    card.appendChild(bars);
    if (stats.series && stats.series.length >= 2) {
      card.appendChild(buildSparkline(stats.series));
    }
    var twrap = el("div", "ethrex-table-wrap");
    var tbl = el("table", "ethrex-mini-table");
    var thead = el("thead");
    var hr = el("tr");
    ["Client", "Mean", "p50", "p95", "n", "Build"].forEach(function (h) { hr.appendChild(el("th", null, h)); });
    thead.appendChild(hr);
    tbl.appendChild(thead);
    var tbody = el("tbody");
    stats.clients.forEach(function (c) {
      var tr = el("tr", c.name === "ethrex" ? "ethrex-row-hl" : null);
      tr.appendChild(el("td", null, c.name));
      tr.appendChild(el("td", null, c.mean.toFixed(1) + " ms"));
      tr.appendChild(el("td", null, Math.round(c.p50) + " ms"));
      tr.appendChild(el("td", null, Math.round(c.p95) + " ms"));
      tr.appendChild(el("td", null, String(c.n)));
      var vc = el("td", "ethrex-ver-cell", c.version || "-");
      vc.title = c.version || "";
      tr.appendChild(vc);
      tbody.appendChild(tr);
    });
    tbl.appendChild(tbody);
    twrap.appendChild(tbl);
    card.appendChild(twrap);
    return card;
  }
  function renderState(isLive, badgeText, metaText, clusterData) {
    var badge = document.getElementById("ethrex-labs-badge");
    var meta = document.getElementById("ethrex-labs-meta");
    var grid = document.getElementById("ethrex-labs-grid");
    if (!badge || !meta || !grid) return;
    badge.className = "ethrex-badge " + (isLive ? "ethrex-badge-live" : "ethrex-badge-fallback");
    badge.textContent = badgeText;
    meta.textContent = metaText;
    var cards = CLUSTERS.map(function (c) { return renderClusterCard(c, clusterData[c.key]); });
    grid.replaceChildren.apply(grid, cards);
  }
  async function fetchLiveRows() {
    var since = Math.floor(Date.now() / 1000) - WINDOW_SECONDS;
    var allRows = [];
    var pageToken = null;
    for (var page = 0; page < MAX_PAGES; page++) {
      var url = new URL(API_PATH, LAB_ORIGIN);
      url.searchParams.set("slot_start_date_time_gte", String(since));
      url.searchParams.set("node_class_eq", "eip7870-block-builder");
      url.searchParams.set("page_size", String(PAGE_SIZE));
      if (pageToken) url.searchParams.set("page_token", pageToken);
      var controller = new AbortController();
      var timer = setTimeout(function () { controller.abort(); }, FETCH_TIMEOUT_MS);
      var payload;
      try {
        var resp = await fetch(url.toString(), { signal: controller.signal, headers: { Accept: "application/json" } });
        if (!resp.ok) throw new Error("HTTP " + resp.status);
        payload = await resp.json();
      } finally {
        clearTimeout(timer);
      }
      var batch = Array.isArray(payload.int_engine_new_payload) ? payload.int_engine_new_payload : [];
      allRows = allRows.concat(batch);
      if (!payload.next_page_token) break;
      pageToken = String(payload.next_page_token);
    }
    return allRows;
  }
  async function loadDashboard() {
    if (inFlight) return;
    inFlight = true;
    var btn = document.getElementById("ethrex-labs-refresh");
    var badge = document.getElementById("ethrex-labs-badge");
    if (btn) btn.disabled = true;
    if (badge) {
      badge.className = "ethrex-badge";
      badge.textContent = "Fetching live data...";
    }
    try {
      var rows = await fetchLiveRows();
      var clusterData = {
        sigma: aggregateCluster(rows, "sigma-mainnet-"),
        utility: aggregateCluster(rows, "utility-mainnet-")
      };
      if (!clusterData.sigma.clients.length && !clusterData.utility.clients.length) {
        throw new Error("Empty cohort response");
      }
      var validTotal = clusterData.sigma.validObservations + clusterData.utility.validObservations;
      var updated = new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
      renderState(
        true,
        "Live from Eth PandaOps Labs",
        "Last ~40 min VALID Mainnet blocks (" + validTotal + " cohort observations) · Updated " + updated,
        clusterData
      );
    } catch (_err) {
      renderState(
        false,
        FALLBACK_SNAPSHOT.sourceLabel,
        FALLBACK_SNAPSHOT.updatedText,
        FALLBACK_SNAPSHOT.clusters
      );
    } finally {
      inFlight = false;
      if (btn) btn.disabled = false;
    }
  }
  var refreshBtn = document.getElementById("ethrex-labs-refresh");
  if (refreshBtn) refreshBtn.addEventListener("click", loadDashboard);
  loadDashboard();
})();
</script>

---

## 2. Production Mainnet Validation — MPBC Builder Pipeline

**ethrex validates 100% of MPBC blocks included in Ethereum Mainnet** — representing **~19.3%** of Mainnet blocks over a 24-hour window and **~17.0%** over 30 days.

```mermaid
flowchart LR
    O["Orderflow & Searchers"] --> B["MPBC Block Builders"]
    B --> V["MPBC Validation Cluster (100% ethrex)"]
    V --> R["MEV-Boost Relays & Ethereum Mainnet (~19.3% 24h / ~17.0% 30d)"]
    V -. "Stateless ExecutionWitness" .-> Z["ethrex-guest v2 (Real-Time ZK Proving)"]
```

### Why Block Builders Rely on ethrex
- **Predictable millisecond tail latency (`p95`/`p99`):** Pure-Rust synchronous execution (`LEVM` + Block-STM) with **zero GC pauses** and a wait-free `engine_newPayload` priority fence (`MC-1`/`R1`, bounded by a `200 ms` anti-starvation safety cap) that yields background KZG, `.sflt`, and metrics work during the `~15 ms` payload window.
- **Minimal memory & NVMe footprint:** `EthrexDB v6` runs steady-state in `4–8 GiB` RAM and `171 GiB` disk, leaving host RAM and L3 cache free for builder orderflow and payload assembly.
- **Shared witness & proving stack:** The same execution engine powers `ethrex-guest v2` stateless validation and real-time zkVM proving.

**Live external dashboards & operator docs:**
- [MPBC Live Metrics Dashboard](https://docs.blockspace.forum/mpbc/live-metrics#overview)
- [MPBC Operator Requirements](https://docs.blockspace.forum/mpbc/mpbc-upgrade/#operator-requirements)

---

## 3. Footprint, Cold Snap Sync, Throughput & Real-Time ZK Proving

<div class="ethrex-static-bars">
  <div class="ethrex-static-card">
    <div class="ethrex-static-title">Full Mainnet Disk Footprint (Lower is Better)</div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span><strong>ethrex (EthrexDB v6)</strong></span><span><strong>171 GiB</strong> (6–8× smaller)</span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:12%;background:#10b981;"></div></div>
    </div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span>Typical Mainnet Full Clients</span><span>1,000 – 1,400 GiB</span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:100%;background:#64748b;"></div></div>
    </div>
  </div>
  <div class="ethrex-static-card">
    <div class="ethrex-static-title">Cold Mainnet Snap Sync (EthrexDB v6)</div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span><strong>Total Cold Sync</strong></span><span><strong>49m 48s</strong> (47m 25s activated)</span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:100%;background:#10b981;"></div></div>
    </div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span><strong>Peak Memory (VmHWM)</strong></span><span><strong>4.08 GiB</strong> (4–8 GiB steady RAM)</span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:26%;background:#3b82f6;"></div></div>
    </div>
  </div>
  <div class="ethrex-static-card">
    <div class="ethrex-static-title">Real-Time Mainnet ZK Proving (ethrex-guest v2 / ZisK)</div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span><strong>1× RTX 5090</strong></span><span><strong>~90%</strong> of Mainnet blocks real-time</span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:90%;background:#10b981;"></div></div>
    </div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span><strong>2× RTX 5090s</strong></span><span><strong>100%</strong> of Mainnet blocks real-time</span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:100%;background:#059669;"></div></div>
    </div>
  </div>
  <div class="ethrex-static-card">
    <div class="ethrex-static-title">Execution Throughput Trajectory</div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span><strong>Today (Pre-BAL)</strong></span><span><strong>~2.8 – 3.1 Gigagas/s</strong></span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:31%;background:#10b981;"></div></div>
    </div>
    <div class="ethrex-static-row">
      <div class="ethrex-static-meta"><span><strong>With EIP-7928 BAL</strong></span><span><strong>5 – 10+ Gigagas/s</strong> target</span></div>
      <div class="ethrex-static-track"><div class="ethrex-static-fill" style="width:100%;background:#3b82f6;"></div></div>
    </div>
  </div>
</div>

---

## 4. Formal Verification & Soundness Matrix

ethrex treats consensus and storage correctness as a first-class engineering discipline alongside speed:

| Verification Layer | Coverage & Guarantees | Status |
| --- | --- | --- |
| **Lean 4 Machine-Checked Proofs** | Copy-on-Write (CoW) page-store crash-recovery & durable root-page safety theorems | Shipped |
| **TLA+ Model Checking (`52.2M` states)** | Storage persistence, reorg overlay lifecycle, deep-reorg recovery markers, and Two-DB commit ordering | Shipped |
| **TigerBeetle-Style VOPR + Auto-Shrinker** | Multi-node deterministic simulation with 5-phase delta-shrinking regression corpus & parallel seed sweep runner | Shipped |
| **6-Way Multi-Tx & Invalid-Block `revm` Diff (`P0.G6`)** | Bit-identical parity across Serial LEVM (RocksDB), Serial LEVM (EthrexDB v6), Block-STM, `build_payload`, `guest-program` stateless validation, and independent `revm` oracle | Shipped |
| **Real OS `SIGKILL` Crash Recovery (`P0.G4`)** | Out-of-process `SIGKILL` injection across live commits, checkpoints, and Snap Sync pivot swaps | Shipped |
| **6-Peer RLPx Snap Sync Metamorphic (`P0.G5`)** | Real Snap Sync vs Full Sync bit-identical state root, accounts, storage slots, `CodeSlab` bytecodes, post-snap live blocks, and deep reorgs | Shipped |
| **Bounded Arithmetic & BB-IR/TCO Translation Validation (`P1.G1`)** | Systematic boundary & algebraic verification of `u256_div`, `mulmod`/`addmod`/`sdiv`/`smod`/`exp`/`clz`, and compiled Basic-Block IR peepholes vs un-fused EVM execution | Shipped |

Read the complete verification tracker and bug-finding log:
- [Soundness Roadmap (`soundness/ROADMAP.md`)](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md)
- [Soundness Changelog (`soundness/CHANGELOG.md`)](https://github.com/lambdaclass/ethrex/blob/main/soundness/CHANGELOG.md)
