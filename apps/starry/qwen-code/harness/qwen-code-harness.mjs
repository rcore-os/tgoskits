#!/usr/bin/env node
/**
 * Qwen Code dual-end functional harness for StarryOS.
 *
 * Runs the same checks on a Linux host and inside the StarryOS guest, using only
 * Node.js built-in modules. No external model traffic: every model request is
 * answered by a local 127.0.0.1 OpenAI-compatible mock that streams SSE.
 *
 * L1 (offline): node >= 22, ICU data, qwen --version/--help, bash, git, curl, rg,
 *               loopback bindability.
 * L2 (mock API): HTTP 429 + Retry-After recovery, and a 4-turn tool workflow
 *               read_file -> edit -> run_shell_command with independent on-disk
 *               verification of every tool effect.
 */
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

const EXPECTED_QWEN_VERSION = '0.30.6';
const MOCK_API_KEY = 'sk-mock-local-only';
const MOCK_MODEL = 'mock-qwen-model';
const MAX_REQUEST_BYTES = 8 * 1024 * 1024;
const MAX_OUTPUT_BYTES = 8 * 1024 * 1024;
const DEBUG = process.env.QWEN_HARNESS_DEBUG === '1';

function parseArgs(argv) {
  const opts = { mode: 'all', platform: process.platform, qwenEntry: null, requireRg: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--mode' && argv[i + 1]) opts.mode = argv[++i];
    else if (a === '--platform' && argv[i + 1]) opts.platform = argv[++i];
    else if (a === '--qwen-entry' && argv[i + 1]) opts.qwenEntry = argv[++i];
    else if (a === '--require-rg') opts.requireRg = true;
    else throw new Error(`unknown argument: ${a}`);
  }
  if (!['all', 'l1', 'l2'].includes(opts.mode)) throw new Error(`bad --mode: ${opts.mode}`);
  return opts;
}

function assert(cond, msg) {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

function safeInline(v, max = 300) {
  const s = String(v ?? '').replace(/\r/g, '\\r').replace(/\n/g, '\\n');
  return s.length > max ? `${s.slice(0, max)}...` : s;
}

function buildIsolatedEnv(workRoot) {
  const homeDir = path.join(workRoot, 'home');
  const tmpDir = path.join(workRoot, 'tmp');
  fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
  fs.mkdirSync(tmpDir, { recursive: true, mode: 0o700 });
  return {
    PATH: process.env.PATH || '/usr/local/bin:/usr/bin:/bin:/sbin',
    HOME: homeDir,
    TMPDIR: tmpDir,
    XDG_CONFIG_HOME: path.join(homeDir, '.config'),
    XDG_CACHE_HOME: path.join(homeDir, '.cache'),
    XDG_DATA_HOME: path.join(homeDir, '.local', 'share'),
    XDG_STATE_HOME: path.join(homeDir, '.local', 'state'),
    LANG: 'C.UTF-8',
    LC_ALL: 'C.UTF-8',
    TERM: 'dumb',
    NO_COLOR: '1',
    CI: '1',
    QWEN_CODE_SUPPRESS_YOLO_WARNING: '1',
  };
}

function runCommand(cmd, args, { cwd, env, timeoutMs = 120000 }) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { cwd, env, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    let outBytes = 0;
    let errBytes = 0;
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      try { child.kill('SIGKILL'); } catch {}
    }, timeoutMs);
    child.stdout.on('data', (c) => {
      outBytes += c.length;
      if (outBytes <= MAX_OUTPUT_BYTES) stdout += c.toString('utf8');
    });
    child.stderr.on('data', (c) => {
      errBytes += c.length;
      if (errBytes <= MAX_OUTPUT_BYTES) stderr += c.toString('utf8');
    });
    child.on('error', (e) => { clearTimeout(timer); reject(e); });
    child.on('close', (code, signal) => {
      clearTimeout(timer);
      resolve({ code, signal, timedOut, stdout, stderr });
    });
  });
}

