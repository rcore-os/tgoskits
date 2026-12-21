const std = @import("std");
const zigros = @import("zigros");

// Node that subscribes to an image topic, runs YOLO11n (ncnn, static) on the
// frame and publishes the detection set. Built as one static riscv64-linux-musl
// binary so it can be dropped into the StarryOS rootfs like ros2-crossproc.
//
// ncnn lives outside the zigros tree: the same libncnn.a that yolo-detect was
// built against (~/ncnn-build/build-riscv64/src), so the two apps share one
// engine build instead of compiling ncnn twice.
const ncnn_src = "/home/zheng/ncnn-build/ncnn-master/src";
const ncnn_build = "/home/zheng/ncnn-build/build-riscv64/src";

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});
    const linkage = b.option(
        std.builtin.LinkMode,
        "linkage",
        "Specify static or dynamic linkage",
    ) orelse .static;

    var node = b.addExecutable(.{
        .name = "yolo_node",
        .root_module = b.createModule(.{
            .target = target,
            .optimize = optimize,
            .strip = false,
        }),
    });

    node.want_lto = false;

    if (optimize == .ReleaseSmall) {
        node.link_function_sections = true;
        node.link_data_sections = true;
        node.link_gc_sections = true;
    }

    const zigros_dep =
        b.dependency("zigros", .{
            .target = target,
            .optimize = optimize,
            .linkage = linkage,
            .@"system-python" = false,
        });
    // Ensure Lazy dependencies are all loaded
    if (b.graph.needed_lazy_dependencies.entries.len > 0) return;

    node.linkLibCpp();
    node.linkLibrary(zigros_dep.artifact("rmw_cyclonedds_cpp"));
    node.linkLibrary(zigros_dep.artifact("rcl_logging_spdlog"));
    node.linkLibrary(zigros_dep.artifact("rclcpp"));
    if (linkage == .dynamic) {
        node.linkLibrary(zigros_dep.artifact("rcl_logging_interface"));
        var rcl = zigros_dep.artifact("rcl");
        rcl.linkLibrary(zigros_dep.artifact("rcl_logging_spdlog"));

        node.linkLibrary(zigros_dep.artifact("rcl"));
        node.linkLibrary(zigros_dep.artifact("rcutils"));
        node.linkLibrary(zigros_dep.artifact("rmw"));
        node.linkLibrary(zigros_dep.artifact("libstatistics_collector"));
        node.linkLibrary(zigros_dep.artifact("statistics_msgs_cpp"));
    }

    // ncnn: headers from the source tree plus the generated ones in the build
    // directory (layer_registry.h and friends), library from the same build.
    node.addIncludePath(.{ .cwd_relative = ncnn_src });
    node.addIncludePath(.{ .cwd_relative = ncnn_build });
    node.addLibraryPath(.{ .cwd_relative = ncnn_build });
    node.linkSystemLibrary("ncnn");

    node.addIncludePath(b.path("include"));
    node.addCSourceFiles(.{
        .root = b.path("src"),
        .files = &.{
            "main.cpp",
        },
        .flags = &.{
            "--std=c++17",
            "-Wno-deprecated-declarations",
        },
    });

    var interface = zigros.createInterface(
        zigros_dep,
        b,
        "yolo_interface",
        .{ .target = target, .optimize = optimize, .linkage = linkage },
    ) orelse return; // return early if lazy deps are needed
    interface.addInterfaces(b.path(""), &.{
        "msg/ImageFrame.msg",
        "msg/Detection.msg",
        "msg/DetectionArray.msg",
    });

    interface.addDependency("builtin_interfaces", zigros.extractInterface(zigros_dep, "builtin_interfaces"));
    // the example interface builds a service, so service_msgs is required
    interface.addDependency("service_msgs", zigros.extractInterface(zigros_dep, "service_msgs"));

    node.linkLibrary(interface.artifacts.cpp);

    b.installArtifact(node);
    if (linkage == .dynamic) {
        interface.installArtifacts();
    }
}
