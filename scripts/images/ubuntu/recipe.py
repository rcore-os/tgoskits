"""Resolve the same Ubuntu media for the standalone example and axbuild."""
from pathlib import Path
import sys

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib


with (Path(__file__).resolve().parents[1] / "recipes.toml").open("rb") as config:
    recipes = tomllib.load(config)

ubuntu = recipes["ubuntu"]


def media(arch):
    if arch not in recipes["targets"] or arch not in ubuntu["media"]:
        raise SystemExit(f"Unsupported Ubuntu desktop architecture: {arch}")
    return ubuntu["media"][arch]


if __name__ == "__main__":
    selected = media(sys.argv[1] if len(sys.argv) > 1 else ubuntu["installer_arch"])
    print(selected["url"])
    print(selected["sha256"])