function resolveQwen(opts) {
  if (opts.qwenEntry) return { cmd: process.execPath, prefix: [opts.qwenEntry] };
  return { cmd: 'qwen', prefix: [] };
}

function qwenArgs(opts, port, prompt, extra = []) {
  return [
    ...opts.prefix,
    '--bare',
    '--safe-mode',
    '--auth-type', 'openai',
    '--openai-base-url', `http://127.0.0.1:${port}/v1`,
    '--openai-api-key', MOCK_API_KEY,
    '-m', MOCK_MODEL,
    '--approval-mode', 'yolo',
    '-o', 'json',
    '--chat-recording=false',
    '--max-session-turns', '6',
    '--max-wall-time', '180s',
    ...extra,
    prompt,
  ];
}

function parseResultEvents(stdout) {
  let events;
  try {
    events = JSON.parse(stdout);
  } catch (e) {
    throw new Error(`qwen -o json stdout is not JSON: ${safeInline(stdout)}`);
  }
  assert(Array.isArray(events) && events.length > 0, 'qwen emitted no events');
  const init = events.find((e) => e.type === 'system' && e.subtype === 'init');
  const results = events.filter((e) => e.type === 'result');
  assert(init, 'missing system/init event');
  assert(results.length === 1, `expected 1 result event, got ${results.length}`);
  return { init, result: results[0], events };
}

function sendSse(res, model, { text = null, toolCall = null }) {
  res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
  const base = { id: 'mock', object: 'chat.completion.chunk', created: 1700000000, model };
  if (toolCall) {
    res.write(`data: ${JSON.stringify({ ...base, choices: [{ index: 0, delta: { role: 'assistant', content: null, tool_calls: [{ index: 0, id: toolCall.id, type: 'function', function: { name: toolCall.name, arguments: JSON.stringify(toolCall.arguments) } }] }, finish_reason: null }] })}\n\n`);
    res.write(`data: ${JSON.stringify({ ...base, choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } })}\n\n`);
  } else {
    res.write(`data: ${JSON.stringify({ ...base, choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: null }] })}\n\n`);
    res.write(`data: ${JSON.stringify({ ...base, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } })}\n\n`);
  }
  res.write('data: [DONE]\n\n');
  res.end();
}

async function readBody(req) {
  const chunks = [];
  let total = 0;
  for await (const c of req) {
    total += c.length;
    if (total > MAX_REQUEST_BYTES) throw new Error('request body too large');
    chunks.push(c);
  }
  return Buffer.concat(chunks).toString('utf8');
}

function toolText(msg) {
  assert(msg && msg.role === 'tool', `expected tool message, got ${safeInline(JSON.stringify(msg))}`);
  if (typeof msg.content === 'string') return msg.content;
  if (Array.isArray(msg.content)) {
    return msg.content.map((p) => { assert(p.type === 'text', 'non-text tool content'); return p.text; }).join('');
  }
  throw new Error('unsupported tool message content');
}

function toolMsgs(body) {
  return (body.messages || []).filter((m) => m.role === 'tool');
}

function startMock(handler) {
  const server = http.createServer((req, res) => {
    req.on('error', () => {});
    res.on('error', () => {});
    (async () => {
      if (req.method === 'GET' && req.url.endsWith('/models')) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ object: 'list', data: [{ id: MOCK_MODEL, object: 'model' }] }));
        return;
      }
      if (req.method === 'GET' && req.url === '/props') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end('{}');
        return;
      }
      const raw = await readBody(req);
      let body = {};
      try { body = JSON.parse(raw || '{}'); } catch {}
      await handler(req, res, body);
    })().catch((e) => {
      if (DEBUG) console.error('mock error:', e.message);
      try { res.writeHead(500, { 'content-type': 'application/json' }); res.end(JSON.stringify({ error: { message: e.message } })); } catch {}
    });
  });
  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => resolve(server));
  });
}

