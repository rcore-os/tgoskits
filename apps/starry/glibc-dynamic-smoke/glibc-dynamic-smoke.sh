#!/bin/sh
overall_rc=0

echo "=== GLIBC BASIC TEST ==="
/usr/bin/glibc-dynamic-smoke
rc=$?
echo "GLIBC_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== PROC_SELF_EXE TEST ==="
/usr/bin/proc-self-exe-test
rc=$?
echo "PROC_SELF_EXE_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== PTHREAD TEST ==="
/usr/bin/pthread-test
rc=$?
echo "PTHREAD_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== REGEX TEST ==="
/usr/bin/regex-test
rc=$?
echo "REGEX_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== DLOPEN TLS THREADS TEST ==="
/usr/bin/dlopen-tls-test
rc=$?
echo "DLOPEN_TLS_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== SIGNAL TEST ==="
/usr/bin/signal-test
rc=$?
echo "SIGNAL_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== LOCALE TEST ==="
/usr/bin/locale-test
rc=$?
echo "LOCALE_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== LOADER ADVANCED TEST ==="
/usr/bin/loader-advanced-test
rc=$?
echo "LOADER_ADVANCED_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== LD_PRELOAD + RTLD_NEXT TEST ==="
LD_PRELOAD=/usr/lib/glibc-adv/libpreload_hook.so \
STARRY_PRELOAD_PROBE=real-val \
STARRY_PRELOAD_PASSTHROUGH=keep-me \
/usr/bin/loader-advanced-test --preload-check
rc=$?
echo "LD_PRELOAD_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== CXX EXCEPTION + RTTI TEST ==="
/usr/bin/cxx-exception-test
rc=$?
echo "CXX_EXCEPTION_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== UTF8 LOCALE + ICONV TEST ==="
if [ -x /usr/bin/utf8-iconv-test ]; then
    /usr/bin/utf8-iconv-test
    rc=$?
    echo "UTF8_ICONV_TEST_DONE RC=$rc"
    [ "$rc" -ne 0 ] && overall_rc=1
else
    echo "UTF8_ICONV_TEST_SKIPPED: target C.utf8 or gconv module unavailable"
fi

if [ "$overall_rc" -eq 0 ]; then
    echo "=== ALL TESTS COMPLETED ==="
else
    echo "=== TESTS FAILED RC=$overall_rc ==="
fi
exit "$overall_rc"
