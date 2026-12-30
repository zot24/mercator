// Optional server-side exporter. Run outside the served dist/ directory.
import { readFile } from 'node:fs/promises';
import { createUsageTracker } from '@flash_board/ai-sdk';
import pg from 'pg';

if (!process.env.DATABASE_URL) throw new Error('Set DATABASE_URL to a read-only connection');
const sources = JSON.parse(await readFile(process.argv[2], 'utf8'));
const storage = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const tracker = createUsageTracker({ storage });
const month = new Date().toISOString().slice(0, 7);
const rows = [];
const seen = new Set();
const valid = n => Number.isSafeInteger(n) && n >= 0;

try {
  for (const { workspace, path, subscription, prices = {} } of sources) {
    if (seen.has(workspace)) throw new Error('Workspace mapped twice');
    seen.add(workspace);
    const groups = new Map();
    for (const { day, model, input, output } of await tracker.rows(workspace)) {
      if (!day.startsWith(month + '-')) continue;
      const group = groups.get(model) ?? { path, subscription, model, tokens: 0, costMicros: 0 };
      group.tokens += input + output;
      if (!valid(group.tokens)) throw new Error('Invalid token total');
      // USD per million tokens equals micro-USD per token. Round once per group.
      if (Object.hasOwn(prices, model)) {
        const rate = prices[model];
        if (![rate.input, rate.output].every(n => Number.isFinite(n) && n >= 0))
          throw new Error('Expected nonnegative input and output rates');
        group.costMicros += input * rate.input + output * rate.output;
      } else {
        group.costMicros = null;
      }
      groups.set(model, group);
    }
    for (const group of groups.values()) {
      if (group.costMicros !== null) {
        group.costMicros = Math.round(group.costMicros);
        if (!valid(group.costMicros)) throw new Error('Invalid cost total');
      }
      rows.push(group);
    }
  }
  console.log(JSON.stringify({ month, rows }));
} finally {
  await storage.end();
}