async function runL1(opts) {
  console.log(`=== L1 OFFLINE SMOKE (${opts.platform}) ===`);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'qwen-l1-'));
  try {
    const env = buildIsolatedEnv(root);
    const major = Number(process.versions.node.split('.')[0]);
    assert(major >= 22, `node >= 22 required, got ${process.versions.node}`);
    const zh = new Intl.DateTimeFormat('zh-CN', { month: 'long', timeZone: 'UTC' }).format(new Date('2026-01-15T00:00:00Z'));
    assert(zh.includes('一月') || zh.includes('1月'), `ICU data missing (zh-CN month = ${zh})`);
    console.log(`L1 node: v${process.versions.node} (${process.arch}, zh-CN=${zh})`);

    const qwen = resolveQwen(opts);
    const ver = await runCommand(qwen.cmd, [...qwen.prefix, '--version'], { cwd: root, env, timeoutMs: 60000 });
    assert(ver.code === 0, `qwen --version failed: code=${ver.code} ${safeInline(ver.stderr)}`);
    assert(ver.stdout.trim() === EXPECTED_QWEN_VERSION, `qwen --version: expected ${EXPECTED_QWEN_VERSION}, got ${safeInline(ver.stdout.trim())}`);
    console.log(`L1 qwen --version: ${ver.stdout.trim()}`);

    const help = await runCommand(qwen.cmd, [...qwen.prefix, '--help'], { cwd: root, env, timeoutMs: 60000 });
    assert(help.code === 0, `qwen --help failed: code=${help.code}`);
    for (const flag of ['--auth-type', '--openai-base-url', '--approval-mode', '--output-format']) {
      assert(help.stdout.includes(flag), `qwen --help missing ${flag}`);
    }
    console.log('L1 qwen --help: ok');

    for (const [cmd, args, expect] of [['bash', ['-c', 'echo bash_ok'], 'bash_ok'], ['git', ['--version'], 'git version'], ['curl', ['--version'], 'curl ']]) {
      const r = await runCommand(cmd, args, { cwd: root, env, timeoutMs: 20000 });
      assert(r.code === 0 && r.stdout.includes(expect), `${cmd} check failed: code=${r.code} out=${safeInline(r.stdout)}`);
      console.log(`L1 ${cmd}: ok`);
    }

    const probe = path.join(root, 'probe.txt');
    fs.writeFileSync(probe, 'alpha\nQWEN_RG_PROBE line2\n', 'utf8');
    const rg = await runCommand('rg', ['-n', 'QWEN_RG_PROBE', root], { cwd: root, env, timeoutMs: 20000 });
    if (rg.code === 0 && rg.stdout.includes('probe.txt:2:QWEN_RG_PROBE')) {
      console.log('L1 rg: ok');
    } else if (opts.requireRg) {
      throw new Error(`rg check failed: code=${rg.code} ${safeInline(rg.stderr)}`);
    } else {
      console.log('L1 rg: not installed on host (optional outside the guest)');
    }

    const srv = http.createServer(() => {});
    await new Promise((res, rej) => { srv.once('error', rej); srv.listen(0, '127.0.0.1', res); });
    console.log(`L1 loopback: 127.0.0.1:${srv.address().port} bindable`);
    srv.close();

    console.log('QWEN_CODE_L1_PASSED');
  } catch (e) {
    console.error(`L1 ERROR: ${safeInline(e.message, 1000)}`);
    console.log('QWEN_CODE_L1_FAILED');
    throw e;
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

async function runCase429(opts) {
  console.log('--- L2 Case A: HTTP 429 + Retry-After recovery ---');
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'qwen-429-'));
  let server = null;
  try {
    const env = buildIsolatedEnv(root);
    const nonce = crypto.randomBytes(6).toString('hex');
    const expect = `RETRY_429_OK_${nonce}`;
    let posts = 0;
    let firstAt = 0;
    let retryDelay = 0;
    const errors = [];
    server = await startMock(async (req, res, body) => {
      posts += 1;
      if (posts === 1) {
        firstAt = Date.now();
        res.writeHead(429, { 'content-type': 'application/json', 'retry-after': '1' });
        res.end(JSON.stringify({ error: { message: 'synthetic rate limit', type: 'rate_limit_error', code: 'rate_limit_exceeded' } }));
        return;
      }
      if (posts === 2) {
        retryDelay = Date.now() - firstAt;
        if (retryDelay < 700) errors.push(`retry fired too early: ${retryDelay}ms`);
        sendSse(res, body.model || MOCK_MODEL, { text: expect });
        return;
      }
      errors.push(`unexpected extra request #${posts}`);
      res.writeHead(500, { 'content-type': 'application/json' });
      res.end('{}');
    });
    const port = server.address().port;
    const qwen = resolveQwen(opts);
    const res = await runCommand(qwen.cmd, qwenArgs(qwen, port, `Verify 429 retry for ${nonce}.`), { cwd: root, env, timeoutMs: 240000 });
    await new Promise((r) => server.close(r));
    server = null;

    assert(errors.length === 0, `mock recorded: ${errors.join('; ')}`);
    assert(res.code === 0, `qwen 429 run failed: code=${res.code} sig=${res.signal} timedOut=${res.timedOut} stderr=${safeInline(res.stderr)}`);
    const { result } = parseResultEvents(res.stdout);
    assert(result.subtype === 'success', `result subtype=${result.subtype}`);
    assert(result.is_error === false, 'result marked is_error');
    assert(result.result === expect, `result text mismatch: ${safeInline(result.result)}`);
    assert(posts === 2, `expected exactly 2 POSTs (429 + retry), got ${posts}`);
    console.log(`L2 Case A passed (posts=${posts}, retryDelay=${retryDelay}ms)`);
  } finally {
    if (server) await new Promise((r) => server.close(r));
    fs.rmSync(root, { recursive: true, force: true });
  }
}

