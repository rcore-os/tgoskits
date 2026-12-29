/* Keep upstream skip distinct from success, including on unsupported kernels. */
enum { T_EXIT_PASS = 0, T_EXIT_FAIL = 1, T_EXIT_SKIP = 77 };
