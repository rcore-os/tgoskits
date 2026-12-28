'use strict';

// Directed node --watch test. Only runGroup owns cleanup and only main reports a verdict.
const { spawn } = require('node:child_process');
const { setTimeout: sleep } = require('node:timers/promises');
const { performance } = require('node:perf_hooks');
const fs = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const crypto = require('node:crypto');

const NODE_BIN = process.env.NODE || 'node';
const TARGET_SOURCE = process.env.TARGET_SOURCE || path.join(__dirname, 'watch-service-target.cjs');
const WORK_ROOT = process.env.WORK_ROOT || os.tmpdir();

function envInt(name, def) {
  const raw = process.env[name];
  if (raw === undefined || raw === '') return def;
  const v = Number(raw);
  return Number.isSafeInteger(v) && v > 0 ? v : def;
}

const START_TIMEOUT_S = envInt('START_TIMEOUT', 90);
const RESTART_TIMEOUT_S = envInt('RESTART_TIMEOUT', 90);
const QUIET_SECS = envInt('QUIET_SECS', 8);
const OLD_PID_TIMEOUT_S = envInt('OLD_PID_TIMEOUT', 30);
const REAP_TIMEOUT_S = envInt('REAP_TIMEOUT', 15);
const KILL_GRACE_TIMEOUT_S = envInt('KILL_GRACE_TIMEOUT', 4);
const CLEANUP_TIMEOUT_S = envInt('CLEANUP_TIMEOUT', 30);
const REQ_TIMEOUT_S = envInt('REQ_TIMEOUT', 8);
const BIND_TIMEOUT_S = envInt('BIND_TIMEOUT', 8);
const WATCHER_TERM_WAIT_S = envInt('WATCHER_TERM_WAIT', 5);
const GROUP_SAFETY_S = envInt('GROUP_SAFETY_TIMEOUT',
  START_TIMEOUT_S + RESTART_TIMEOUT_S + QUIET_SECS + OLD_PID_TIMEOUT_S + 120);
const SCENARIO_SAFETY_S = envInt('SCENARIO_SAFETY_TIMEOUT', 2 * GROUP_SAFETY_S + 60);

const out = line => console.log(line);
const now = () => performance.now();
const end = seconds => now() + seconds * 1000;
const remaining = deadline => Math.max(0, Math.ceil(deadline - now()));
const stop = new AbortController();

function check(ok, message) {
  if (!ok) throw new Error(message);
}

// Stop requests cancel work, never the cleanup already in progress.
function cancel(reason, interrupted = false) {
  if (stop.signal.aborted) return;
  out(`WATCHSRV ${reason}`);
  const err = new Error(reason);
  if (interrupted) err.name = 'Interrupt';
  stop.abort(err);
}

async function main() {
  out(`WATCHSRV node ${process.versions.node} target_source=${TARGET_SOURCE}`);
  process.on('SIGINT', () => cancel('INTERRUPT signal=INT', true));
  process.on('SIGTERM', () => cancel('INTERRUPT signal=TERM', true));
  const deadline = end(SCENARIO_SAFETY_S);
  const a = await runGroup('A', deadline);
  const b = a === 'PASS' ? await runGroup('B', deadline) : 'NOT_RUN';
  const pass = Number(a === 'PASS') + Number(b === 'PASS');
  const total = b === 'NOT_RUN' ? 1 : 2;
  out(`WATCHSRV RESULTS: PASS=${pass} FAIL=${total - pass} SKIP=0 TOTAL=${total}`);
  out(`WATCHSRV RESULT_SUMMARY control=${a} formal=${b}`);
  out(pass === 2 ? 'TEST PASSED' : 'TEST FAILED');
  process.exitCode = pass === 2 ? 0 : 1;
}

