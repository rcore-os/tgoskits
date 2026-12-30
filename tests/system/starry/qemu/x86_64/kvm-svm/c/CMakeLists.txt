cmake_minimum_required(VERSION 3.20)
project(kvm-svm C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(kvm-svm ../../kvm-vmx/c/src/main.c)
target_include_directories(kvm-svm PRIVATE ../../kvm-vmx/c/src)
target_compile_definitions(kvm-svm PRIVATE KVM_PASSED_TAG="KVM_SVM_PASSED")
target_link_libraries(kvm-svm PRIVATE pthread)
target_compile_options(kvm-svm PRIVATE -Wall -Wextra -Werror)

install(TARGETS kvm-svm RUNTIME DESTINATION usr/bin)
