"""Compare normalized CI routes with the product catalog supplied by xtask."""

from collections import defaultdict
from collections.abc import Iterable
from dataclasses import dataclass
from typing import Any

from ci_runner_profiles import fallback_capabilities, is_board_runner

WIFI_CAPABILITIES = frozenset({
    "STARRY_WIFI_SSID", "STARRY_WIFI_PASSWORD", "wifi-secrets",
})


class SystemRouteError(ValueError):
    """A complete automatic system catalog cannot be assigned to CI."""


@dataclass(frozen=True, order=True)
class SystemRoute:
    os: str
    env: str
    target: str
    tier: str
    resource: str

    @classmethod
    def from_registration(cls, suite: dict[str, Any]) -> "SystemRoute":
        os_name, env = suite["kind"].split("-", maxsplit=1)
        return cls(
            os_name,
            env,
            suite["arch" if env == "qemu" else "board"],
            suite.get("tier", "main"),
            suite.get("resource", "default"),
        )

    def label(self) -> str:
        return f"{self.os}/{self.env}/{self.target}/{self.tier}/{self.resource}"


@dataclass(frozen=True)
class ProductRecord:
    route: SystemRoute
    id: str
    variant: str
    requires: frozenset[str]

    def label(self) -> str:
        return f"{self.route.label()}: {self.id}@{self.variant}"


def validate_system_routes(
    routes: Iterable[tuple[SystemRoute, dict[str, Any]]],
    records: Iterable[ProductRecord],
) -> int:
    owners = {}
    for route, check in routes:
        if route in owners:
            raise SystemRouteError(
                f"duplicate CI system route {route.label()} in "
                f"'{owners[route]['id']}' and '{check['id']}'"
            )
        owners[route] = check

    used = set()
    by_check = defaultdict(list)
    for record in records:
        if record.route.tier == "manual":
            continue
        check = owners.get(record.route)
        if check is None:
            raise SystemRouteError(f"no CI owner for {record.label()}")
        used.add(record.route)
        by_check[check["id"]].append(record)

    for route in sorted(owners.keys() - used):
        raise SystemRouteError(
            f"empty CI system route {route.label()} in '{owners[route]['id']}'"
        )
    for group in by_check.values():
        check = owners[group[0].route]
        _validate_check_capabilities(check, group)
    if not used:
        raise SystemRouteError("no automatic system routes to validate")
    return len(used)


def _validate_check_capabilities(
    check: dict[str, Any], records: list[ProductRecord]
) -> None:
    requirements = set().union(*(record.requires for record in records))
    if {"vmx", "svm"}.issubset(requirements):
        raise SystemRouteError(
            f"check '{check['id']}' has mutually exclusive VMX and SVM cases; "
            "use separate runners"
        )
    starry_arches = {
        record.route.target for record in records
        if record.route.os == "starry" and record.route.env == "qemu"
    }
    if len(starry_arches) > 1 and "base" in (check["environment"], check.get("fallback_environment")):
        raise SystemRouteError(
            f"check '{check['id']}' needs multiple per-architecture Starry images: "
            f"{', '.join(sorted(starry_arches))}; use separate checks"
        )
    for record in records:
        supported = _route_capabilities(check, record.route)
        missing = record.requires - supported
        if missing:
            raise SystemRouteError(
                f"check '{check['id']}' runner '{check['runner']}' cannot provide "
                f"{', '.join(sorted(missing))} for {record.label()}"
            )
        fallback = check.get("fallback_environment")
        if fallback:
            missing = record.requires - fallback_capabilities(fallback)
            if missing:
                raise SystemRouteError(
                    f"check '{check['id']}' fallback environment '{fallback}' cannot provide "
                    f"{', '.join(sorted(missing))} for {record.label()}"
                )


def _route_capabilities(check: dict[str, Any], route: SystemRoute) -> set[str]:
    supplied = set(check.get("capabilities", ()))
    if route.env == "board" and is_board_runner(check):
        supplied.add("board")
        if check.get("wifi_secrets"):
            supplied.update(WIFI_CAPABILITIES)
        if (
            route.target == "orangepi-5-plus"
            and check.get("resource_group") == "orangepi-5-plus-robot-uart6"
        ):
            # The product selects the UART6 fixture; the job must be routed to
            # that same reservation scope, not the generic board job.
            supplied.add("robot-uart6")
    return supplied
