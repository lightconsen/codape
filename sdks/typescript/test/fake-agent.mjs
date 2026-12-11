/**
 * A stand-in for `codape`, replaying the shared conformance vectors.
 *
 * The vectors live at `sdks/conformance/stream-json-v1.json` and are the same file
 * the Python fixture replays, so "our reader survives the documented junk" is one
 * claim tested twice rather than two claims that can drift apart. It is deliberately
 * hostile in the ways the protocol allows — non-JSON line, JSON array, object with no
 * `type`, a frame kind from a later version, two `result` frames — and it echoes back
 * every line the host writes so a test can assert on what the wrapper produced.
 */
import { readFileSync } from 'node:fs';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';

const path =
  process.argv[2] ?? fileURLToPath(new URL('../../conformance/stream-json-v1.json', import.meta.url));
const vectors = JSON.parse(readFileSync(path, 'utf8'));

const send = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);
const when = (phase) =>
  vectors.outbound.filter((entry) => (entry.when ?? 'open') === phase);

const opening = when('open');
const closing = when('after-writes');
const expectedWrites = vectors.host_writes.length;

for (const entry of opening) send(entry.raw ?? entry);

const lines = readline.createInterface({ input: process.stdin });
let seen = 0;
lines.on('line', (line) => {
  send({ type: 'system', subtype: 'host_line', session_id: 'sess_conformance', line });
  seen += 1;
  if (seen === expectedWrites) {
    // The writer promises one result per turn; the duplicate is the case a
    // reader has to absorb.
    for (const entry of closing) send(entry.raw ?? entry);
    process.exit(0);
  }
});
