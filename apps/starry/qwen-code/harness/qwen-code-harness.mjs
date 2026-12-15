#!/usr/bin/env node
/**
 * Shared Linux + StarryOS dual-end L1 + L2 Mock-LLM automated functional test
 * suite for @qwen-code/qwen-code@0.29.7.
 *
 * Pure Node.js standard library (no npm dependencies). Never touches any
 * external API: all model traffic is served by a local 127.0.0.1 ephemeral
 * HTTP/SSE OpenAI-compatible mock server with strict turn-by-turn state
 * validation and independent post-run disk/sentinel/JSON assertions.
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

const EXPECTED_QWEN_VERSION = '0.29.7';
const MOCK_API_KEY = 'sk-mock-local-only';
const MOCK_MODEL = 'mock-qwen-model';
const MAX_REQUEST_BYTES = 4 * 1024 * 1024;
const MAX_OUTPUT_BYTES = 4 * 1024 * 1024;

function parseArgs(argv) {
  const opts = {
    mode: 'all',
    platform: process.platform,
    qwenEntry: null,
    requireRg: false,
    selfTestFaultInjection: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--mode' && argv[i + 1]) {
      opts.mode = argv[++i];
    } else if (a === '--platform' && argv[i + 1]) {
      opts.platform = argv[++i];
    } else if (a === '--qwen-entry' && argv[i + 1]) {
      opts.qwenEntry = argv[++i];
    } else if (a === '--require-rg') {
      opts.requireRg = true;
    } else if (a === '--self-test-fault-injection') {
      opts.selfTestFaultInjection = true;
    } else {
      throw new Error(`Unknown CLI argument: ${a}`);
    }
  }
  if (!['all', 'l1', 'l2'].includes(opts.mode)) {
    throw new Error(`Invalid --mode: ${opts.mode}`);
  }
  return opts;
}

function safeInline(str, maxLen = 200) {
  const s = String(str ?? '').replace(/\r/g, '\\r').replace(/\n/g, '\\n');
  return s.length > maxLen ? `${s.slice(0, maxLen)}...` : s;
}

function assert(cond, msg) {
  if (!cond) {
    throw new Error(`ASSERTION FAILED: ${safeInline(msg, 1000)}`);
  }
}

function buildIsolatedEnv(workRoot) {
  const homeDir = path.join(workRoot, 'home');
  const tmpDir = path.join(workRoot, 'tmp');
  fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
  fs.mkdirSync(tmpDir, { recursive: true, mode: 0o700 });
  return {
    PATH: process.env.PATH || `${path.dirname(process.execPath)}:/usr/local/bin:/usr/bin:/bin`,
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

function runCommand(cmd, args, { cwd, env, timeoutMs = 60_000 }) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, {
      cwd,
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    let outBytes = 0;
    let errBytes = 0;
    let outTruncated = false;
    let errTruncated = false;
    let timedOut = false;

    const timer = setTimeout(() => {
      timedOut = true;
      try {
        child.kill('SIGKILL');
      } catch {}
    }, timeoutMs);

    child.stdout.on('data', (chunk) => {
      outBytes += chunk.length;
      if (outBytes <= MAX_OUTPUT_BYTES) {
        stdout += chunk.toString('utf8');
      } else {
        outTruncated = true;
      }
    });
    child.stderr.on('data', (chunk) => {
      errBytes += chunk.length;
      if (errBytes <= MAX_OUTPUT_BYTES) {
        stderr += chunk.toString('utf8');
      } else {
        errTruncated = true;
      }
    });
    child.on('error', (err) => {
      clearTimeout(timer);
      reject(err);
    });
    child.on('close', (code, signal) => {
      clearTimeout(timer);
      resolve({ code, signal, timedOut, stdout, stderr, outBytes, errBytes, outTruncated, errTruncated });
    });
  });
}

function resolveQwenCommand(opts) {
  if (opts.qwenEntry) {
    return { cmd: process.execPath, prefixArgs: [opts.qwenEntry] };
  }
  return { cmd: 'qwen', prefixArgs: [] };
}

function extractToolMessageText(msg) {
  assert(msg && msg.role === 'tool', 'expected role === "tool"');
  if (typeof msg.content === 'string') {
    return msg.content;
  }
  if (Array.isArray(msg.content)) {
    const parts = [];
    for (const item of msg.content) {
      assert(item && item.type === 'text' && typeof item.text === 'string', `unsupported tool content item: ${JSON.stringify(item)}`);
      parts.push(item.text);
    }
    return parts.join('');
  }
  throw new Error(`unsupported tool message content type: ${typeof msg.content}`);
}

export function validateReadToolResult(toolMsg, expectedCallId, expectedContent) {
  assert(toolMsg.tool_call_id === expectedCallId, `read tool_call_id mismatch: got ${toolMsg.tool_call_id}, expected ${expectedCallId}`);
  const text = extractToolMessageText(toolMsg);
  const normalizedGot = text.replace(/\r\n/g, '\n');
  const normalizedExp = expectedContent.replace(/\r\n/g, '\n');
  assert(
    normalizedGot === normalizedExp || normalizedGot === normalizedExp.replace(/\n$/, ''),
    `read_file content mismatch: got ${JSON.stringify(text)}, expected ${JSON.stringify(expectedContent)}`,
  );
}

export function validateEditToolResult(toolMsg, expectedCallId, targetPath, expectedFileContent, sentinelPath) {
  assert(toolMsg.tool_call_id === expectedCallId, `edit tool_call_id mismatch: got ${toolMsg.tool_call_id}, expected ${expectedCallId}`);
  const text = extractToolMessageText(toolMsg);
  assert(!/\b(error|failed)\b/i.test(text), `edit tool reported error: ${text}`);
  assert(text.includes(path.basename(targetPath)), `edit tool output did not reference target file: ${text}`);
  const diskContent = fs.readFileSync(targetPath, 'utf8');
  assert(
    diskContent === expectedFileContent,
    `independent disk check failed after edit: got ${JSON.stringify(diskContent)}, expected ${JSON.stringify(expectedFileContent)}`,
  );
  assert(!fs.existsSync(sentinelPath), 'sentinel file must not exist before shell execution turn');
}

export function validateShellToolResult(toolMsg, expectedCallId, expectedOutput, sentinelPath, expectedNonce) {
  assert(toolMsg.tool_call_id === expectedCallId, `shell tool_call_id mismatch: got ${toolMsg.tool_call_id}, expected ${expectedCallId}`);
  const text = extractToolMessageText(toolMsg).replace(/\r\n/g, '\n');

  const exitMatches = [...text.matchAll(/^Exit Code:\s*(.+)$/gm)];
  const sigMatches = [...text.matchAll(/^Signal:\s*(.+)$/gm)];
  const errMatches = [...text.matchAll(/^Execution Error:\s*(.+)$/gm)];
  const outHeaderMatches = [...text.matchAll(/^Output \(stdout and stderr combined\):/gm)];

  assert(exitMatches.length === 1, `expected exactly 1 Exit Code line, got ${exitMatches.length}`);
  assert(sigMatches.length === 1, `expected exactly 1 Signal line, got ${sigMatches.length}`);
  assert(errMatches.length === 1, `expected exactly 1 Execution Error line, got ${errMatches.length}`);
  assert(outHeaderMatches.length === 1, `expected exactly 1 Output header, got ${outHeaderMatches.length}`);

  const outBlockMatch = text.match(/^Output \(stdout and stderr combined\):[ \t]?([\s\S]*?)\nExecution Error:/m);
  assert(exitMatches[0][1].trim() === '0', `shell tool non-zero exit code: ${exitMatches[0][1]}`);
  assert(sigMatches[0][1].trim() === '(none)', `shell tool terminated by signal: ${sigMatches[0][1]}`);
  assert(errMatches[0][1].trim() === '(none)', `shell tool execution error: ${errMatches[0][1]}`);
  assert(outBlockMatch, `shell output block missing in ${safeInline(text)}`);
  const capturedOutput = outBlockMatch[1];
  assert(
    capturedOutput === expectedOutput,
    `shell full stdout mismatch: got ${JSON.stringify(capturedOutput)}, expected ${JSON.stringify(expectedOutput)}`,
  );

  assert(fs.existsSync(sentinelPath), `independent sentinel file missing: ${sentinelPath}`);
  const sentinelContent = fs.readFileSync(sentinelPath, 'utf8');
  assert(
    sentinelContent === `${expectedNonce}\n`,
    `sentinel content mismatch: got ${JSON.stringify(sentinelContent)}, expected ${JSON.stringify(`${expectedNonce}\n`)}`,
  );
}

export function validateJsonOutput(rawStdout, expectedResultText, expectedToolCalls) {
  let events;
  try {
    events = JSON.parse(rawStdout);
  } catch (err) {
    throw new Error(`failed to parse qwen -o json stdout: ${err.message}\nstdout=${rawStdout.slice(0, 500)}`);
  }
  assert(Array.isArray(events) && events.length > 0, 'qwen -o json output must be a non-empty JSON array');
  const initEvt = events.find((e) => e.type === 'system' && e.subtype === 'init');
  const resultEvts = events.filter((e) => e.type === 'result');
  assert(initEvt, 'missing system/init event in qwen JSON output');
  assert(initEvt.qwen_code_version === EXPECTED_QWEN_VERSION, `unexpected qwen_code_version: ${initEvt.qwen_code_version}`);
  assert(resultEvts.length === 1, `expected exactly 1 result event, got ${resultEvts.length}`);
  const resultEvt = resultEvts[0];
  assert(events[events.length - 1] === resultEvt, 'result event must be the final event in qwen JSON output');
  assert(resultEvt.subtype === 'success', `unexpected result subtype: ${resultEvt.subtype}`);
  assert(resultEvt.is_error === false, `result event marked is_error=true`);
  assert(resultEvt.result === expectedResultText, `final result text mismatch: got ${JSON.stringify(resultEvt.result)}, expected ${JSON.stringify(expectedResultText)}`);
  const toolsStats = resultEvt.stats?.tools;
  assert(toolsStats, 'missing stats.tools in result event');
  assert(toolsStats.totalCalls === expectedToolCalls, `expected ${expectedToolCalls} tool calls, got ${toolsStats.totalCalls}`);
  assert(toolsStats.totalSuccess === expectedToolCalls, `expected ${expectedToolCalls} successful tool calls, got ${toolsStats.totalSuccess}`);
  assert(toolsStats.totalFail === 0, `expected 0 failed tool calls, got ${toolsStats.totalFail}`);
  return { initEvt, resultEvt };
}

function assertToolCallHistoryPrefix(messages, expectedPairs) {
  const assistantCalls = [];
  for (const m of messages) {
    if (m.role === 'assistant' && Array.isArray(m.tool_calls)) {
      for (const tc of m.tool_calls) {
        assistantCalls.push({ id: tc.id, name: tc.function?.name });
      }
    }
  }
  assert(
    assistantCalls.length === expectedPairs.length,
    `assistant tool_calls count mismatch: got ${assistantCalls.length}, expected ${expectedPairs.length}`,
  );
  for (let i = 0; i < expectedPairs.length; i += 1) {
    assert(
      assistantCalls[i].id === expectedPairs[i].id && assistantCalls[i].name === expectedPairs[i].name,
      `assistant tool_call[${i}] mismatch: got ${JSON.stringify(assistantCalls[i])}, expected ${JSON.stringify(expectedPairs[i])}`,
    );
  }
}

async function stopServerAndDrain(server, pendingHandlers) {
  if (!server) {
    return;
  }
  await new Promise((resolve) => server.close(resolve));
  await Promise.allSettled([...pendingHandlers]);
}

function sendCompletionResponse(res, body, { id, text = null, toolCall = null }) {
  const model = body.model || MOCK_MODEL;
  if (body.stream) {
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
    if (toolCall) {
      const c1 = {
        id,
        object: 'chat.completion.chunk',
        created: 1700000000,
        model,
        choices: [{
          index: 0,
          delta: {
            role: 'assistant',
            content: null,
            tool_calls: [{
              index: 0,
              id: toolCall.id,
              type: 'function',
              function: {
                name: toolCall.name,
                arguments: JSON.stringify(toolCall.arguments),
              },
            }],
          },
          finish_reason: null,
        }],
      };
      const c2 = {
        id,
        object: 'chat.completion.chunk',
        created: 1700000000,
        model,
        choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }],
        usage: { prompt_tokens: 20, completion_tokens: 10, total_tokens: 30 },
      };
      res.write(`data: ${JSON.stringify(c1)}\n\n`);
      res.write(`data: ${JSON.stringify(c2)}\n\n`);
      res.write('data: [DONE]\n\n');
      res.end();
      return;
    }
    const c1 = {
      id,
      object: 'chat.completion.chunk',
      created: 1700000000,
      model,
      choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: null }],
    };
    const c2 = {
      id,
      object: 'chat.completion.chunk',
      created: 1700000000,
      model,
      choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
      usage: { prompt_tokens: 20, completion_tokens: 8, total_tokens: 28 },
    };
    res.write(`data: ${JSON.stringify(c1)}\n\n`);
    res.write(`data: ${JSON.stringify(c2)}\n\n`);
    res.write('data: [DONE]\n\n');
    res.end();
    return;
  }

  res.writeHead(200, { 'content-type': 'application/json' });
  const message = toolCall
    ? {
        role: 'assistant',
        content: null,
        tool_calls: [{
          id: toolCall.id,
          type: 'function',
          function: { name: toolCall.name, arguments: JSON.stringify(toolCall.arguments) },
        }],
      }
    : { role: 'assistant', content: text };
  res.end(JSON.stringify({
    id,
    object: 'chat.completion',
    created: 1700000000,
    model,
    choices: [{ index: 0, message, finish_reason: toolCall ? 'tool_calls' : 'stop' }],
    usage: { prompt_tokens: 20, completion_tokens: 10, total_tokens: 30 },
  }));
}

async function readJsonBody(req) {
  const chunks = [];
  let total = 0;
  for await (const chunk of req) {
    total += chunk.length;
    if (total > MAX_REQUEST_BYTES) {
      throw new Error(`request body exceeded ${MAX_REQUEST_BYTES} bytes`);
    }
    chunks.push(chunk);
  }
  const raw = Buffer.concat(chunks).toString('utf8');
  return JSON.parse(raw);
}

function assertMockRequestHeadersAndPath(req, body) {
  assert(req.method === 'POST', `unexpected HTTP method: ${req.method}`);
  assert(req.url === '/v1/chat/completions', `unexpected HTTP path: ${req.url}`);
  assert(req.headers.authorization === `Bearer ${MOCK_API_KEY}`, `unexpected Authorization header: ${req.headers.authorization}`);
  assert(body && body.model === MOCK_MODEL, `unexpected model in request: ${body?.model}`);
  assert(Array.isArray(body.messages) && body.messages.length > 0, 'request missing messages array');
}

function findRequiredTools(tools) {
  assert(Array.isArray(tools) && tools.length > 0, 'Turn 1 request missing tools array');
  const byName = new Map();
  for (const t of tools) {
    const fn = t?.function;
    if (fn && typeof fn.name === 'string') {
      byName.set(fn.name, fn.parameters || {});
    }
  }
  for (const [name, reqField] of [
    ['read_file', 'file_path'],
    ['edit', 'old_string'],
    ['run_shell_command', 'command'],
  ]) {
    const schema = byName.get(name);
    assert(schema, `expected tool '${name}' missing from advertised tools: ${[...byName.keys()].join(', ')}`);
    const props = schema.properties || {};
    assert(Object.prototype.hasOwnProperty.call(props, reqField), `tool '${name}' missing property '${reqField}'`);
  }
}

async function runLevel1(opts) {
  console.log(`=== L1 OFFLINE SMOKE (${opts.platform}) ===`);
  const workRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'qwen-l1-'));
  try {
    const env = buildIsolatedEnv(workRoot);
    const probeDir = path.join(workRoot, 'probe');
    fs.mkdirSync(probeDir, { recursive: true });

    // 1. Node runtime + full ICU + local fs check
    const major = Number(process.versions.node.split('.')[0]);
    assert(Number.isInteger(major) && major >= 22, `Node >=22 required, got ${process.versions.node}`);
    const zhMonth = new Intl.DateTimeFormat('zh-CN', { month: 'long', timeZone: 'UTC' }).format(new Date('2026-01-15T00:00:00Z'));
    assert(zhMonth.includes('一月') || zhMonth.includes('1月'), `full ICU data missing (zh-CN month formatted as '${zhMonth}')`);
    console.log(`L1 node: v${process.versions.node} (${process.arch}, zh-CN=${zhMonth})`);

    // 2. qwen --version & --help
    const qwen = resolveQwenCommand(opts);
    const verRes = await runCommand(qwen.cmd, [...qwen.prefixArgs, '--version'], { cwd: probeDir, env, timeoutMs: 30_000 });
    assert(!verRes.timedOut && !verRes.outTruncated && !verRes.errTruncated && verRes.signal === null && verRes.code === 0, `qwen --version failed: code=${verRes.code} sig=${verRes.signal} stderr=${safeInline(verRes.stderr)}`);
    const verOut = verRes.stdout.trim();
    assert(verOut === EXPECTED_QWEN_VERSION, `expected qwen version '${EXPECTED_QWEN_VERSION}', got '${safeInline(verOut)}'`);
    console.log(`L1 qwen --version: ${safeInline(verOut)}`);

    const helpRes = await runCommand(qwen.cmd, [...qwen.prefixArgs, '--help'], { cwd: probeDir, env, timeoutMs: 30_000 });
    assert(!helpRes.timedOut && !helpRes.outTruncated && !helpRes.errTruncated && helpRes.signal === null && helpRes.code === 0, `qwen --help failed: code=${helpRes.code} stderr=${safeInline(helpRes.stderr)}`);
    for (const flag of ['--bare', '--auth-type', '--openai-base-url', '--approval-mode']) {
      assert(helpRes.stdout.includes(flag), `qwen --help missing expected flag ${flag}`);
    }
    console.log('L1 qwen --help: ok');

    // 3. bash
    const bashRes = await runCommand('bash', ['-lc', 'echo bash_ok'], { cwd: probeDir, env, timeoutMs: 15_000 });
    assert(!bashRes.timedOut && !bashRes.outTruncated && !bashRes.errTruncated && bashRes.code === 0 && bashRes.stdout.trim() === 'bash_ok', `bash check failed: code=${bashRes.code} out=${safeInline(bashRes.stdout)}`);
    console.log('L1 bash: ok');

    // 4. git
    const gitRes = await runCommand('git', ['--version'], { cwd: probeDir, env, timeoutMs: 15_000 });
    assert(!gitRes.timedOut && !gitRes.outTruncated && !gitRes.errTruncated && gitRes.code === 0 && gitRes.stdout.includes('git version'), `git check failed: code=${gitRes.code}`);
    console.log(`L1 git: ${safeInline(gitRes.stdout.trim())}`);

    // 5. curl
    const curlRes = await runCommand('curl', ['--version'], { cwd: probeDir, env, timeoutMs: 15_000 });
    assert(!curlRes.timedOut && !curlRes.outTruncated && !curlRes.errTruncated && curlRes.code === 0 && curlRes.stdout.startsWith('curl '), `curl check failed: code=${curlRes.code}`);
    console.log(`L1 curl: ${safeInline(curlRes.stdout.split('\n')[0])}`);

    // 6. ripgrep
    const sampleFile = path.join(probeDir, 'sample.txt');
    fs.writeFileSync(sampleFile, 'alpha\nQWEN_RG_PROBE line2\n', 'utf8');
    try {
      const rgRes = await runCommand('rg', ['-n', 'QWEN_RG_PROBE', probeDir], { cwd: probeDir, env, timeoutMs: 15_000 });
      assert(!rgRes.timedOut && !rgRes.outTruncated && !rgRes.errTruncated && rgRes.code === 0 && rgRes.stdout.includes('sample.txt:2:QWEN_RG_PROBE'), `rg probe failed: code=${rgRes.code}`);
      console.log('L1 rg: ok');
    } catch (err) {
      if (opts.requireRg || err.code !== 'ENOENT') {
        throw err;
      }
      console.log('L1 rg: not installed on host (optional outside StarryOS guest)');
    }

    // 7. Loopback 127.0.0.1 bindability probe
    const probeSrv = http.createServer((_req, res) => { res.writeHead(200); res.end('ok'); });
    await new Promise((resolve, reject) => {
      probeSrv.once('error', reject);
      probeSrv.listen(0, '127.0.0.1', resolve);
    });
    const probePort = probeSrv.address().port;
    probeSrv.close();
    console.log(`L1 loopback: 127.0.0.1:${probePort} bindable`);

    console.log('QWEN_CODE_L1_PASSED');
  } catch (err) {
    console.error(`L1 ERROR: ${safeInline(err.message || err, 1000)}`);
    console.log('QWEN_CODE_L1_FAILED');
    throw err;
  } finally {
    fs.rmSync(workRoot, { recursive: true, force: true });
  }
}

async function runCase2A_Http429Retry(opts) {
  console.log('--- L2 Case 2A: HTTP 429 Retry-After recovery ---');
  const workRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'qwen-l2-429-'));
  let server = null;
  const pendingHandlers = new Set();
  try {
    const env = buildIsolatedEnv(workRoot);
    const projDir = path.join(workRoot, 'proj');
    fs.mkdirSync(projDir, { recursive: true });
    const promptNonce = crypto.randomBytes(6).toString('hex');
    const responseNonce = crypto.randomBytes(6).toString('hex');
    const expectedSummary = `RETRY_429_OK_${responseNonce}`;
    const errors = [];
    let reqCount = 0;
    let inFlight = 0;
    let firstReqBodyCanonical = null;
    let firstReqTimeMs = 0;
    let retryDelayMs = 0;

    server = http.createServer((req, res) => {
      const p = (async () => {
        inFlight += 1;
        try {
          if (inFlight !== 1) {
            errors.push(`concurrent request detected (inFlight=${inFlight})`);
          }
          const body = await readJsonBody(req);
          assertMockRequestHeadersAndPath(req, body);
          reqCount += 1;
          const canonical = JSON.stringify({ model: body.model, messages: body.messages, stream: body.stream });
          if (reqCount === 1) {
            firstReqBodyCanonical = canonical;
            firstReqTimeMs = performance.now();
            res.writeHead(429, { 'content-type': 'application/json', 'retry-after': '1' });
            res.end(JSON.stringify({ error: { message: 'synthetic rate limit', type: 'rate_limit_error', code: 'rate_limit_exceeded' } }));
            return;
          }
          if (reqCount === 2) {
            retryDelayMs = performance.now() - firstReqTimeMs;
            assert(
              canonical === firstReqBodyCanonical,
              'HTTP 429 retry request payload diverged from initial request',
            );
            assert(
              retryDelayMs >= 750,
              `HTTP 429 retry fired too early (${Math.round(retryDelayMs)}ms < 750ms for Retry-After: 1)`,
            );
            sendCompletionResponse(res, body, { id: 'cmpl-429-ok', text: expectedSummary });
            return;
          }
          errors.push(`unexpected extra request #${reqCount} in 429 retry case`);
          res.writeHead(500, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ error: { message: 'unexpected extra request' } }));
        } catch (err) {
          errors.push(`server error: ${err.message}`);
          if (!res.headersSent) {
            res.writeHead(500, { 'content-type': 'application/json' });
          }
          res.end(JSON.stringify({ error: { message: err.message } }));
        } finally {
          inFlight -= 1;
        }
      })();
      pendingHandlers.add(p);
      p.finally(() => pendingHandlers.delete(p));
    });

    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', resolve);
    });
    const port = server.address().port;

    const qwen = resolveQwenCommand(opts);
    const res = await runCommand(
      qwen.cmd,
      [
        ...qwen.prefixArgs,
        '--bare',
        '--safe-mode',
        '--auth-type', 'openai',
        '--openai-base-url', `http://127.0.0.1:${port}/v1`,
        '--openai-api-key', MOCK_API_KEY,
        '-m', MOCK_MODEL,
        '--approval-mode', 'yolo',
        '-o', 'json',
        '--max-wall-time', '240s',
        '--max-session-turns', '4',
        '--chat-recording=false',
        `Verify 429 retry recovery for request ${promptNonce}.`,
      ],
      { cwd: projDir, env, timeoutMs: 270_000 },
    );

    await stopServerAndDrain(server, pendingHandlers);
    server = null;

    assert(inFlight === 0, `server handlers still in flight after close: ${inFlight}`);
    assert(errors.length === 0, `mock server recorded errors: ${errors.join('; ')}`);
    assert(!res.timedOut && !res.outTruncated && !res.errTruncated && res.signal === null && res.code === 0, `qwen 429 run failed: code=${res.code} sig=${res.signal} timedOut=${res.timedOut} trunc=${res.outTruncated}/${res.errTruncated} stderr=${safeInline(res.stderr)}`);
    assert(reqCount === 2, `expected exactly 2 HTTP requests (429 + retry), got ${reqCount}`);
    validateJsonOutput(res.stdout, expectedSummary, 0);
    console.log(`L2 Case 2A passed (requests=${reqCount}, retryDelay=${Math.round(retryDelayMs)}ms, responseNonce=${responseNonce})`);
  } finally {
    await stopServerAndDrain(server, pendingHandlers);
    fs.rmSync(workRoot, { recursive: true, force: true });
  }
}

async function runCase2B_FileAndShellWorkflow(opts) {
  console.log('--- L2 Case 2B: 4-turn read_file -> edit -> run_shell_command workflow ---');
  const workRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'qwen-l2-wf-'));
  let server = null;
  const pendingHandlers = new Set();
  try {
    const env = buildIsolatedEnv(workRoot);
    const projDir = path.join(workRoot, 'proj');
    fs.mkdirSync(projDir, { recursive: true });

    const initialScript = '#!/bin/sh\necho hello\n';
    const editedScript = '#!/bin/sh\necho 你好\n';
    const greetingPath = path.join(projDir, 'greeting.sh');
    const sentinelPath = path.join(projDir, '.workflow-command-ok');
    fs.writeFileSync(greetingPath, initialScript, 'utf8');

    const nonce = crypto.randomBytes(8).toString('hex');
    const callReadId = `call_read_${nonce.slice(0, 6)}`;
    const callEditId = `call_edit_${nonce.slice(6, 12)}`;
    const callShellId = `call_shell_${nonce.slice(12, 16)}`;
    const expectedSummary = `QWEN_WORKFLOW_OK_${nonce}`;
    const promptText = `Update greeting.sh from hello to 你好 and verify execution (${nonce}).`;

    const errors = [];
    let turn = 0;
    let inFlight = 0;
    let savedEditToolMsgCanonical = null;

    server = http.createServer((req, res) => {
      const p = (async () => {
        inFlight += 1;
        try {
          if (inFlight !== 1) {
            errors.push(`concurrent request detected (inFlight=${inFlight})`);
          }
          const body = await readJsonBody(req);
          assertMockRequestHeadersAndPath(req, body);
          turn += 1;

          const toolMsgs = body.messages.filter((m) => m.role === 'tool');

          if (turn === 1) {
            const userMsgs = body.messages.filter((m) => m.role === 'user');
            const hasPrompt = userMsgs.some((m) => JSON.stringify(m.content).includes(nonce));
            assert(hasPrompt, 'Turn 1 user prompt missing expected run nonce');
            assert(toolMsgs.length === 0, `Turn 1 expected 0 tool messages, got ${toolMsgs.length}`);
            assertToolCallHistoryPrefix(body.messages, []);
            findRequiredTools(body.tools);
            console.log('L2 Case 2B turn 1: verified tools, issuing read_file');
            sendCompletionResponse(res, body, {
              id: 'cmpl-wf-1',
              toolCall: {
                id: callReadId,
                name: 'read_file',
                arguments: { file_path: greetingPath },
              },
            });
            return;
          }

          if (turn === 2) {
            assert(toolMsgs.length === 1, `Turn 2 expected 1 tool message, got ${toolMsgs.length}`);
            assertToolCallHistoryPrefix(body.messages, [{ id: callReadId, name: 'read_file' }]);
            validateReadToolResult(toolMsgs[0], callReadId, initialScript);
            console.log('L2 Case 2B turn 2: verified read_file result, issuing edit');
            sendCompletionResponse(res, body, {
              id: 'cmpl-wf-2',
              toolCall: {
                id: callEditId,
                name: 'edit',
                arguments: {
                  file_path: greetingPath,
                  old_string: 'echo hello',
                  new_string: 'echo 你好',
                },
              },
            });
            return;
          }

          if (turn === 3) {
            assert(toolMsgs.length === 2, `Turn 3 expected 2 tool messages, got ${toolMsgs.length}`);
            assertToolCallHistoryPrefix(body.messages, [
              { id: callReadId, name: 'read_file' },
              { id: callEditId, name: 'edit' },
            ]);
            validateReadToolResult(toolMsgs[0], callReadId, initialScript);
            validateEditToolResult(toolMsgs[1], callEditId, greetingPath, editedScript, sentinelPath);
            savedEditToolMsgCanonical = JSON.stringify(toolMsgs[1]);
            console.log('L2 Case 2B turn 3: verified edit on disk, issuing run_shell_command');
            sendCompletionResponse(res, body, {
              id: 'cmpl-wf-3',
              toolCall: {
                id: callShellId,
                name: 'run_shell_command',
                arguments: {
                  command: `sh greeting.sh && printf '%s\\n' '${nonce}' > '${sentinelPath}'`,
                },
              },
            });
            return;
          }

          if (turn === 4) {
            assert(toolMsgs.length === 3, `Turn 4 expected 3 tool messages, got ${toolMsgs.length}`);
            assertToolCallHistoryPrefix(body.messages, [
              { id: callReadId, name: 'read_file' },
              { id: callEditId, name: 'edit' },
              { id: callShellId, name: 'run_shell_command' },
            ]);
            validateReadToolResult(toolMsgs[0], callReadId, initialScript);
            assert(
              JSON.stringify(toolMsgs[1]) === savedEditToolMsgCanonical,
              'Turn 4 edit tool message history diverged from Turn 3 verified message',
            );
            validateShellToolResult(toolMsgs[2], callShellId, '你好', sentinelPath, nonce);
            console.log('L2 Case 2B turn 4: verified shell output and sentinel, sending final summary');
            sendCompletionResponse(res, body, {
              id: 'cmpl-wf-4',
              text: expectedSummary,
            });
            return;
          }

          errors.push(`unexpected extra turn #${turn}`);
          res.writeHead(500, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ error: { message: `unexpected extra turn #${turn}` } }));
        } catch (err) {
          errors.push(`turn ${turn} error: ${err.message}`);
          if (!res.headersSent) {
            res.writeHead(500, { 'content-type': 'application/json' });
          }
          res.end(JSON.stringify({ error: { message: err.message } }));
        } finally {
          inFlight -= 1;
        }
      })();
      pendingHandlers.add(p);
      p.finally(() => pendingHandlers.delete(p));
    });

    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', resolve);
    });
    const port = server.address().port;

    const qwen = resolveQwenCommand(opts);
    const res = await runCommand(
      qwen.cmd,
      [
        ...qwen.prefixArgs,
        '--bare',
        '--safe-mode',
        '--auth-type', 'openai',
        '--openai-base-url', `http://127.0.0.1:${port}/v1`,
        '--openai-api-key', MOCK_API_KEY,
        '-m', MOCK_MODEL,
        '--approval-mode', 'yolo',
        '-o', 'json',
        '--max-wall-time', '420s',
        '--max-session-turns', '8',
        '--chat-recording=false',
        promptText,
      ],
      { cwd: projDir, env, timeoutMs: 450_000 },
    );

    await stopServerAndDrain(server, pendingHandlers);
    server = null;

    assert(inFlight === 0, `server handlers still in flight after close: ${inFlight}`);
    assert(errors.length === 0, `mock server recorded errors: ${errors.join('; ')}`);
    assert(!res.timedOut && !res.outTruncated && !res.errTruncated && res.signal === null && res.code === 0, `qwen workflow failed: code=${res.code} sig=${res.signal} timedOut=${res.timedOut} trunc=${res.outTruncated}/${res.errTruncated} stderr=${safeInline(res.stderr)}`);
    assert(turn === 4, `expected exactly 4 completed turns, got ${turn}`);
    validateJsonOutput(res.stdout, expectedSummary, 3);

    // Final independent on-disk checks (never trust LLM text or exit code alone)
    const finalScript = fs.readFileSync(greetingPath, 'utf8');
    assert(finalScript === editedScript, `final greeting.sh mismatch: ${JSON.stringify(finalScript)}`);
    const finalSentinel = fs.readFileSync(sentinelPath, 'utf8');
    assert(finalSentinel === `${nonce}\n`, `final sentinel mismatch: ${JSON.stringify(finalSentinel)}`);

    console.log(`L2 Case 2B passed (turns=${turn}, tools=3/3, nonce=${nonce})`);
  } finally {
    await stopServerAndDrain(server, pendingHandlers);
    fs.rmSync(workRoot, { recursive: true, force: true });
  }
}

async function runLevel2(opts) {
  console.log(`=== L2 MOCK-LLM WORKFLOW (${opts.platform}) ===`);
  try {
    await runCase2A_Http429Retry(opts);
    await runCase2B_FileAndShellWorkflow(opts);
    console.log('QWEN_CODE_L2_PASSED');
  } catch (err) {
    console.error(`L2 ERROR: ${safeInline(err.message || err, 1000)}`);
    console.log('QWEN_CODE_L2_FAILED');
    throw err;
  }
}

function assertThrows(fn, label) {
  let threw = false;
  try {
    fn();
  } catch {
    threw = true;
  }
  assert(threw, `fault-injection check '${label}' MUST fail, but unexpectedly passed`);
  console.log(`SELF-TEST REJECTED AS EXPECTED: ${label}`);
}

function runFaultInjectionSelfTest() {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'qwen-fault-'));
  try {
    const targetPath = path.join(tmpDir, 'greeting.sh');
    const sentinelPath = path.join(tmpDir, '.workflow-command-ok');
    fs.writeFileSync(targetPath, '#!/bin/sh\necho hello\n', 'utf8');

    // 1. Wrong tool_call_id must fail
    assertThrows(
      () => validateReadToolResult({ role: 'tool', tool_call_id: 'wrong_id', content: '#!/bin/sh\necho hello\n' }, 'expected_id', '#!/bin/sh\necho hello\n'),
      'mismatched tool_call_id',
    );

    // 2. Edit reports success text, but file on disk was NOT actually edited
    assertThrows(
      () => validateEditToolResult(
        { role: 'tool', tool_call_id: 'call_e', content: `The file: ${targetPath} has been updated.` },
        'call_e',
        targetPath,
        '#!/bin/sh\necho 你好\n',
        sentinelPath,
      ),
      'edit claimed success without modifying disk file',
    );

    // 3. Shell output is correct ("你好"), but Exit Code is non-zero
    fs.writeFileSync(sentinelPath, 'abc123\n', 'utf8');
    assertThrows(
      () => validateShellToolResult(
        {
          role: 'tool',
          tool_call_id: 'call_s',
          content: 'Output (stdout and stderr combined): 你好\nExecution Error: (none)\nExit Code: 1\nSignal: (none)\n',
        },
        'call_s',
        '你好',
        sentinelPath,
        'abc123',
      ),
      'shell output correct but non-zero exit code',
    );

    // 4. Shell output is correct and Exit Code says 0, but Signal is non-(none)
    assertThrows(
      () => validateShellToolResult(
        {
          role: 'tool',
          tool_call_id: 'call_s',
          content: 'Output (stdout and stderr combined): 你好\nExecution Error: (none)\nExit Code: 0\nSignal: SIGKILL\n',
        },
        'call_s',
        '你好',
        sentinelPath,
        'abc123',
      ),
      'shell terminated by signal',
    );

    // 5. Shell exited 0 and printed 你好, but sentinel file missing or wrong nonce
    fs.unlinkSync(sentinelPath);
    assertThrows(
      () => validateShellToolResult(
        {
          role: 'tool',
          tool_call_id: 'call_s',
          content: 'Output (stdout and stderr combined): 你好\nExecution Error: (none)\nExit Code: 0\nSignal: (none)\n',
        },
        'call_s',
        '你好',
        sentinelPath,
        'abc123',
      ),
      'shell exited 0 without writing nonce sentinel',
    );

    // 6. Shell output has extra unexpected trailing lines after 你好
    fs.writeFileSync(sentinelPath, 'abc123\n', 'utf8');
    assertThrows(
      () => validateShellToolResult(
        {
          role: 'tool',
          tool_call_id: 'call_s',
          content: 'Output (stdout and stderr combined): 你好\nunexpected stderr line\nExecution Error: (none)\nExit Code: 0\nSignal: (none)\n',
        },
        'call_s',
        '你好',
        sentinelPath,
        'abc123',
      ),
      'shell output had extra trailing lines',
    );

    // 7. JSON output contains a second error result event after a success result
    assertThrows(
      () => validateJsonOutput(
        JSON.stringify([
          { type: 'system', subtype: 'init', qwen_code_version: EXPECTED_QWEN_VERSION },
          { type: 'result', subtype: 'success', is_error: false, result: 'OK', stats: { tools: { totalCalls: 0, totalSuccess: 0, totalFail: 0 } } },
          { type: 'result', subtype: 'error', is_error: true, result: 'ERR', stats: { tools: { totalCalls: 0, totalSuccess: 0, totalFail: 0 } } },
        ]),
        'OK',
        0,
      ),
      'duplicate/trailing error result event in JSON output',
    );

    // 8. JSON output expected 0 tool calls but had unexpected tool call
    assertThrows(
      () => validateJsonOutput(
        JSON.stringify([
          { type: 'system', subtype: 'init', qwen_code_version: EXPECTED_QWEN_VERSION },
          { type: 'result', subtype: 'success', is_error: false, result: 'OK', stats: { tools: { totalCalls: 1, totalSuccess: 1, totalFail: 0 } } },
        ]),
        'OK',
        0,
      ),
      'unexpected tool call in zero-tool-call case',
    );

    // 9. Shell output has conflicting duplicate Exit Code lines
    assertThrows(
      () => validateShellToolResult(
        {
          role: 'tool',
          tool_call_id: 'call_s',
          content: 'Output (stdout and stderr combined): 你好\nExecution Error: (none)\nExit Code: 0\nSignal: (none)\nExit Code: 1\n',
        },
        'call_s',
        '你好',
        sentinelPath,
        'abc123',
      ),
      'conflicting duplicate Exit Code lines in shell result',
    );

    console.log('FAULT_INJECTION_SELF_TEST_PASSED');
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.selfTestFaultInjection) {
    runFaultInjectionSelfTest();
    return;
  }

  let ok = true;
  try {
    if (opts.mode === 'all' || opts.mode === 'l1') {
      await runLevel1(opts);
    }
    if (opts.mode === 'all' || opts.mode === 'l2') {
      await runLevel2(opts);
    }
  } catch {
    ok = false;
  }

  if (ok) {
    console.log('ALL_TESTS_DONE');
    process.exit(0);
  } else {
    console.log('ALL_TESTS_FAILED');
    process.exit(1);
  }
}

main().catch((err) => {
  console.error(err.stack || err.message);
  console.log('ALL_TESTS_FAILED');
  process.exit(1);
});
