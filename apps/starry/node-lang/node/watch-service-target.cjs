'use strict';
// The service reports its identity over a private file before accepting requests.
const fs = require('node:fs');
const http = require('node:http');

const MARKER = 'V1';
const PORT = Number(process.env.WATCH_SERVICE_PORT || 0);
const RUN_ID = process.env.WATCH_SERVICE_RUN_ID || 'norun';
const RECORD_FILE = process.env.WATCHSRV_RECORD_FILE || '';

if (!PORT) {
  console.error('WATCHSRV target: WATCH_SERVICE_PORT is required');
  process.exit(2);
}

const server = http.createServer((req, res) => {
  res.writeHead(200, { 'Content-Type': 'text/plain' });
  res.end(`${MARKER}:${process.pid}:${RUN_ID}:${PORT}`);
});

server.listen(PORT, '127.0.0.1', () => {
  if (RECORD_FILE) {
    const st = fs.readFileSync('/proc/self/stat', 'utf8');
    const fields = st.slice(st.lastIndexOf(')') + 2).split(' ');
    const record = {
      kind: 'service',
      marker: MARKER,
      pid: process.pid,
      ppid: process.ppid,
      pgid: Number(fields[2]),
      starttime: fields[19],
      runid: RUN_ID,
      port: PORT,
      token: process.env.WATCHSRV_OWNER_TOKEN || '',
      children: ownChildren(),
    };
    try {
      fs.appendFileSync(RECORD_FILE, `${JSON.stringify(record)}\n`);
    } catch (err) {
      console.error(`WATCHSRV target: record write failed: ${err.code || ''} ${err.message}`);
      process.exit(4);
    }
  }
  console.log(`LISTENING ${PORT} pid=${process.pid} marker=${MARKER}`);
});

// Own direct children, read from /proc/self/task/<tid>/children when the
// kernel provides it, so the driver can reach a descendant it did not spawn
// itself. Returns [] when unavailable — never guessed.
function ownChildren() {
  const kids = [];
  try {
    for (const tid of fs.readdirSync('/proc/self/task')) {
      let raw = '';
      try {
        raw = fs.readFileSync(`/proc/self/task/${tid}/children`, 'utf8').trim();
      } catch (err) {
        continue;
      }
      for (const tok of raw.split(/\s+/)) {
        const pid = Number(tok);
        if (Number.isInteger(pid) && pid > 1) kids.push(pid);
      }
    }
  } catch (err) {
    return [];
  }
  return kids;
}

server.on('error', (err) => {
  console.error(`WATCHSRV target: listen failed: ${err.code || ''} ${err.message}`);
  process.exit(3);
});

function shutdown(signal) {
  console.log(`WATCHSRV target: ${signal}, closing server`);
  server.close(() => process.exit(0));
  // Hard bound: a stuck close must never keep the process alive forever.
  setTimeout(() => process.exit(0), 1000).unref();
}
process.on('SIGTERM', () => shutdown('SIGTERM'));
process.on('SIGINT', () => shutdown('SIGINT'));
