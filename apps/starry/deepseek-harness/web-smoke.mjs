import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { promisify } from 'node:util';
import pty from 'node-pty';

async function waitForLoginUrl(server) {
    const lines = createInterface({ input: server.stdout });
    const timeout = setTimeout(() => lines.close(), 600_000);
    try {
        for await (const line of lines) {
            const match = /^dsh web: (http:\/\/127\.0\.0\.1:\d+\/\?token=\S+)$/.exec(line);
            if (match) return new URL(match[1]);
            if (!line.includes('token=')) console.log(line);
        }
        throw new Error('DSH did not announce a Web login URL');
    } finally {
        clearTimeout(timeout);
        lines.close();
        server.stdout.resume();
    }
}

async function checkWeb(loginUrl) {
    const exchange = await fetch(loginUrl, {
        redirect: 'manual',
        signal: AbortSignal.timeout(60_000),
    });
    assert.equal(exchange.status, 303, 'login token exchange status');
    const cookie = exchange.headers.get('set-cookie')?.split(';')[0];
    assert.ok(cookie, 'DSH must issue a session cookie');
    await exchange.body?.cancel();

    const index = await fetch(loginUrl.origin, {
        headers: { cookie },
        signal: AbortSignal.timeout(60_000),
    });
    assert.equal(index.status, 200, 'authenticated Web UI status');
    const script = /<script\b[^>]*\ssrc="(\.\/assets\/[^"]+\.js)"/.exec(await index.text());
    assert.ok(script, 'Web UI HTML must reference its bundled script');

    const assetUrl = new URL(script[1], loginUrl.origin);
    assert.equal(assetUrl.origin, loginUrl.origin, 'Web UI bundle must be served by DSH');
    const asset = await fetch(assetUrl, {
        headers: { cookie },
        signal: AbortSignal.timeout(120_000),
    });
    assert.equal(asset.status, 200, 'Web UI bundle status');
    assert.match(asset.headers.get('content-type') ?? '', /javascript/, 'Web UI bundle MIME type');
    assert.ok((await asset.arrayBuffer()).byteLength > 0, 'Web UI bundle must not be empty');
}

async function checkTerminal(cwd) {
    const terminal = pty.spawn('bash', ['-c', '[[ -t 0 && -t 1 ]] && pwd -P'], { cwd });
    let output = '';
    terminal.onData((data) => { output += data; });
    const timeout = setTimeout(() => terminal.kill('SIGKILL'), 15_000);
    try {
        const { exitCode, signal } = await new Promise((resolve) => terminal.onExit(resolve));
        assert.ok(!signal && exitCode === 0, `Bash PTY exited with code ${exitCode}, signal ${signal}`);
        assert.equal(output.trim(), cwd, 'Bash must run in the requested workspace');
    } finally {
        clearTimeout(timeout);
    }
}

async function main() {
    const dshHome = await mkdtemp(join(tmpdir(), 'dsh-smoke-'));
    try {
        const run = promisify(execFile);
        const env = { PATH: process.env.PATH, HOME: dshHome, DSH_HOME: dshHome, DSH_TELEMETRY_DISABLED: '1' };
        const { dependencies } = JSON.parse(await readFile(new URL('./package.json', import.meta.url), 'utf8'));
        const version = await run('dsh', ['--version'], { env, timeout: 60_000 });
        assert.equal(version.stdout.trim(), dependencies['@deepseek-ai/dsh'], 'DSH CLI version');

        await checkTerminal(dshHome);

        const server = spawn('dsh', ['web', '--no-open', '--host', '127.0.0.1', '--port', '0'], {
            env,
            stdio: ['ignore', 'pipe', 'inherit'],
        });
        const closed = new Promise((resolve) => server.once('close', resolve));
        server.on('error', (error) => console.error(error));
        try {
            await checkWeb(await waitForLoginUrl(server));
        } finally {
            server.kill('SIGKILL');
            await closed;
        }
    } finally {
        await rm(dshHome, { recursive: true, force: true });
    }
}

try {
    await main();
    console.log('DSH_WEB_PASSED');
} catch (error) {
    console.error(error);
    console.error('DSH_WEB_FAILED');
    process.exitCode = 1;
}
