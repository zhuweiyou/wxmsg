const fs = require('fs');
const path = require('path');
const frida = require('frida');

const captureDir = process.env.WXMSG_CAPTURE_DIR || path.join(__dirname, 'captures');
fs.mkdirSync(captureDir, { recursive: true });
const logPath = path.join(captureDir, 'contact_capture.jsonl');
const targetPid = Number(process.env.WXMSG_PID || 22176);
const captureSeconds = Number(process.env.WXMSG_CAPTURE_SECONDS || 120);
let rows = 0;

function append(line) {
  fs.appendFileSync(logPath, line + '\n');
}

(async () => {
  const device = await frida.getLocalDevice();
  const session = await device.attach(targetPid);
  const source = fs.readFileSync(path.join(__dirname, 'capture_contact_hook.js'), 'utf8');
  const script = await session.createScript(source);
  script.message.connect((message) => {
    if (message.type !== 'send') {
      if (message.type === 'error') {
        append(JSON.stringify({ event: 'frida-error', error: message.stack || message.description }));
      }
      return;
    }
    const payload = message.payload;
    if (payload.event === 'row') rows++;
    append(JSON.stringify(payload));
  });
  await script.load();
  append(JSON.stringify({ event: 'attached', pid: targetPid, when: new Date().toISOString() }));
  setTimeout(async () => {
    append(JSON.stringify({ event: 'detach', rows, when: new Date().toISOString() }));
    try { await session.detach(); } catch (_) {}
    process.exit(0);
  }, captureSeconds * 1000);
})().catch((error) => {
  append(JSON.stringify({ event: 'fatal', error: String(error), when: new Date().toISOString() }));
  process.exit(1);
});