async function runGroup(group, scenarioEnd) {
  const ctx = { group, owned: new Map(), candidates: new Set() };
  const deadline = Math.min(scenarioEnd, end(GROUP_SAFETY_S));
  const timer = setTimeout(() => cancel('FAIL safety_timeout'), remaining(deadline));
  let failure;
  let clean = false;
  try {
    stop.signal.throwIfAborted();
    check(now() < deadline, 'safety_timeout');
    await prepareGroup(ctx);
    const first = await startAndConfirmV1(ctx);
    if (group === 'A') await assertStableV1(ctx, first);
    else await editAndAssertV2(ctx, first);
    assertWatcher(ctx);
  } catch (err) {
    failure = err.message || String(err) || 'unexpected_failure';
    out(`WATCHSRV FAIL group=${group} reason=[${failure}]`);
  } finally {
    const reason = failure || (group === 'A' ? 'control_complete' : 'formal_complete');
    try {
      clean = await cleanupGroup(ctx, reason);
    } catch (err) {
      out(`WATCHSRV CLEANUP_FAIL group=${group} work=[${ctx.work}] error=[${err.message}]`);
    }
    clearTimeout(timer);
    ctx.watcher?.unref();
  }
  if (!clean) return 'CLEANUP_FAIL';
  if (stop.signal.aborted) return stop.signal.reason.name === 'Interrupt' ? 'INTERRUPTED' : 'FAIL';
  if (now() >= deadline) {
    out(`WATCHSRV FAIL group=${group} reason=[safety_timeout]`);
    return 'FAIL';
  }
  return failure ? 'FAIL' : 'PASS';
}

async function prepareGroup(ctx) {
  fs.mkdirSync(WORK_ROOT, { recursive: true });
  ctx.work = fs.mkdtempSync(path.join(WORK_ROOT, `watchsrv-${ctx.group}-`));
  ctx.targetPath = path.join(ctx.work, 'watch-service-target.cjs');
  ctx.records = path.join(ctx.work, 'owned-records.jsonl');
  ctx.token = crypto.randomBytes(16).toString('hex');
  ctx.runId = `${ctx.group}-${process.pid}-${ctx.token.slice(0, 8)}`;
  fs.copyFileSync(TARGET_SOURCE, ctx.targetPath);
  ctx.inode = fs.statSync(ctx.targetPath).ino;
  const base = ctx.group === 'A' ? 40000 : 45000;
  for (let i = 0; i < 25; i++) {
    const port = base + (process.pid + i * 37) % 4900;
    if (await bindProbe(port) === 'FREE') {
      ctx.port = port;
      out(`WATCHSRV run=${ctx.group} port=${port} run_id=${ctx.runId} work=[${ctx.work}]`);
      return;
    }
  }
  throw new Error('no_free_port');
}

async function startAndConfirmV1(ctx) {
  stop.signal.throwIfAborted();
  const deadline = end(START_TIMEOUT_S);
  startWatcher(ctx);
  const until = Math.min(deadline, end(3));
  while (status(ctx.watcher.pid).state === 'unknown' && now() < until) {
    await pause(50, until);
  }
  assertWatcher(ctx);
  ctx.verifiedGroup = ctx.watcher.pid;
  const first = await confirmVersion(ctx, 'V1', deadline);
  await assertResponse(ctx, first);
  return first;
}

function startWatcher(ctx) {
  const fd = fs.openSync(path.join(ctx.work, 'watcher.log'), 'a');
  try {
    const watcher = spawn(NODE_BIN, ['--watch', '--watch-preserve-output', ctx.targetPath], {
      cwd: ctx.work, detached: true, stdio: ['ignore', fd, fd],
      env: { ...process.env, WATCH_SERVICE_PORT: String(ctx.port), WATCH_SERVICE_RUN_ID: ctx.runId,
        WATCHSRV_OWNER_TOKEN: ctx.token, WATCHSRV_RECORD_FILE: ctx.records },
    });
    ctx.watcher = watcher;
    watcher.on('error', err => { ctx.watcherError = err.message; });
    watcher.once('exit', (code, signal) => {
      ctx.exited = true;
      out(`WATCHSRV watcher_pid=${watcher.pid} exited code=${code} signal=${signal}`);
    });
    check(watcher.pid > 1, 'watcher_spawn_failed');
  } finally {
    fs.closeSync(fd);
  }
}

function assertWatcher(ctx) {
  stop.signal.throwIfAborted();
  const pid = ctx.watcher.pid;
  const st = status(pid);
  check(!ctx.exited && !ctx.watcherError && st.state === 'alive' &&
    st.ppid === process.pid && st.pgid === pid && st.sid === pid && hasToken(ctx, pid),
    `watcher_ownership_unconfirmed:${pid}:${ctx.watcherError || st.state}`);
}

