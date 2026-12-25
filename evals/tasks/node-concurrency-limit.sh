PROMPT='`mapLimit(items, limit, fn)` in `mapLimit.js` should run at most `limit` calls of `fn` at a time, keep results in input order, and reject with the first error without starting any further calls. It currently does none of this reliably. Fix it and make `node --test` pass. Do not add dependencies.'
setup() {
  echo '{ "name": "maplimit", "type": "module", "private": true }' > package.json
  cat > mapLimit.js <<'E'
export async function mapLimit(items, limit, fn) {
  const results = [];
  await Promise.all(items.map(async (item, i) => {
    results.push(await fn(item, i));
  }));
  return results;
}
E
  cat > mapLimit.test.js <<'E'
import test from 'node:test';
import assert from 'node:assert/strict';
import { mapLimit } from './mapLimit.js';

const wait = (ms) => new Promise((r) => setTimeout(r, ms));

test('keeps input order', async () => {
  assert.deepEqual(await mapLimit([30, 10, 20], 3, async (ms) => { await wait(ms); return ms; }), [30, 10, 20]);
});
E
}
solve() { cat > mapLimit.js <<'E'
export async function mapLimit(items, limit, fn) {
  const results = new Array(items.length);
  let next = 0;
  let failed = false;
  const worker = async () => {
    while (!failed && next < items.length) {
      const i = next++;
      try {
        results[i] = await fn(items[i], i);
      } catch (e) {
        failed = true;
        throw e;
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
  return results;
}
E
}
verify() {
  node --test
  cat > "$SCRATCH/check.mjs" <<'E'
import assert from 'node:assert/strict';
const { mapLimit } = await import(process.argv[2]);
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
let now = 0, peak = 0;
const out = await mapLimit([5, 1, 4, 2, 3], 2, async (x, i) => { peak = Math.max(peak, ++now); await wait(x * 5); now--; return [x, i]; });
assert.deepEqual(out, [[5, 0], [1, 1], [4, 2], [2, 3], [3, 4]]);
assert.equal(peak, 2);
let started = 0;
await assert.rejects(mapLimit([1, 2, 3, 4, 5, 6], 2, async (x) => { started++; await wait(5); if (x === 1) throw new Error('first'); await wait(20); }), /first/);
await wait(80);
assert.ok(started <= 3, `started ${started}`);
assert.deepEqual(await mapLimit([], 3, async () => 1), []);
E
  node "$SCRATCH/check.mjs" "$PWD/mapLimit.js"
}