async function runCaseWorkflow(opts) {
  console.log('--- L2 Case B: 4-turn read_file -> edit -> run_shell_command workflow ---');
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'qwen-wf-'));
  let server = null;
  try {
    const env = buildIsolatedEnv(root);
    const proj = path.join(root, 'proj');
    fs.mkdirSync(proj, { recursive: true });
    const script = path.join(proj, 'greeting.sh');
    const sentinel = path.join(proj, '.workflow-ok');
    const initial = '#!/bin/sh\necho hello\n';
    const edited = '#!/bin/sh\necho 你好\n';
    fs.writeFileSync(script, initial, 'utf8');

    const nonce = crypto.randomBytes(8).toString('hex');
    const expect = `QWEN_WORKFLOW_OK_${nonce}`;
    const ids = { read: `call_read_${nonce.slice(0, 6)}`, edit: `call_edit_${nonce.slice(6, 12)}`, shell: `call_shell_${nonce.slice(12, 16)}` };
    let turn = 0;
    const errors = [];

    server = await startMock(async (req, res, body) => {
      turn += 1;
      const model = body.model || MOCK_MODEL;
      const tm = toolMsgs(body);
      if (DEBUG) console.error(`turn=${turn} toolMsgs=${tm.length}`);
      try {
        if (turn === 1) {
          assert(tm.length === 0, `turn 1 expected 0 tool messages, got ${tm.length}`);
          const names = (body.tools || []).map((t) => t?.function?.name);
          for (const need of ['read_file', 'edit', 'run_shell_command']) assert(names.includes(need), `turn 1 tools missing ${need}`);
          sendSse(res, model, { toolCall: { id: ids.read, name: 'read_file', arguments: { file_path: script } } });
          return;
        }
        if (turn === 2) {
          assert(tm.length === 1, `turn 2 expected 1 tool message, got ${tm.length}`);
          const text = toolText(tm[0]);
          assert(tm[0].tool_call_id === ids.read, 'turn 2 tool_call_id mismatch');
          assert(text.includes('echo hello'), `read_file did not return file content: ${safeInline(text)}`);
          sendSse(res, model, { toolCall: { id: ids.edit, name: 'edit', arguments: { file_path: script, old_string: 'echo hello', new_string: 'echo 你好' } } });
          return;
        }
        if (turn === 3) {
          assert(tm.length === 2, `turn 3 expected 2 tool messages, got ${tm.length}`);
          const editMsg = toolText(tm[1]);
          assert(tm[1].tool_call_id === ids.edit, 'turn 3 tool_call_id mismatch');
          assert(!/\b(error|failed)\b/i.test(editMsg), `edit reported failure: ${safeInline(editMsg)}`);
          const disk = fs.readFileSync(script, 'utf8');
          assert(disk === edited, `independent disk check failed after edit: ${safeInline(disk)}`);
          sendSse(res, model, { toolCall: { id: ids.shell, name: 'run_shell_command', arguments: { command: `sh greeting.sh && printf '%s\\n' '${nonce}' > '${sentinel}'` } } });
          return;
        }
        if (turn === 4) {
          assert(tm.length === 3, `turn 4 expected 3 tool messages, got ${tm.length}`);
          const shellText = toolText(tm[2]);
          assert(tm[2].tool_call_id === ids.shell, 'turn 4 tool_call_id mismatch');
          assert(shellText.includes('你好'), `shell tool output missing 你好: ${safeInline(shellText)}`);
          assert(fs.existsSync(sentinel), 'independent sentinel missing after shell tool');
          assert(fs.readFileSync(sentinel, 'utf8') === `${nonce}\n`, 'sentinel content mismatch');
          sendSse(res, model, { text: expect });
          return;
        }
        errors.push(`unexpected turn ${turn}`);
        res.writeHead(500, { 'content-type': 'application/json' });
        res.end('{}');
      } catch (e) {
        errors.push(`turn ${turn}: ${e.message}`);
        res.writeHead(400, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: { message: e.message } }));
      }
    });
    const port = server.address().port;
    const qwen = resolveQwen(opts);
    const res = await runCommand(qwen.cmd, qwenArgs(qwen, port, `Update greeting.sh from hello to 你好 and verify (${nonce}).`), { cwd: proj, env, timeoutMs: 300000 });
    await new Promise((r) => server.close(r));
    server = null;

    assert(errors.length === 0, `mock recorded: ${errors.join('; ')}`);
    assert(res.code === 0, `qwen workflow failed: code=${res.code} sig=${res.signal} timedOut=${res.timedOut} stderr=${safeInline(res.stderr)}`);
    const { result } = parseResultEvents(res.stdout);
    assert(result.subtype === 'success' && result.is_error === false, `result not success: ${safeInline(JSON.stringify(result))}`);
    assert(result.result === expect, `final text mismatch: ${safeInline(result.result)}`);
    const stats = result.stats?.tools;
    if (stats) {
      assert(stats.totalCalls === 3, `stats.tools.totalCalls=${stats.totalCalls}, expected 3`);
      assert(stats.totalSuccess === 3, `stats.tools.totalSuccess=${stats.totalSuccess}, expected 3`);
      assert(stats.totalFail === 0, `stats.tools.totalFail=${stats.totalFail}, expected 0`);
    }
    assert(fs.readFileSync(script, 'utf8') === edited, 'final script content mismatch');
    assert(fs.readFileSync(sentinel, 'utf8') === `${nonce}\n`, 'final sentinel mismatch');
    console.log(`L2 Case B passed (turns=${turn}, tools=${stats ? stats.totalCalls : 'n/a'})`);
  } finally {
    if (server) await new Promise((r) => server.close(r));
    fs.rmSync(root, { recursive: true, force: true });
  }
}

async function main() {
  fs.mkdirSync(os.tmpdir(), { recursive: true });
  const opts = parseArgs(process.argv.slice(2));
  if (opts.mode === 'all' || opts.mode === 'l1') await runL1(opts);
  if (opts.mode === 'all' || opts.mode === 'l2') {
    await runCase429(opts);
    await runCaseWorkflow(opts);
    console.log('QWEN_CODE_L2_PASSED');
  }
  console.log('ALL_TESTS_DONE');
}

main().catch((e) => {
  console.error(`HARNESS FAILED: ${safeInline(e.message, 2000)}`);
  console.log('QWEN_CODE_TESTS_FAILED');
  process.exit(1);
});
