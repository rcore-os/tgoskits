add_executable(
    starry-run-system-tests
    "${CMAKE_CURRENT_LIST_DIR}/../runner/starry_system_test_runner.c"
    "${CMAKE_CURRENT_LIST_DIR}/../runner/starry_cgroup_fixture.c")
target_include_directories(
    starry-run-system-tests PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../include")
target_compile_options(starry-run-system-tests PRIVATE -Wall -Wextra -Werror)
install(TARGETS starry-run-system-tests RUNTIME DESTINATION usr/bin)