async function assertStableV1(ctx, first) {
  const until = end(QUIET_SECS);
  do {
    await pause(400, until);
    await assertResponse(ctx, first);
  } while (now() < until);
  out(`WATCHSRV RESULT group=A watcher_pid=${ctx.watcher.pid} port=${ctx.port} stable_pid=${first.pid}`);
}

async function editAndAssertV2(ctx, first) {
  stop.signal.throwIfAborted();
  const before = fs.readFileSync(ctx.targetPath, 'utf8');
  const edited = before.replace("const MARKER = 'V1';", "const MARKER = 'V2';");
  check(edited !== before, 'missing_V1_marker');
  const deadline = end(RESTART_TIMEOUT_S);
  fs.writeFileSync(ctx.targetPath, edited);
  const after = fs.readFileSync(ctx.targetPath, 'utf8');
  check(after === edited && fs.statSync(ctx.targetPath).ino === ctx.inode, 'in_place_edit_failed');

  const second = await confirmVersion(ctx, 'V2', deadline);
  check(first.pid !== second.pid, 'v2_same_pid_as_old');
  await assertResponse(ctx, second);
  check(await bindProbe(ctx.port) === 'EADDRINUSE', 'port_not_exclusive');
  const until = end(OLD_PID_TIMEOUT_S);
  while (status(first.pid).state === 'alive' && now() < until) await pause(100, until);
  check(status(first.pid).state === 'exited' && now() < until, 'old_pid_exit_not_proven');
  out(`WATCHSRV RESULT group=B inode=${ctx.inode} watcher_pid=${ctx.watcher.pid} old_pid=${first.pid} new_pid=${second.pid} port=${ctx.port} old_exit=observed`);
}

function pause(ms, deadline) {
  return sleep(Math.min(ms, remaining(deadline)), undefined, { signal: stop.signal });
}

// Only inspect the direct watcher and PIDs reported by this run's service.
function status(pid) {
  if (!Number.isSafeInteger(pid) || pid <= 1) return { state: 'unknown' };
  try {
    const raw = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
    const fields = raw.slice(raw.lastIndexOf(')') + 2).trim().split(/\s+/);
    if (!raw.startsWith(`${pid} (`) || !raw.includes(')') || !/^\d+$/.test(fields[19]) ||
        !/^[A-Za-z]$/.test(fields[0])) return { state: 'unknown' };
    return { state: fields[0] === 'Z' ? 'exited' : 'alive', ppid: +fields[1],
      pgid: +fields[2], sid: +fields[3], start: fields[19] };
  } catch (err) {
    return { state: ['ENOENT', 'ESRCH'].includes(err.code) ? 'exited' : 'unknown' };
  }
}

function hasToken(ctx, pid) {
  try {
    return fs.readFileSync(`/proc/${pid}/environ`, 'utf8').split('\0')
      .includes(`WATCHSRV_OWNER_TOKEN=${ctx.token}`);
  } catch {
    return false;
  }
}

function records(ctx) {
  try {
    return fs.readFileSync(ctx.records, 'utf8').trim().split('\n').filter(Boolean).map(line => JSON.parse(line));
  } catch (err) {
    if (err.code === 'ENOENT') return [];
    throw err;
  }
}

function register(ctx, pid, parent, start) {
  ctx.candidates.add(pid);
  const st = status(pid);
  const group = ctx.watcher.pid;
  check(st.state === 'alive' && st.ppid === parent && st.pgid === group && st.sid === group &&
    (!start || st.start === start) && hasToken(ctx, pid), `ownership_unconfirmed:pid=${pid}`);
  ctx.owned.set(pid, st.start);
}

async function confirmVersion(ctx, marker, deadline) {
  // The target reports after listen(). Never infer process ownership from HTTP.
  while (now() < deadline) {
    assertWatcher(ctx);
    const matches = records(ctx).filter(r => r.marker === marker);
    if (matches.length) {
      const r = matches[0];
      ctx.candidates.add(r.pid);
      check(matches.length === 1 && r.kind === 'service' && r.ppid === ctx.watcher.pid &&
        r.runid === ctx.runId && r.port === ctx.port && r.token === ctx.token && r.starttime &&
        r.pgid === ctx.watcher.pid, `invalid_service_record:${marker}`);
      register(ctx, r.pid, ctx.watcher.pid, r.starttime);
      for (const child of r.children) register(ctx, child, r.pid);
      out(`WATCHSRV run=${ctx.group} ownership OK watcher_pid=${ctx.watcher.pid} service_pid=${r.pid} marker=${marker}`);
      await assertResponse(ctx, r, deadline);
      return r;
    }
    await pause(100, deadline);
  }
  throw new Error(`${marker}_deadline_exceeded`);
}

