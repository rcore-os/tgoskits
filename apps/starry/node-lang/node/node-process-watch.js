#!/usr/bin/env node
'use strict';

// node-process-watch.js — Node.js 22+ process-model (fork/exec/spawn/IPC/signals)
// and filesystem watch (fs.watch / inotify / `node --watch`) test suite.
//
// Designed to run identically on native Linux (oracle) and on StarryOS QEMU.
// Prints `NODE_PROCESS_WATCH_OK` on the final line iff ZERO failures.

const assert = require('node:assert/strict');
const cp = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const wt = require('node:worker_threads');

const TIMEOUT_MS = Number(process.env.NODE_PROCESS_WATCH_TIMEOUT_MS || 25000);
const WORK = fs.mkdtempSync(path.join(os.tmpdir(), 'node-proc-watch-'));

let passed = 0;
let failed = 0;

function cleanup() {
  try {
    fs.rmSync(WORK, { recursive: true, force: true });
  } catch {}
}

function withTimeout(label, ms, promise, onTimeout) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => {
      try {
        if (onTimeout) onTimeout();
      } catch {}
      reject(new Error(`timeout after ${ms}ms`));
    }, ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

async function runCheck(name, fn) {
  const t0 = Date.now();
  try {
    await fn();
    passed++;
    console.log(`PASS ${name} (${Date.now() - t0}ms)`);
  } catch (err) {
    failed++;
    console.error(`FAIL ${name} (${Date.now() - t0}ms): ${err && err.stack ? err.stack : err}`);
  }
}

