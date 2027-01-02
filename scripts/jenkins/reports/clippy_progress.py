"""Parse bounded progress records from the parallel xtask Clippy driver."""

import re

PROGRESS = re.compile(
    r"CLIPPY_PROGRESS ([1-9][0-9]{0,7})/([1-9][0-9]{0,7}) (PASS|FAIL) ([a-zA-Z0-9_-]{1,128}) "
    r"worker=([1-9][0-9]{0,3}) workers=([1-9][0-9]{0,3}) check=([1-9][0-9]{0,7}) elapsed_ms=([0-9]{1,12})"
)


def parse_progress(line):
    match = PROGRESS.fullmatch(line)
    if not match:
        return None
    done, total, status, package, worker, workers, index, elapsed = match.groups()
    if int(done) > int(total) or int(index) > int(total) or not int(worker) <= int(workers) <= int(total):
        return None
    return dict(completed=int(done), total=int(total), status=status, package=package,
                worker=int(worker), workers=int(workers), check=int(index), elapsed_ms=int(elapsed))
