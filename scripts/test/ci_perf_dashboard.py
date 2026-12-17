#!/usr/bin/env python3

"""Accumulate nightly benchmark history for the published performance page.

The published dashboard is a Docusaurus page that reads ``history.json`` at
runtime, so this module only owns the stored history: it validates one nightly
increment, merges it into the per-source history and keeps every other source
untouched. ``ci_perf_pages.py`` applies the increments during the Pages build.
"""

import json
from pathlib import Path


def load_metrics(path: Path) -> list[dict[str, object]]:
    metrics = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(metrics, list) or not metrics:
        raise ValueError(f"{path} must contain a non-empty metrics array")
    for metric in metrics:
        name = metric.get("name")
        unit = metric.get("unit")
        value = metric.get("value")
        if not isinstance(name, str) or not name or not isinstance(unit, str):
            raise ValueError(f"invalid metric entry in {path}: {metric!r}")
        if not isinstance(value, (int, float)) or isinstance(value, bool):
            raise ValueError(f"metric '{name}' has a non-numeric value: {value!r}")
    return metrics


def load_history(path: Path) -> dict[str, list[dict[str, object]]]:
    if not path.exists():
        return {}
    history = json.loads(path.read_text(encoding="utf-8"))
    if isinstance(history, list):
        # The original dashboard stored only AxVisor history. Keep old
        # perf-data branches readable when the first Starry update lands.
        return {"axvisor": history}
    if not isinstance(history, dict):
        raise ValueError(f"{path} must contain a source history object")
    for source, entries in history.items():
        if not isinstance(source, str) or not isinstance(entries, list):
            raise ValueError(f"invalid history source in {path}: {source!r}")
    return history


def _update_source_history(
    history: list[dict[str, object]],
    date: str,
    revision: str,
    metrics: list[dict[str, object]],
    run_id: str | None = None,
) -> list[dict[str, object]]:
    entry: dict[str, object] = {"date": date, "revision": revision}
    if run_id:
        # The benchmark workflow run that produced this increment, so the page
        # can link a build back to its logs.
        entry["run_id"] = run_id
    entry["metrics"] = metrics
    # Re-running the same nightly (same date and revision) replaces its entry.
    updated = [
        item
        for item in history
        if (item.get("date"), item.get("revision")) != (date, revision)
    ]
    updated.append(entry)
    updated.sort(key=lambda item: (str(item.get("date", "")), str(item.get("revision", ""))))
    return updated


def update_history(
    history: list[dict[str, object]] | dict[str, list[dict[str, object]]],
    date: str,
    revision: str,
    metrics: list[dict[str, object]],
    source: str | None = None,
    run_id: str | None = None,
) -> list[dict[str, object]] | dict[str, list[dict[str, object]]]:
    """Update one source while retaining the other source's history.

    ``source=None`` preserves the old list-in/list-out API used by callers
    that keep a single history in isolation.
    """
    if source is None:
        if not isinstance(history, list):
            raise ValueError("source is required for multi-source history")
        return _update_source_history(history, date, revision, metrics, run_id)
    if not source:
        raise ValueError("source must not be empty")
    if isinstance(history, list):
        history = {"axvisor": history}
    updated = dict(history)
    updated[source] = _update_source_history(
        list(updated.get(source, [])), date, revision, metrics, run_id
    )
    return updated
