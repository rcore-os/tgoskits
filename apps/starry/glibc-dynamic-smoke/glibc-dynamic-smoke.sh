#!/bin/sh
echo "=== GLIBC BASIC TEST ==="
/usr/bin/glibc-dynamic-smoke
echo "GLIBC_TEST_DONE RC=$?"

echo "=== PROC_SELF_EXE TEST ==="
/usr/bin/proc-self-exe-test
echo "PROC_SELF_EXE_TEST_DONE RC=$?"

echo "=== PTHREAD TEST ==="
/usr/bin/pthread-test
echo "PTHREAD_TEST_DONE RC=$?"

echo "=== REGEX TEST ==="
/usr/bin/regex-test
echo "REGEX_TEST_DONE RC=$?"

echo "=== LOADER ADVANCED TEST ==="
/usr/bin/loader-advanced-test
echo "LOADER_ADVANCED_TEST_DONE RC=$?"

echo "=== LD_PRELOAD + RTLD_NEXT TEST ==="
LD_PRELOAD=/usr/lib/glibc-adv/libpreload_hook.so \
STARRY_PRELOAD_PROBE=real-val \
STARRY_PRELOAD_PASSTHROUGH=keep-me \
/usr/bin/loader-advanced-test --preload-check
echo "LD_PRELOAD_TEST_DONE RC=$?"

echo "=== CXX EXCEPTION + RTTI TEST ==="
/usr/bin/cxx-exception-test
echo "CXX_EXCEPTION_TEST_DONE RC=$?"

echo "=== UTF8 LOCALE + ICONV TEST ==="
/usr/bin/utf8-iconv-test
echo "UTF8_ICONV_TEST_DONE RC=$?"

echo "=== ALL TESTS COMPLETED ==="
