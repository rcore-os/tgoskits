"""Bound the lifetime of one regression batch, including detached Linux PTYs."""
import ctypes
import os
from pathlib import Path
import signal
import subprocess
import time


def enable_subreaper():
    # This standalone runner starts only the suite after becoming a subreaper.
    # If a shell or driver dies, even setsid() descendants are reparented here.
    if Path('/proc/thread-self/children').read_text().strip():
        raise RuntimeError('supervisor requires a dedicated process')
    pr_set_child_subreaper = 36
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(pr_set_child_subreaper, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), 'cannot supervise Linux children')


def reap_adopted():
    # Only called after Popen has reaped the leader. No other thread starts
    # processes or waits on them. Direct child PIDs stay ours until waitpid.
    leaked = False
    for sig, grace in ((signal.SIGTERM, 5), (signal.SIGKILL, 2)):
        deadline = time.monotonic() + grace
        signalled = set()
        while time.monotonic() < deadline:
            try:
                pid, _ = os.waitpid(-1, os.WNOHANG)
            except ChildProcessError:
                return leaked
            if pid:
                signalled.discard(pid)
                continue
            leaked = True
            for pid in map(int, Path('/proc/thread-self/children').read_text().split()):
                if pid not in signalled:
                    try:
                        os.kill(pid, sig)
                    except ProcessLookupError:
                        continue
                    signalled.add(pid)
            time.sleep(.02)
    raise RuntimeError('timed out reaping adopted suite descendants')


def stop_group(process):
    # Leave the driver time for both the TERM and KILL/reap phases.
    for sig, grace in ((signal.SIGTERM, 5), (signal.SIGKILL, 2)):
        if process.poll() is not None:
            return
        try:
            os.killpg(process.pid, sig)
        except ProcessLookupError:
            pass
        try:
            process.wait(timeout=grace)
            return
        except subprocess.TimeoutExpired:
            pass
    raise RuntimeError('timed out stopping test command')


def run_command(command, env, cwd, log, linux, timeout=1200):
    interrupted = None

    def stop(sig, _frame):
        nonlocal interrupted
        interrupted = sig

    previous = {sig: signal.signal(sig, stop) for sig in (signal.SIGTERM, signal.SIGINT)}
    try:
        if linux:
            enable_subreaper()
        process = subprocess.Popen(command, env=env, cwd=cwd, stdout=log,
                                   stderr=subprocess.STDOUT, start_new_session=True)
        deadline = time.monotonic() + timeout
        try:
            while not interrupted and process.poll() is None:
                left = deadline - time.monotonic()
                if left <= 0:
                    return 124, f'test command timed out after {timeout}s'
                try:
                    process.wait(timeout=min(left, .2))
                except subprocess.TimeoutExpired:
                    continue
        finally:
            stop_group(process)
            if linux and reap_adopted():
                print('Linux suite left live descendants; cleanup required', file=log, flush=True)
                if not interrupted and process.returncode == 0:
                    raise RuntimeError('unexpected live descendants after suite exit')
        if interrupted:
            return 128 + interrupted, f'test interrupted by signal {interrupted}'
        return process.returncode, None
    except (RuntimeError, OSError) as error:
        return 1, f'suite supervision failed: {error}'
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)
