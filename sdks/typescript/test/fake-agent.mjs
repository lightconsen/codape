// A stand-in for `codape` used by the SDK's own tests: it speaks the frame
// shapes (including the junk a tolerant reader must survive) and echoes back
// every line its host writes, so a test can assert on the responses the SDK
// produced without a Rust binary in the loop.
import readline from 'node:readline';

const send = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);

send({ type: 'system', subtype: 'init', session_id: 'sess_fake', protocol_version: 1, capabilities: { can_use_tool: true, elicitation: true, mod_ui: true } });
send('this line is not json at all');
send(JSON.stringify([1, 2, 3]));
send(JSON.stringify({ unparseable_object_without_type: true }));
send(JSON.stringify({ type: 'from_a_future_version', note: 'unknown kinds are skipped' }));
send({ type: 'assistant', session_id: 'sess_fake', message: { id: 'm1', role: 'assistant', model: 'fake', type: 'message', content: [{ type: 'text', text: 'working' }], stop_reason: null, stop_sequence: null, usage: {} } });
send({ type: 'control_request', request_id: 'r1', request: { subtype: 'can_use_tool', tool_name: 'bash', input: { command: 'ls' }, reason: 'needs approval', allow_session: true } });
send({ type: 'control_request', request_id: 'e1', request: { subtype: 'elicitation', questions: [{ question: 'Which?', header: 'q', options: [{ label: 'A', description: '' }], multi_select: false }] } });
send({ type: 'system', subtype: 'mod_ui', session_id: 'sess_fake', elements: [{ type: 'button', label: 'Go', id: 'go' }] });

const lines = readline.createInterface({ input: process.stdin });
let seen = 0;
lines.on('line', (line) => {
  seen += 1;
  send({ type: 'system', subtype: 'host_line', session_id: 'sess_fake', line });
  if (seen === 3) {
    send({ type: 'result', subtype: 'success', is_error: false, duration_ms: 1, num_turns: 1, session_id: 'sess_fake', result: 'done' });
    // The writer promises one result per turn. A reader must not end twice.
    send({ type: 'result', subtype: 'success', is_error: false, duration_ms: 1, num_turns: 1, session_id: 'sess_fake', result: 'again' });
    process.exit(0);
  }
});
