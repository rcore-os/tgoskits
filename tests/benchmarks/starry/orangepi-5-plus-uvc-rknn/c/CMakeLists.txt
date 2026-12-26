cmake_minimum_required(VERSION 3.21)

# Board asset pipeline for the UVC + RKNN benchmark.
#
# `starry app board` uploads every regular file this project installs as a board
# session file, and the board downloads it from the board session HTTP endpoint.
# The image runner is a tree of a dozen binaries, libraries, model and
# validation files, so the case publishes it as one deploy archive that
# `init.sh` fetches and unpacks instead of asking the board for every file
# separately.
#
# The download is optional: the board network can still be unavailable while
# `init.sh` retries it, so a failed download falls back to the install tree that
# is predeployed in the persistent Linux rootfs at /guest/npu_demo/ci-v2.
#
# The archive contents come from `build-image-runner.sh`, which cross compiles
# the AArch64 runner and camera libraries, then installs them with the vendored
# RKNN/RGA libraries under `rknn-yolov8-image/install/`. This project verifies that
# install tree and packs it, so no binary is stored in the repository and the
# deployed runner always matches the current checkout.
project(rknn_yolov8_image_deploy NONE)

set(image_install_dir
    "${CMAKE_CURRENT_SOURCE_DIR}/../rknn-yolov8-image/install/rk3588_linux_aarch64/rknn_yolov8_image")

if(NOT IS_DIRECTORY "${image_install_dir}")
    message(FATAL_ERROR
        "the UVC + RKNN image runner install tree is missing: ${image_install_dir}; "
        "run tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/build-image-runner.sh "
        "before this pipeline")
endif()

# The fixed-image validation assets belong to the benchmark verdict, so an
# install tree without them must fail here instead of on the board.
foreach(required_path IN ITEMS
        rknn_yolov8_image
        rknn_yolov8_stream
        rknn_yolov8_bench
        model/yolov8.rknn
        model/coco_80_labels_list.txt
        validation/images.txt
        validation/expected.txt)
    if(NOT EXISTS "${image_install_dir}/${required_path}")
        message(FATAL_ERROR
            "the UVC + RKNN image runner install tree is incomplete: "
            "${image_install_dir}/${required_path} is missing")
    endif()
endforeach()

file(GLOB validation_images "${image_install_dir}/validation/*.jpg")
if(NOT validation_images)
    message(FATAL_ERROR
        "the UVC + RKNN image runner install tree has no validation images: "
        "${image_install_dir}/validation/*.jpg")
endif()

# The session tree must carry the exact names used by dlopen and libuvc's
# DT_NEEDED. Package the libraries as files so they have no symlink targets
# outside the archive.
foreach(runtime_library IN ITEMS libuvc.so libusb-1.0.so.0)
    set(library_path "${image_install_dir}/lib/${runtime_library}")
    if(NOT EXISTS "${library_path}" OR IS_DIRECTORY "${library_path}" OR IS_SYMLINK "${library_path}")
        message(FATAL_ERROR "the UVC + RKNN install tree requires a regular file: ${library_path}")
    endif()
    file(SIZE "${library_path}" library_size)
    if(library_size EQUAL 0)
        message(FATAL_ERROR "the UVC + RKNN runtime library is empty: ${library_path}")
    endif()
endforeach()

find_program(TAR_EXECUTABLE tar REQUIRED)
find_program(GZIP_EXECUTABLE gzip REQUIRED)
find_program(READELF_EXECUTABLE readelf REQUIRED)
find_package(Python3 REQUIRED COMPONENTS Interpreter)

# The archive is packed from the install tree with fixed ownership, modes and
# timestamps so the same checkout produces the same bytes, and `gzip -n` keeps
# the timestamp out of the compressed stream. The install tree is produced
# outside CMake, so this target always packs the current tree instead of
# depending on a cached output.
set(deploy_archive "${CMAKE_CURRENT_BINARY_DIR}/rknn-yolov8-deploy.tar.gz")
add_custom_target(rknn_yolov8_image_deploy_archive ALL
    COMMAND "${Python3_EXECUTABLE}" "${CMAKE_CURRENT_SOURCE_DIR}/check-deploy-abi.py"
            "${READELF_EXECUTABLE}" "${image_install_dir}"
    COMMAND "${TAR_EXECUTABLE}" --sort=name --mtime=@0 --owner=0 --group=0
            --numeric-owner --mode=u+rwX,go+rX,go-w
            -cf "${CMAKE_CURRENT_BINARY_DIR}/rknn-yolov8-deploy.tar" -- .
    COMMAND "${GZIP_EXECUTABLE}" -n -f
            "${CMAKE_CURRENT_BINARY_DIR}/rknn-yolov8-deploy.tar"
    WORKING_DIRECTORY "${image_install_dir}"
    COMMENT "packing the UVC + RKNN image runner deploy archive"
    VERBATIM)

# The destination must stay a non-empty relative directory: the board runner
# installs with `DESTDIR=<board session upload root>`, and `DESTINATION .`
# normalizes to an empty target path that fails install with
# "file INSTALL given no DESTINATION". The board config offers this archive as
# the same relative path.
install(FILES "${deploy_archive}" DESTINATION share/uvc-rknn)