// 1. child_process.spawn: async stdin -> stdout + stderr piping and exit code.
async function testSpawnAsyncPipes() {
  let child;
  await withTimeout(
    'child_process/spawn-pipes',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      child = cp.spawn(process.execPath, [
        '-e',
        'let d=""; process.stdin.on("data", c => d += c); ' +
          'process.stdin.on("end", () => { process.stdout.write("OUT:" + d.trim()); ' +
          'process.stderr.write("ERR:" + d.trim().length); });',
      ]);
      let out = '';
      let err = '';
      child.stdout.on('data', (c) => { out += c.toString(); });
      child.stderr.on('data', (c) => { err += c.toString(); });
      child.on('error', reject);
      child.on('close', (code, signal) => {
        try {
          assert.equal(signal, null);
          assert.equal(code, 0);
          assert.equal(out, 'OUT:hello-starry');
          assert.equal(err, 'ERR:12');
          resolve();
        } catch (e) {
          reject(e);
        }
      });
      child.stdin.end('hello-starry\n');
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 2. child_process.exec: shell execution via /bin/sh.
async function testExecShell() {
  let child;
  await withTimeout(
    'child_process/exec-shell',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      child = cp.exec('echo EXEC_OK_123', (err, stdout, stderr) => {
        try {
          assert.equal(err, null);
          assert.equal(stdout.trim(), 'EXEC_OK_123');
          assert.equal(stderr, '');
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 3. child_process.fork: bidirectional IPC between parent and child node processes.
async function testForkIpc() {
  const workerScript = path.join(WORK, 'fork-worker.js');
  fs.writeFileSync(
    workerScript,
    'process.on("message", (msg) => {\n' +
      '  if (msg && msg.type === "ping") {\n' +
      '    process.send({ type: "pong", seq: msg.seq, pid: process.pid, val: msg.val * 2 });\n' +
      '    if (msg.seq === 2) process.disconnect();\n' +
      '  }\n' +
      '});\n'
  );

  let child;
  await withTimeout(
    'child_process/fork-ipc',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      child = cp.fork(workerScript, [], { stdio: ['ignore', 'pipe', 'pipe', 'ipc'] });
      const replies = [];
      let stderr = '';
      child.stderr.on('data', (c) => { stderr += c.toString(); });
      child.on('error', reject);
      child.on('message', (msg) => {
        replies.push(msg);
        if (msg.seq === 1) {
          child.send({ type: 'ping', seq: 2, val: 21 });
        }
      });
      child.on('exit', (code, signal) => {
        try {
          assert.equal(signal, null, `unexpected signal: ${signal}, stderr=${stderr}`);
          assert.equal(code, 0, `unexpected code: ${code}, stderr=${stderr}`);
          assert.equal(replies.length, 2);
          assert.equal(replies[0].type, 'pong');
          assert.equal(replies[0].val, 14);
          assert.equal(replies[1].val, 42);
          assert.notEqual(replies[0].pid, process.pid);
          resolve();
        } catch (e) {
          reject(e);
        }
      });
      child.send({ type: 'ping', seq: 1, val: 7 });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 4. Multiple concurrent child node processes (fork/exec concurrency).
async function testMultiChildConcurrent() {
  const script = path.join(WORK, 'multi-child.js');
  fs.writeFileSync(
    script,
    'const id = process.argv[2];\n' +
      'setTimeout(() => {\n' +
      '  process.send({ id, pid: process.pid, sum: Number(id) * 100 + 1 });\n' +
      '  process.disconnect();\n' +
      '}, 50);\n'
  );

  const count = 3;
  const children = [];
  await withTimeout(
    'child_process/multi-fork-concurrent',
    TIMEOUT_MS * 2,
    Promise.all(
      Array.from({ length: count }, (_, idx) => {
        const id = String(idx + 1);
        return new Promise((resolve, reject) => {
          const child = cp.fork(script, [id], { stdio: ['ignore', 'pipe', 'pipe', 'ipc'] });
          children.push(child);
          let reply = null;
          child.on('message', (m) => { reply = m; });
          child.on('error', reject);
          child.on('exit', (code, signal) => {
            try {
              assert.equal(signal, null);
              assert.equal(code, 0);
              assert.ok(reply);
              assert.equal(reply.id, id);
              assert.equal(reply.sum, (idx + 1) * 100 + 1);
              resolve(reply.pid);
            } catch (e) {
              reject(e);
            }
          });
        });
      })
    ).then((pids) => {
      assert.equal(new Set(pids).size, count, 'all child processes must have distinct pids');
    }),
    () => {
      for (const c of children) {
        try { c.kill('SIGKILL'); } catch {}
      }
    }
  );
}

// 5. Signal delivery to child node process (SIGTERM).
async function testChildSigterm() {
  let child;
  await withTimeout(
    'child_process/kill-sigterm',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      child = cp.spawn(process.execPath, [
        '-e',
        'process.stdout.write("READY\\n"); setInterval(() => {}, 1000);',
      ]);
      let killed = false;
      child.on('error', reject);
      child.stdout.on('data', (chunk) => {
        if (!killed && chunk.toString().includes('READY')) {
          killed = true;
          child.kill('SIGTERM');
        }
      });
      child.on('exit', (code, signal) => {
        try {
          assert.equal(code, null);
          assert.equal(signal, 'SIGTERM');
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 6. fs.watch on a regular file (inotify IN_MODIFY).
async function testFsWatchFile() {
  const target = path.join(WORK, 'watched-file.txt');
  fs.writeFileSync(target, 'v1\n');

  let watcher;
  await withTimeout(
    'fs.watch/file-modify',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      watcher = fs.watch(target, (eventType) => {
        if (eventType === 'change' || eventType === 'rename') {
          watcher.close();
          resolve();
        }
      });
      watcher.on('error', reject);
      setTimeout(() => {
        try {
          fs.appendFileSync(target, 'v2\n');
        } catch (e) {
          reject(e);
        }
      }, 100);
    }),
    () => { if (watcher) try { watcher.close(); } catch {} }
  );
}

// 7. fs.watch on a directory (inotify create / modify / delete).
async function testFsWatchDir() {
  const watchDir = path.join(WORK, 'watch-dir');
  fs.mkdirSync(watchDir);
  const childFile = path.join(watchDir, 'entry.txt');

  let watcher;
  const seen = [];
  await withTimeout(
    'fs.watch/dir-lifecycle',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      let step = 0;
      watcher = fs.watch(watchDir, (eventType, filename) => {
        if (filename !== 'entry.txt') return;
        seen.push(eventType);
        if (step === 0) {
          step = 1;
          try { fs.appendFileSync(childFile, 'more\n'); } catch (e) { reject(e); }
        } else if (step === 1 && seen.includes('change')) {
          step = 2;
          try { fs.unlinkSync(childFile); } catch (e) { reject(e); }
        } else if (step === 2 && seen.filter((e) => e === 'rename').length >= 2) {
          watcher.close();
          resolve();
        }
      });
      watcher.on('error', reject);
      setTimeout(() => {
        try {
          fs.writeFileSync(childFile, 'init\n');
        } catch (e) {
          reject(e);
        }
      }, 100);
    }),
    () => { if (watcher) try { watcher.close(); } catch {} }
  );
  assert.ok(seen.includes('rename'), `expected rename event, saw ${JSON.stringify(seen)}`);
  assert.ok(seen.includes('change'), `expected change event, saw ${JSON.stringify(seen)}`);
}

// 8. `node --watch`: initial run + reload child node process after file edit.
async function testNodeCliWatchReload() {
  const script = path.join(WORK, 'watch-app.js');
  fs.writeFileSync(script, 'console.log("WATCH_GEN_1");\n');

  let child;
  let output = '';
  let updated = false;
  await withTimeout(
    'cli/--watch-reload',
    TIMEOUT_MS * 2,
    new Promise((resolve, reject) => {
      child = cp.spawn(process.execPath, ['--watch', script], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      child.on('error', reject);
      const onData = (chunk) => {
        output += chunk.toString();
        if (!updated && output.includes('WATCH_GEN_1')) {
          updated = true;
          // Give the watcher a brief moment to settle after child completion.
          setTimeout(() => {
            try {
              fs.writeFileSync(script, 'console.log("WATCH_GEN_2");\n');
            } catch (e) {
              reject(e);
            }
          }, 200);
        }
        if (output.includes('WATCH_GEN_2')) {
          child.kill('SIGTERM');
        }
      };
      child.stdout.on('data', onData);
      child.stderr.on('data', onData);
      child.on('exit', () => {
        try {
          assert.ok(output.includes('WATCH_GEN_1'), `missing WATCH_GEN_1 in output: ${output}`);
          assert.ok(output.includes('WATCH_GEN_2'), `missing WATCH_GEN_2 in output: ${output}`);
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 9. `node --test`: built-in test runner spawns child node process.
async function testNodeCliTestRunner() {
  const testFile = path.join(WORK, 'sample.test.js');
  fs.writeFileSync(
    testFile,
    'const test = require("node:test");\n' +
      'const assert = require("node:assert/strict");\n' +
      'test("arithmetic works", () => { assert.equal(2 + 2, 4); });\n'
  );

  let child;
  await withTimeout(
    'cli/--test-runner',
    TIMEOUT_MS * 2,
    new Promise((resolve, reject) => {
      child = cp.spawn(process.execPath, ['--test', testFile], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      let out = '';
      child.stdout.on('data', (c) => { out += c.toString(); });
      child.stderr.on('data', (c) => { out += c.toString(); });
      child.on('error', reject);
      child.on('close', (code, signal) => {
        try {
          assert.equal(signal, null, `signal=${signal}, out=${out}`);
          assert.equal(code, 0, `code=${code}, out=${out}`);
          assert.ok(out.includes('arithmetic works'), `unexpected output: ${out}`);
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 10. `node --run`: package.json script execution (Node 22+).
async function testNodeCliRunScript() {
  const pkgDir = path.join(WORK, 'run-pkg');
  fs.mkdirSync(pkgDir);
  fs.writeFileSync(
    path.join(pkgDir, 'package.json'),
    JSON.stringify({
      name: 'run-pkg',
      scripts: {
        greet: `"${process.execPath}" -e "process.stdout.write('NODE_RUN_OK')"`,
      },
    })
  );

  let child;
  await withTimeout(
    'cli/--run-script',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      child = cp.spawn(process.execPath, ['--run', 'greet'], {
        cwd: pkgDir,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      let out = '';
      let err = '';
      child.stdout.on('data', (c) => { out += c.toString(); });
      child.stderr.on('data', (c) => { err += c.toString(); });
      child.on('error', reject);
      child.on('close', (code, signal) => {
        try {
          assert.equal(signal, null, `signal=${signal}, err=${err}`);
          assert.equal(code, 0, `code=${code}, err=${err}`);
          assert.ok(out.includes('NODE_RUN_OK'), `stdout=${out}, stderr=${err}`);
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 11. fs.watch on directory: atomic rename emits IN_MOVED_FROM / IN_MOVED_TO.
async function testFsWatchDirRename() {
  const watchDir = path.join(WORK, 'watch-rename-dir');
  fs.mkdirSync(watchDir);
  const srcFile = path.join(watchDir, 'before.txt');
  const dstFile = path.join(watchDir, 'after.txt');
  fs.writeFileSync(srcFile, 'payload\n');

  let watcher;
  const seen = [];
  await withTimeout(
    'fs.watch/dir-rename',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      watcher = fs.watch(watchDir, (eventType, filename) => {
        if (eventType === 'rename' && (filename === 'before.txt' || filename === 'after.txt')) {
          seen.push(filename);
          if (seen.includes('before.txt') && seen.includes('after.txt')) {
            watcher.close();
            resolve();
          }
        }
      });
      watcher.on('error', reject);
      setTimeout(() => {
        try {
          fs.renameSync(srcFile, dstFile);
        } catch (e) {
          reject(e);
        }
      }, 100);
    }),
    () => { if (watcher) try { watcher.close(); } catch {} }
  );
  assert.ok(seen.includes('before.txt'), `missing IN_MOVED_FROM filename, saw ${JSON.stringify(seen)}`);
  assert.ok(seen.includes('after.txt'), `missing IN_MOVED_TO filename, saw ${JSON.stringify(seen)}`);
}

// 12. fs.watch on file: chmod (IN_ATTRIB) and truncate (IN_MODIFY) trigger change events.
async function testFsWatchAttribAndTruncate() {
  const target = path.join(WORK, 'watched-attrib.txt');
  fs.writeFileSync(target, 'abcdefgh');

  let watcher;
  let events = 0;
  await withTimeout(
    'fs.watch/file-attrib-truncate',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      watcher = fs.watch(target, (eventType) => {
        if (eventType === 'change') {
          events++;
          if (events === 1) {
            try {
              fs.truncateSync(target, 3);
            } catch (e) {
              reject(e);
            }
          } else if (events >= 2) {
            watcher.close();
            resolve();
          }
        }
      });
      watcher.on('error', reject);
      setTimeout(() => {
        try {
          fs.chmodSync(target, 0o600);
        } catch (e) {
          reject(e);
        }
      }, 100);
    }),
    () => { if (watcher) try { watcher.close(); } catch {} }
  );
  assert.equal(fs.readFileSync(target, 'utf8'), 'abc');
}

// 13. fs.watch({ recursive: true }): Node 22+ native Linux recursive directory watch.
async function testFsWatchRecursiveSubdir() {
  const rootDir = path.join(WORK, 'watch-recursive');
  fs.mkdirSync(rootDir);
  const nestedDir = path.join(rootDir, 'nested');
  const nestedFile = path.join(nestedDir, 'leaf.txt');

  let watcher;
  let sawLeaf = false;
  await withTimeout(
    'fs.watch/recursive-subdir',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      watcher = fs.watch(rootDir, { recursive: true }, (_eventType, filename) => {
        if (filename && filename.includes('leaf.txt')) {
          sawLeaf = true;
          watcher.close();
          resolve();
        }
      });
      watcher.on('error', reject);
      setTimeout(() => {
        try {
          fs.mkdirSync(nestedDir);
          setTimeout(() => {
            try {
              fs.writeFileSync(nestedFile, 'deep\n');
            } catch (e) {
              reject(e);
            }
          }, 150);
        } catch (e) {
          reject(e);
        }
      }, 100);
    }),
    () => { if (watcher) try { watcher.close(); } catch {} }
  );
  assert.ok(sawLeaf);
}

// 14. `node --watch-path`: atomic rename (tmp + renameSync) triggers child reload.
async function testNodeCliWatchPathAtomicRename() {
  const watchDir = path.join(WORK, 'watch-atomic');
  fs.mkdirSync(watchDir);
  const script = path.join(watchDir, 'app.js');
  const tmpFile = path.join(WORK, 'app.js.tmp');
  fs.writeFileSync(script, 'console.log("WATCH_ATOMIC_V1");\n');

  let child;
  let output = '';
  let replaced = false;
  await withTimeout(
    'cli/--watch-path-atomic-rename',
    TIMEOUT_MS * 2,
    new Promise((resolve, reject) => {
      child = cp.spawn(process.execPath, ['--watch-path', watchDir, script], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      child.on('error', reject);
      const onData = (chunk) => {
        output += chunk.toString();
        if (!replaced && output.includes('WATCH_ATOMIC_V1')) {
          replaced = true;
          setTimeout(() => {
            try {
              // Write outside watchDir and atomically rename into watchDir so reload
              // strictly relies on IN_MOVED_TO (not IN_CREATE/IN_MODIFY on a temp file).
              fs.writeFileSync(tmpFile, 'console.log("WATCH_ATOMIC_V2");\n');
              fs.renameSync(tmpFile, script);
            } catch (e) {
              reject(e);
            }
          }, 200);
        }
        if (output.includes('WATCH_ATOMIC_V2')) {
          child.kill('SIGTERM');
        }
      };
      child.stdout.on('data', onData);
      child.stderr.on('data', onData);
      child.on('exit', () => {
        try {
          assert.ok(output.includes('WATCH_ATOMIC_V1'), `missing V1 in: ${output}`);
          assert.ok(output.includes('WATCH_ATOMIC_V2'), `missing V2 in: ${output}`);
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

// 15. worker_threads.Worker: real worker OS thread messaging and clean exit.
async function testWorkerThreadReal() {
  let worker;
  await withTimeout(
    'worker_threads/Worker-real',
    TIMEOUT_MS,
    new Promise((resolve, reject) => {
      worker = new wt.Worker(
        'const { parentPort, workerData } = require("node:worker_threads");' +
          'parentPort.postMessage({ sum: workerData.a + workerData.b });',
        { eval: true, workerData: { a: 19, b: 23 } }
      );
      let reply = null;
      worker.on('message', (m) => { reply = m; });
      worker.on('error', reject);
      worker.on('exit', (code) => {
        try {
          assert.equal(code, 0);
          assert.deepEqual(reply, { sum: 42 });
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (worker) try { worker.terminate(); } catch {} }
  );
}

// 16. node:cluster: primary forks 2 child node workers sharing a loopback HTTP server.
async function testClusterForkHttp() {
  const clusterScript = path.join(WORK, 'cluster-app.js');
  fs.writeFileSync(
    clusterScript,
    'const cluster = require("node:cluster");\n' +
      'const http = require("node:http");\n' +
      'if (cluster.isPrimary) {\n' +
      '  let listening = 0;\n' +
      '  let port = 0;\n' +
      '  const workers = [cluster.fork(), cluster.fork()];\n' +
      '  cluster.on("listening", (_w, addr) => {\n' +
      '    port = addr.port;\n' +
      '    listening++;\n' +
      '    if (listening === workers.length) {\n' +
      '      http.get({ host: "127.0.0.1", port, path: "/" }, (res) => {\n' +
      '        let body = "";\n' +
      '        res.on("data", (c) => body += c);\n' +
      '        res.on("end", () => {\n' +
      '          process.stdout.write("CLUSTER_OK:" + body + "\\n");\n' +
      '          for (const w of workers) w.kill();\n' +
      '        });\n' +
      '      }).on("error", (e) => { console.error(e); process.exit(2); });\n' +
      '    }\n' +
      '  });\n' +
      '} else {\n' +
      '  const s = http.createServer((_req, res) => res.end("W:" + process.pid));\n' +
      '  s.listen(0, "127.0.0.1");\n' +
      '}\n'
  );

  let child;
  await withTimeout(
    'cluster/fork-http',
    TIMEOUT_MS * 2,
    new Promise((resolve, reject) => {
      child = cp.spawn(process.execPath, [clusterScript], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      let out = '';
      let err = '';
      child.stdout.on('data', (c) => { out += c.toString(); });
      child.stderr.on('data', (c) => { err += c.toString(); });
      child.on('error', reject);
      child.on('close', (code, signal) => {
        try {
          assert.equal(signal, null, `signal=${signal}, err=${err}`);
          assert.equal(code, 0, `code=${code}, out=${out}, err=${err}`);
          assert.match(out, /CLUSTER_OK:W:\d+/, `unexpected out=${out}, err=${err}`);
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    }),
    () => { if (child) try { child.kill('SIGKILL'); } catch {} }
  );
}

async function main() {
  console.log(`# node-process-watch: Node ${process.version} on ${process.platform}/${process.arch}`);
  try {
    await runCheck('child_process/spawn-pipes', testSpawnAsyncPipes);
    await runCheck('child_process/exec-shell', testExecShell);
    await runCheck('child_process/fork-ipc', testForkIpc);
    await runCheck('child_process/multi-fork-concurrent', testMultiChildConcurrent);
    await runCheck('child_process/kill-sigterm', testChildSigterm);
    await runCheck('fs.watch/file-modify', testFsWatchFile);
    await runCheck('fs.watch/dir-lifecycle', testFsWatchDir);
    await runCheck('cli/--watch-reload', testNodeCliWatchReload);
    await runCheck('cli/--test-runner', testNodeCliTestRunner);
    await runCheck('cli/--run-script', testNodeCliRunScript);
    await runCheck('fs.watch/dir-rename', testFsWatchDirRename);
    await runCheck('fs.watch/file-attrib-truncate', testFsWatchAttribAndTruncate);
    await runCheck('fs.watch/recursive-subdir', testFsWatchRecursiveSubdir);
    await runCheck('cli/--watch-path-atomic-rename', testNodeCliWatchPathAtomicRename);
    await runCheck('worker_threads/Worker-real', testWorkerThreadReal);
    await runCheck('cluster/fork-http', testClusterForkHttp);
  } finally {
    cleanup();
  }

  console.log(`# RESULTS: PASS=${passed} FAIL=${failed} TOTAL=${passed + failed}`);
  if (failed === 0) {
    console.log('NODE_PROCESS_WATCH_OK');
    process.exit(0);
  } else {
    process.exit(1);
  }
}

main().catch((err) => {
  cleanup();
  console.error(err);
  process.exit(1);
});
