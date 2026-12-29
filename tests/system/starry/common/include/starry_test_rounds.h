#pragma once

/* Full repetitions are selected only by the dedicated stress application. */
#ifdef STARRY_CONCURRENCY_STRESS
#define STARRY_TEST_ROUNDS(functional, stress) (stress)
#else
#define STARRY_TEST_ROUNDS(functional, stress) (functional)
#endif
