// Fixtures for quickview-latency.mjs, built with the app's own sample builders (real PDF, DOCX, PPTX, XLSX).
// Run from the repo root: node --experimental-strip-types tests/perf/make-fixtures.mts <out dir>
import { mkdirSync, writeFileSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  buildRealMultipagePdfBytes,
  buildRealDocxBytes,
  buildRealPptxBytes,
  buildRealXlsxBytes,
} from '../../apps/web/src/services/sampleFixtures.ts';

const out = process.argv[2];
mkdirSync(out, { recursive: true });
const pages = Array.from({ length: 40 }, (_, i) => ({
  title: `Page ${i + 1}`,
  lines: Array.from({ length: 30 }, (_, j) => `Line ${j + 1} of page ${i + 1}: the quick brown fox jumps over the lazy dog.`),
}));
writeFileSync(join(out, 'report.pdf'), buildRealMultipagePdfBytes(pages));
writeFileSync(join(out, 'letter.docx'), await buildRealDocxBytes());
writeFileSync(join(out, 'deck.pptx'), await buildRealPptxBytes());
writeFileSync(join(out, 'sheet.xlsx'), buildRealXlsxBytes());
const rows = ['id,name,city,amount'];
for (let i = 1; i <= 20000; i++) rows.push(`${i},Name ${i},City ${i % 97},${(i * 13.37).toFixed(2)}`);
writeFileSync(join(out, 'big.csv'), rows.join('\n'));
writeFileSync(join(out, 'code.ts'), readFileSync(new URL('../../packages/viewer-adapters/src/index.ts', import.meta.url)));
writeFileSync(join(out, 'logo.png'), readFileSync(new URL('../../docs/assets/logo.png', import.meta.url)));
console.log('fixtures in', out);