async function assertResponse(ctx, service, stageEnd = Infinity) {
  assertWatcher(ctx);
  const deadline = Math.min(stageEnd, end(REQ_TIMEOUT_S));
  check(now() < deadline, 'stage_deadline_exceeded');
  const signal = AbortSignal.any([stop.signal, AbortSignal.timeout(remaining(deadline))]);
  const body = await new Promise((resolve, reject) => {
    const req = http.get({host: '127.0.0.1', port: ctx.port, agent: false, signal}, res => {
      let data = '';
      res.setEncoding('utf8');
      res.on('data', chunk => {
        data += chunk;
        if (data.length > 1024) res.destroy(new Error('oversized_response'));
      });
      res.on('error', reject);
      res.on('aborted', () => reject(new Error('response_aborted')));
      res.on('end', () => {
        if (res.statusCode === 200 && res.complete) resolve(data);
        else reject(new Error(`bad_HTTP_response:${res.statusCode}`));
      });
    });
    req.on('error', err => reject(signal.aborted ? new Error('http_deadline_or_interrupt') : err));
  });
  check(now() < deadline, 'response_deadline_exceeded');
  check(body === `${service.marker}:${service.pid}:${ctx.runId}:${ctx.port}`, `invalid_response:${body}`);
  out(`WATCHSRV http group=${ctx.group} response=[${body}]`);
}

async function bindProbe(port, cleanupEnd) {
  const deadline = Math.min(cleanupEnd ?? Infinity, end(BIND_TIMEOUT_S));
  check(now() < deadline, 'bind_deadline_exceeded');
  const server = net.createServer();
  const timeout = AbortSignal.timeout(remaining(deadline));
  const signal = cleanupEnd ? timeout : AbortSignal.any([stop.signal, timeout]);
  const result = await new Promise((resolve, reject) => {
    const aborted = () => reject(new Error('bind_timeout_or_interrupt'));
    signal.addEventListener('abort', aborted, { once: true });
    server.once('error', err => {
      signal.removeEventListener('abort', aborted);
      if (err.code === 'EADDRINUSE') resolve(err.code);
      else reject(err);
    });
    server.listen({ host: '127.0.0.1', port, exclusive: true, signal }, () => {
      server.close(err => {
        signal.removeEventListener('abort', aborted);
        if (err) reject(err);
        else resolve('FREE');
      });
    });
  });
  check(now() < deadline, 'bind_deadline_exceeded');
  out(`WATCHSRV port_check port=${port} result=[${result}]`);
  return result;
}

// Stop the direct child by handle. For reported processes, revalidate the
// original identity and execution group immediately before each signal.
async function stopProcess(ctx, pid, deadline) {
  const direct = pid === ctx.watcher.pid;
  const exited = () => direct ? ctx.exited : status(pid).state === 'exited';
  for (const sig of ['SIGTERM', 'SIGKILL']) {
    if (exited() || now() >= deadline) return;
    if (!direct) {
      const st = status(pid);
      if (st.state !== 'alive' || st.start !== ctx.owned.get(pid) ||
          st.pgid !== ctx.watcher.pid || st.sid !== ctx.watcher.pid || !hasToken(ctx, pid)) {
        out(`WATCHSRV cleanup: pid=${pid} signal=[refused:ownership_unproven]`);
        return;
      }
    }
    try {
      const sent = direct ? ctx.watcher.kill(sig) : process.kill(pid, sig);
      out(`WATCHSRV cleanup: pid=${pid} signal=${sig} sent=${sent}`);
    } catch (err) {
      out(`WATCHSRV cleanup: pid=${pid} signal=${sig} error=${err.code}`);
    }
    const grace = direct ? WATCHER_TERM_WAIT_S : REAP_TIMEOUT_S;
    const until = Math.min(deadline, end(sig === 'SIGTERM' ? grace : KILL_GRACE_TIMEOUT_S));
    while (!exited() && now() < until) await sleep(Math.min(50, remaining(until)));
  }
}

