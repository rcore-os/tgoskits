"""Scan project comments, filter the results and export the updated selection."""

import json
from contextlib import chdir
from pathlib import Path
from tempfile import TemporaryDirectory

from pytui_checks import run_carpet, visible_text


async def scan_project(expect):
    # spark-tudu captures cwd at import and ignores paths containing 'target' or 'build'.
    with TemporaryDirectory(dir="/tmp") as project, chdir(project):
        from spark_tudu.app import TuduApp

        Path("src").mkdir()
        source = Path("src/main.py")
        source.write_text("pass\n# TODO/LOW/collect metrics/\n", encoding="utf-8")
        Path("worker.c").write_text("// FIXME/HIGH/retry request/\n", encoding="utf-8")
        Path("build").mkdir()
        Path("build/skip.py").write_text("# TODO/HIGH/generated/\n", encoding="utf-8")

        app = TuduApp()
        async with app.run_test(size=(112, 36)) as pilot:
            async def markers():
                # ListView mounts the scanned rows after the action returns.
                await pilot.pause()
                return [row.strip("│ ") for row in visible_text(app, "ListView").splitlines()
                        if " - " in row]

            todo = "src/main.py:2 [LOW] - TODO: collect metrics"
            expect(await markers(), ["worker.c:1 [HIGH] - FIXME: retry request", todo],
                   "scan nested files in priority order and ignore build output")
            await pilot.press("c")
            expect(await markers(), [todo], "filter to TODO")

            source.write_text("# TODO/HIGH/check output/\n", encoding="utf-8")
            await pilot.press("r")
            expect(await markers(), ["src/main.py:1 [HIGH] - TODO: check output"],
                   "rescan replaces the old line and preserves the filter")

            await pilot.press("j")
            exports = list(Path(".").glob("spark-tudu-export-*.json"))
            expect(len(exports), 1, "export one JSON file")
            exported = json.loads(exports[0].read_text(encoding="utf-8"))
            expect(exported["items"], {"src/main.py:1": {
                "file_name": "src/main.py", "line_number": 1, "type": "TODO",
                "priority": "HIGH", "comment": "check output", "deadline": "",
            }}, "export only the current selection")


if __name__ == "__main__":
    run_carpet("SPARK_TUDU", scan_project)
