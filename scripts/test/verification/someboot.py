"""No standalone Kani obligations remain for someboot.

The pure resource metadata and bounded arena state machine moved to the
`boot-resources` workspace package and are covered by Verus obligations in
`boot_resources.py`, including full 8-resource/128-slot capacities. Firmware
interaction remains outside that pure proof boundary.
"""

from _verification_manifest import PackageRequirements


PACKAGE = PackageRequirements(
    package="someboot",
    crate_name="someboot",
    source_root="platforms/someboot",
)
