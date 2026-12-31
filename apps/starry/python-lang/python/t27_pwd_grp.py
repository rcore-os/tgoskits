#!/usr/bin/env python3
"""t27: pwd/grp module basics (Python3.12 stdlib, kernel-facing).

Covers passwd/group record fields, name and id roundtrips, lookup
exceptions and table enumeration. Generic uid/gid identity assertions
live in t15; kernel gaps are reported as FAIL (never as a pass).

Exit code: 0 iff every check passed.
"""

import grp
import os
import pwd
import sys

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_pwd_records():
    try:
        me = pwd.getpwuid(os.getuid())
    except (KeyError, OSError) as e:
        print("  FAIL pwd lookup unavailable here (%s) (capability missing)" % e)
        FAILS.append("pwd lookup unavailable here (%s) (capability missing)" % e)
        return
    ok(isinstance(me.pw_name, str) and len(me.pw_name) > 0,
       "getpwuid returns a user name")
    ok(me.pw_uid == os.getuid(),
       "passwd record uid matches os.getuid")
    ok(me.pw_gid == os.getgid(),
       "passwd record gid matches os.getgid")
    ok(isinstance(me.pw_dir, str) and me.pw_dir.startswith("/"),
       "passwd record home is an absolute path")

    by_name = pwd.getpwnam(me.pw_name)
    ok(by_name.pw_uid == me.pw_uid,
       "getpwnam(getpwuid(x).name) roundtrips")

    # Pick a uid that provably does not exist in this environment's account
    # table instead of hardcoding a magic number that may collide.
    used = {u.pw_uid for u in pwd.getpwall()}
    unknown = (max(used) + 1000) if used else 65534
    try:
        pwd.getpwuid(unknown)
        ok(False, "unknown uid raises KeyError")
    except KeyError:
        ok(True, "unknown uid raises KeyError")
    except OSError:
        ok(True, "unknown uid raises an error")


def check_grp_records():
    try:
        mygrp = grp.getgrgid(os.getgid())
    except (KeyError, OSError) as e:
        print("  FAIL grp lookup unavailable here (%s) (capability missing)" % e)
        FAILS.append("grp lookup unavailable here (%s) (capability missing)" % e)
        return
    ok(isinstance(mygrp.gr_name, str) and len(mygrp.gr_name) > 0,
       "getgrgid returns a group name")
    ok(mygrp.gr_gid == os.getgid(),
       "group record gid matches os.getgid")
    ok(isinstance(mygrp.gr_mem, list),
       "group record exposes a member list")

    by_name = grp.getgrnam(mygrp.gr_name)
    ok(by_name.gr_gid == mygrp.gr_gid,
       "getgrnam(getgrgid(x).name) roundtrips")


def check_root_specials():
    # root (uid0) must exist on any POSIX system.
    try:
        root = pwd.getpwnam("root")
    except (KeyError, OSError) as e:
        print("  FAIL root passwd entry unavailable (%s) (capability missing)" % e)
        FAILS.append("root passwd entry unavailable (%s) (capability missing)" % e)
        return
    ok(root.pw_uid == 0, "the root account has uid0")
    try:
        rootg = grp.getgrnam("root")
        ok(rootg.gr_gid == 0, "the root group has gid0")
    except (KeyError, OSError):
        print("  FAIL root group entry unavailable here (capability missing)")
        FAILS.append("root group entry unavailable here (capability missing)")


def check_pwd_grp_iteration():
    users = list(pwd.getpwall())
    ok(len(users) >= 1, "getpwall lists at least one account")

    groups = list(grp.getgrall())
    ok(len(groups) >= 1, "getgrall lists at least one group")
    ok(all(g.gr_gid >= 0 and g.gr_name for g in groups),
       "group records have valid gid and name")


def main():
    check_pwd_records()
    check_grp_records()
    check_root_specials()
    check_pwd_grp_iteration()

    if FAILS:
        print("T27: %d FAILED" % len(FAILS))
        return 1
    print("T27_OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