// A service can spawn after registration. Probe the verified group without
// signalling its members: a surviving group alone cannot prove ownership.
async function checkGroupEmpty(pgid, problems, deadline) {
  if (!Number.isSafeInteger(pgid) || pgid <= 1 || pgid > 0x7fffffff) {
    out(`WATCHSRV cleanup: group_probe pgid=${pgid} result=unconfirmed error=invalid_pgid`);
    problems.push(`group_unconfirmed:${pgid}:invalid_pgid`);
    return;
  }
  // This brief recheck covers only reaping already in progress within the
  // original cleanup deadline. It never waits for a live descendant to exit.
  const until = Math.min(deadline, now() + 200);
  for (;;) {
    try {
      const returned = process.kill(-pgid, 0);
      out(`WATCHSRV cleanup: group_probe pgid=${pgid} result=present return=${returned}`);
      if (now() >= until) {
        problems.push(`group_not_empty:${pgid}`);
        return;
      }
    } catch (err) {
      const code = err.code || err.message || 'unknown';
      if (code === 'ESRCH') {
        out(`WATCHSRV cleanup: group_probe pgid=${pgid} result=empty error=ESRCH`);
        return;
      }
      out(`WATCHSRV cleanup: group_probe pgid=${pgid} result=unconfirmed error=${code}`);
      problems.push(`group_unconfirmed:${pgid}:${code}`);
      return;
    }
    await sleep(Math.min(50, remaining(until)));
  }
}

async function cleanupGroup(ctx, reason) {
  const deadline = end(CLEANUP_TIMEOUT_S);
  out(`WATCHSRV cleanup: begin group=${ctx.group} reason=[${reason}]`);
  const problems = [];
  const watcher = ctx.watcher?.pid;
  if (watcher) {
    await stopProcess(ctx, watcher, deadline);
    for (const pid of ctx.owned.keys()) await stopProcess(ctx, pid, deadline);
    if (!ctx.exited) problems.push(`watcher_not_reaped:${watcher}`);
    // A stop can race with service registration. Late records are evidence
    // for the final check only and never authorize a signal.
    for (const r of records(ctx)) {
      ctx.candidates.add(r.pid);
      for (const pid of r.children) ctx.candidates.add(pid);
    }
    for (const pid of ctx.candidates) {
      const state = status(pid).state;
      if (state !== 'exited') problems.push(`unresolved_pid:${pid}:${state}`);
    }
  }
  if (ctx.port) {
    try {
      if (await bindProbe(ctx.port, deadline) !== 'FREE') problems.push('port_in_use');
    } catch (err) {
      problems.push(err.message);
    }
  }
  if (ctx.watcher) {
    if (ctx.verifiedGroup) await checkGroupEmpty(ctx.verifiedGroup, problems, deadline);
    else problems.push('watcher_group_unverified');
  }
  if (ctx.work && !problems.length && now() < deadline) {
    try {
      fs.rmSync(ctx.work, { recursive: true });
      check(!fs.lstatSync(ctx.work, { throwIfNoEntry: false }), 'workdir_still_exists');
    } catch (err) {
      problems.push(`workdir_not_released:${err.code || err.message}`);
    }
  }
  const exists = ctx.work && fs.existsSync(ctx.work);
  if (exists && !problems.length) problems.push('workdir_still_exists');
  if (now() >= deadline) problems.push('cleanup_deadline_exceeded');
  if (problems.length) {
    const detail = `WATCHSRV CLEANUP_FAIL group=${ctx.group} problems=[${problems}] work=[${ctx.work}] exists=${!!exists}`;
    out(detail);
    if (exists) {
      fs.writeFileSync(path.join(ctx.work, 'cleanup-diagnostics.txt'),
        JSON.stringify({ detail, reason, watcher, verified_group: ctx.verifiedGroup,
          owned: [...ctx.owned], port: ctx.port }) + '\n', { flag: 'wx' });
    }
    return false;
  }
  out(`WATCHSRV cleanup: verified_clean group=${ctx.group} port=${ctx.port || 'unused'} workdir=${ctx.work ? 'removed' : 'not_created'}`);
  return true;
}

main().catch(err => {
  out(`WATCHSRV FAIL driver=${err.message}`);
  out('TEST FAILED');
  process.exitCode = 1;
});
