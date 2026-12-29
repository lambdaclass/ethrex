#!/usr/bin/env bash
# Run the upstream Labs model with Node 24+. Keep the original daily fits.
set -euo pipefail
out=${LAB_RESULTS:?}
mkdir -p "$out"
rev=4e91417e3464d4076d142260738878bcf995bddb
base=https://raw.githubusercontent.com/ethpandaops/lab/$rev/src/pages/ethereum/execution/performance/utils
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for name in performance opcode-costs; do
    curl -fsSL "$base/$name.ts" -o "$tmp/$name.ts"
done
(cd "$tmp" && sha256sum -c <<'HASH'
b0789e9d954f15ff73787c1d9c3f3574fa854cd5247d4ee9c0a49999002462f1  opcode-costs.ts
07b41770fc839835dd523d85e6381f0c6aa2d7a69585e8465966e9361d209815  performance.ts
HASH
)
# Only the two pure helpers are needed from the React application's imports.
sed -n '152,155p;163,171p' "$tmp/performance.ts" > "$tmp/model.mts"
tail -n+3 "$tmp/opcode-costs.ts" >> "$tmp/model.mts"
cat >> "$tmp/model.mts" <<'TS'
import { readFileSync } from 'node:fs';
const rows = process.argv.slice(2).flatMap(path => {
  const data = JSON.parse(readFileSync(path, 'utf8'));
  if (data.next_page_token) throw Error('Incomplete data for ' + path);
  return data.fct_opcode_cost_by_el_client_daily;
});
const model = buildOpcodeCostModel(rows);
const [a, b] = ['ethrex', 'nethermind'].map(c => model.clients.find(x => x.client === c));
if (!a || !b || a.daily.length !== process.argv.length - 2 ||
    a.daily.some((d, i) => d.day !== b.daily[i]?.day) || a.daily.length !== b.daily.length)
  throw Error('Missing or unmatched daily fits');
console.log('group,ethrex_ns,ethrex_lo,ethrex_hi,nethermind_ns,nethermind_lo,nethermind_hi,gas_share,estimated_delta_ms_30M');
const costs = model.opcodes.map(({key, gasShare, gasPerOp}, i) => {
  const x = a.ratios[i], y = b.ratios[i];
  return [key, x.nsPerOp, x.nsLo, x.nsHi, y.nsPerOp, y.nsLo, y.nsHi, gasShare,
          30 * gasShare * (x.nsPerOp - y.nsPerOp) / gasPerOp];
});
for (const row of costs.sort((x, y) => y[8] - x[8])) console.log(row.join(','));
TS
files=()
for day in "$@"; do
    [[ $day =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || exit 2
    files+=("$out/$day.json")
    curl -fsSL "https://lab.ethpandaops.io/api/v1/mainnet/fct_opcode_cost_by_el_client_daily?day_start_date_eq=$day&node_class_eq=eip7870-block-builder&page_size=10000" -o "$out/$day.json"
done
node "$tmp/model.mts" "${files[@]}" > "$out/opcodes.csv"
