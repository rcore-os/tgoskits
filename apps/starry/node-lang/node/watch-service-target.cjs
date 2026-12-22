'use strict';
// watch-service-target.cjs — watched entry for the `node --watch` persistent
// service restart scenario (driven by node-watch-service-restart.sh).
//
// Runs an HTTP server on 127.0.0.1:$WATCH_SERVICE_PORT and answers every
// request with "<MARKER>:<pid>:<runid>:<port>". The restart test flips
// MARKER from 'V1' to 'V2' in this file while the service is listening,
// then verifies the watcher replaced the child and the same port serves the
// new marker from a different pid.
//
// The port comes from the environment so a watcher restart cannot silently
// move the service to a different port; the response echoes the bound port so
// the driver can assert it. A plain listen() does not enable SO_REUSEPORT, so
// the old child must actually release the port before a new child can bind
// it — port handoff and process exit are separate observations.

const http = require('node:http');

const MARKER = 'V1';
const PORT = Number(process.env.WATCH_SERVICE_PORT || 0);
const RUN_ID = process.env.WATCH_SERVICE_RUN_ID || 'norun';

if (!PORT) {
  console.error('WATCHSRV target: WATCH_SERVICE_PORT is required');
  process.exit(2);
}

const server = http.createServer((req, res) => {
  res.writeHead(200, { 'Content-Type': 'text/plain' });
  res.end(`${MARKER}:${process.pid}:${RUN_ID}:${PORT}`);
});

server.listen(PORT, '127.0.0.1', () => {
  console.log(`LISTENING ${PORT} pid=${process.pid} marker=${MARKER}`);
});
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
