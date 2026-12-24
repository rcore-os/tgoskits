// yolo-ros2: YOLO11n detection as a real ROS2 pipeline on StarryOS.
//
// Three roles, one binary (same trick as ros2-crossproc, one static
// riscv64-linux-musl executable started several times):
//
//   source   - reads a P6 PPM once, publishes it as ImageFrame on "camera"
//   detector - subscribes to "camera", runs ncnn inference + NMS on the frame,
//              prints the detection lines and publishes DetectionArray on
//              "detections"
//   monitor  - subscribes to "detections" and prints what the consumer side saw
//
// The inference stage is byte-for-byte the one validated by validate-yolo.sh
// (same letterbox, same thresholds, same printf format), so "the topic path did
// not change the answer" is checked with a literal diff of the DET lines rather
// than a tolerance.
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <string>
#include <vector>

#include <time.h>

#include "rclcpp/rclcpp.hpp"
#include "yolo_interface/msg/detection.hpp"
#include "yolo_interface/msg/detection_array.hpp"
#include "yolo_interface/msg/image_frame.hpp"

#include "net.h"

#define S 320        // static input edge
#define PAD 114.0f   // letterbox fill, matches ultralytics
#define CONF 0.25f
#define IOU 0.45f

namespace
{

struct Box
{
  float x1, y1, x2, y2, score;
  int cls;
};

struct Image
{
  int w, h;
  std::vector<unsigned char> rgb;
};

double now_ms()
{
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1000.0 + ts.tv_nsec / 1e6;
}

// P6 binary PPM, same reader as yolo-detect: no image decoder on target.
bool load_ppm(const char * path, Image & img)
{
  FILE * f = fopen(path, "rb");
  if (!f) {
    printf("error: cannot open %s\n", path);
    return false;
  }
  char magic[3] = {0};
  int maxv = 0;
  if (fscanf(f, "%2s", magic) != 1 || strcmp(magic, "P6") != 0) {
    printf("error: %s is not P6 ppm\n", path);
    fclose(f);
    return false;
  }
  int vals[2] = {0, 0}, got = 0;
  while (got < 2) {
    int c = fgetc(f);
    if (c == '#') {
      while (c != '\n' && c != EOF) { c = fgetc(f); }
    } else if (c >= '0' && c <= '9') {
      int v = 0;
      while (c >= '0' && c <= '9') {
        v = v * 10 + (c - '0');
        c = fgetc(f);
      }
      vals[got++] = v;
      ungetc(c, f);
    } else if (c == EOF) {
      fclose(f);
      return false;
    }
  }
  if (fscanf(f, "%d", &maxv) != 1 || maxv != 255) {
    printf("error: unsupported ppm maxval %d\n", maxv);
    fclose(f);
    return false;
  }
  // P6 spec: a single whitespace byte separates maxval from the raster.
  // fscanf stops before it, so consume it explicitly -- otherwise the pixel
  // buffer starts one byte early (channels rotate, last byte cut).
  int ws = fgetc(f);
  if (ws == EOF) {
    printf("error: truncated ppm header\n");
    fclose(f);
    return false;
  }
  img.w = vals[0];
  img.h = vals[1];
  img.rgb.resize((size_t)img.w * img.h * 3);
  if (fread(img.rgb.data(), 1, img.rgb.size(), f) != img.rgb.size()) {
    printf("error: truncated ppm\n");
    fclose(f);
    return false;
  }
  fclose(f);
  return true;
}

// Bilinear resize, source interleaved RGB -> destination interleaved RGB.
void resize_bilinear(const Image & src, unsigned char * dst, int dw, int dh)
{
  float sx = (float)src.w / dw, sy = (float)src.h / dh;
  for (int y = 0; y < dh; y++) {
    float fy = (y + 0.5f) * sy - 0.5f;
    if (fy < 0) { fy = 0; }
    int y0 = (int)fy;
    int y1 = y0 + 1 < src.h ? y0 + 1 : src.h - 1;
    float wy = fy - y0;
    for (int x = 0; x < dw; x++) {
      float fx = (x + 0.5f) * sx - 0.5f;
      if (fx < 0) { fx = 0; }
      int x0 = (int)fx;
      int x1 = x0 + 1 < src.w ? x0 + 1 : src.w - 1;
      float wx = fx - x0;
      for (int c = 0; c < 3; c++) {
        const unsigned char * p = src.rgb.data();
        float p00 = p[((size_t)y0 * src.w + x0) * 3 + c];
        float p01 = p[((size_t)y0 * src.w + x1) * 3 + c];
        float p10 = p[((size_t)y1 * src.w + x0) * 3 + c];
        float p11 = p[((size_t)y1 * src.w + x1) * 3 + c];
        float top = p00 + (p01 - p00) * wx;
        float bot = p10 + (p11 - p10) * wx;
        float v = top + (bot - top) * wy;
        int iv = (int)(v + 0.5f);
        dst[((size_t)y * dw + x) * 3 + c] =
          (unsigned char)(iv < 0 ? 0 : (iv > 255 ? 255 : iv));
      }
    }
  }
}

float iou(const Box & a, const Box & b)
{
  float x1 = std::max(a.x1, b.x1), y1 = std::max(a.y1, b.y1);
  float x2 = std::min(a.x2, b.x2), y2 = std::min(a.y2, b.y2);
  float w = x2 - x1, h = y2 - y1;
  if (w <= 0 || h <= 0) { return 0.f; }
  float inter = w * h;
  float ua = (a.x2 - a.x1) * (a.y2 - a.y1) + (b.x2 - b.x1) * (b.y2 - b.y1) - inter;
  return ua > 0 ? inter / ua : 0.f;
}

// One full inference pass on one frame. Prints exactly the block validate-yolo.sh
// compares, so the topic path is judged by literal diff.
bool detect_frame(
  const Image & img, ncnn::Net & net, float conf_th, float iou_th, std::vector<Box> & keep)
{
  printf("YOLO_INPUT image=%dx%d\n", img.w, img.h);
  fflush(stdout);

  double t0 = now_ms();
  float scale = std::min((float)S / img.w, (float)S / img.h);
  int nw = (int)(img.w * scale + 0.5f), nh = (int)(img.h * scale + 0.5f);
  if (nw < 1) { nw = 1; }
  if (nh < 1) { nh = 1; }
  int pad_x = (S - nw) / 2, pad_y = (S - nh) / 2;

  std::vector<unsigned char> canvas((size_t)S * S * 3, 114);
  std::vector<unsigned char> resized((size_t)nw * nh * 3);
  resize_bilinear(img, resized.data(), nw, nh);
  for (int y = 0; y < nh; y++) {
    memcpy(
      &canvas[((size_t)(y + pad_y) * S + pad_x) * 3],
      &resized[(size_t)y * nw * 3], (size_t)nw * 3);
  }
  double t1 = now_ms();

  ncnn::Mat in(S, S, 3);
  for (int c = 0; c < 3; c++) {
    float * p = in.channel(c);
    for (int i = 0; i < S * S; i++) { p[i] = canvas[(size_t)i * 3 + c] / 255.0f; }
  }

  ncnn::Extractor ex = net.create_extractor();
  ex.input("in0", in);
  ncnn::Mat out;
  if (ex.extract("out0", out) != 0) {
    printf("error: failed to run model\n");
    return false;
  }
  double t2 = now_ms();

  int nc = 0, ncols = 0;
  const float * data = NULL;
  if (out.h > 4 && out.w == 2100) {
    nc = out.h - 4;
    ncols = out.w;
    data = out;
  } else if (out.w > 4 && out.h == 2100) {
    nc = out.w - 4;
    ncols = out.h;
    data = out;
  } else {
    printf("error: unexpected output shape w=%d h=%d c=%d\n", out.w, out.h, out.c);
    return false;
  }
  int rows = nc + 4;
  printf("YOLO_OUTPUT w=%d h=%d c=%d nc=%d\n", out.w, out.h, out.c, nc);

  std::vector<Box> boxes;
  int max_cls = 0;
  float best = -1.f;
  for (int i = 0; i < ncols; i++) {
    float cx, cy, w, h;
    if (data == out) {
      cx = data[0 * ncols + i];
      cy = data[1 * ncols + i];
      w = data[2 * ncols + i];
      h = data[3 * ncols + i];
    } else {
      cx = data[(size_t)i * rows + 0];
      cy = data[(size_t)i * rows + 1];
      w = data[(size_t)i * rows + 2];
      h = data[(size_t)i * rows + 3];
    }
    float s = -1.f;
    int c = 0;
    for (int k = 0; k < nc; k++) {
      float v = (data == out) ? data[(4 + k) * ncols + i] : data[(size_t)i * rows + 4 + k];
      if (v > s) {
        s = v;
        c = k;
      }
    }
    if (s > best) {
      best = s;
      max_cls = c;
    }
    if (s < conf_th) { continue; }
    Box b;
    b.x1 = cx - w * 0.5f;
    b.y1 = cy - h * 0.5f;
    b.x2 = cx + w * 0.5f;
    b.y2 = cy + h * 0.5f;
    b.score = s;
    b.cls = c;
    boxes.push_back(b);
  }
  printf("YOLO_STATS raw_det=%d best=%.4f best_cls=%d\n", (int)boxes.size(), best, max_cls);

  std::sort(
    boxes.begin(), boxes.end(), [](const Box & a, const Box & b) { return a.score > b.score; });
  std::vector<char> dead(boxes.size(), 0);
  keep.clear();
  for (size_t i = 0; i < boxes.size(); i++) {
    if (dead[i]) { continue; }
    keep.push_back(boxes[i]);
    for (size_t j = i + 1; j < boxes.size(); j++) {
      if (!dead[j] && iou(boxes[i], boxes[j]) > iou_th) { dead[j] = 1; }
    }
  }
  double t3 = now_ms();

  for (size_t i = 0; i < keep.size(); i++) {
    Box & b = keep[i];
    float x1 = (b.x1 - pad_x) / scale, y1 = (b.y1 - pad_y) / scale;
    float x2 = (b.x2 - pad_x) / scale, y2 = (b.y2 - pad_y) / scale;
    b.x1 = x1;
    b.y1 = y1;
    b.x2 = x2;
    b.y2 = y2;
    printf(
      "DET cls=%d score=%.4f x1=%.2f y1=%.2f x2=%.2f y2=%.2f\n",
      b.cls, b.score, b.x1, b.y1, b.x2, b.y2);
  }
  printf("YOLO_DETECT_COUNT %d\n", (int)keep.size());
  printf("YOLO_TIMING pre=%.2f load=%.2f infer=%.2f post=%.2f total=%.2f\n",
    t1 - t0, 0.0, t2 - t1, t3 - t2, t3 - t0);
  fflush(stdout);
  return true;
}

// ---------------------------------------------------------------- cli

struct Cli
{
  std::string role = "all";
  std::string image;
  std::string param;
  std::string bin;
  std::string reliability = "reliable";
  int depth = 1;
  int frames = 2;
  int period_ms = 3000;
  int start_delay_ms = 0;
  float conf = CONF;
  float iou = IOU;
  bool qos_events = false;
};

bool take_value(int argc, char * argv[], int & i, const char * name, std::string & out)
{
  std::string a = argv[i];
  std::string key = name;
  if (a == key) {
    if (i + 1 >= argc) {
      fprintf(stderr, "error: %s requires a value\n", name);
      exit(2);
    }
    out = argv[++i];
    return true;
  }
  if (a.compare(0, key.size() + 1, key + "=") == 0) {
    out = a.substr(key.size() + 1);
    return true;
  }
  return false;
}

Cli parse_args(int argc, char * argv[], std::vector<char *> & passthrough)
{
  Cli cli;
  std::string v;
  for (int i = 0; i < argc; ++i) {
    std::string a = argv[i];
    if (take_value(argc, argv, i, "--role", v)) {
      cli.role = v;
      continue;
    }
    if (take_value(argc, argv, i, "--image", v)) {
      cli.image = v;
      continue;
    }
    if (take_value(argc, argv, i, "--param", v)) {
      cli.param = v;
      continue;
    }
    if (take_value(argc, argv, i, "--bin", v)) {
      cli.bin = v;
      continue;
    }
    if (take_value(argc, argv, i, "--reliability", v)) {
      cli.reliability = v;
      continue;
    }
    if (take_value(argc, argv, i, "--depth", v)) {
      cli.depth = atoi(v.c_str());
      continue;
    }
    if (take_value(argc, argv, i, "--frames", v)) {
      cli.frames = atoi(v.c_str());
      continue;
    }
    if (take_value(argc, argv, i, "--period-ms", v)) {
      cli.period_ms = atoi(v.c_str());
      continue;
    }
    if (take_value(argc, argv, i, "--start-delay-ms", v)) {
      cli.start_delay_ms = atoi(v.c_str());
      continue;
    }
    if (take_value(argc, argv, i, "--conf", v)) {
      cli.conf = (float)atof(v.c_str());
      continue;
    }
    if (take_value(argc, argv, i, "--iou", v)) {
      cli.iou = (float)atof(v.c_str());
      continue;
    }
    if (a == "--qos-events") {
      cli.qos_events = true;
      continue;
    }
    passthrough.push_back(argv[i]);
  }
  return cli;
}

rclcpp::QoS make_qos(const Cli & cli)
{
  rclcpp::QoS qos(rclcpp::KeepLast(cli.depth));
  if (cli.reliability == "best_effort") {
    qos.best_effort();
  } else {
    qos.reliable();
  }
  qos.durability_volatile();
  return qos;
}

}  // namespace

int main(int argc, char * argv[])
{
  std::vector<char *> args;
  Cli cli = parse_args(argc, argv, args);
  const int args_len = static_cast<int>(args.size());
  args.push_back(nullptr);

  printf(
    "YOLO_NODE_CONFIG role=%s frames=%d period_ms=%d start_delay_ms=%d conf=%.2f iou=%.2f "
    "reliability=%s depth=%d\n",
    cli.role.c_str(), cli.frames, cli.period_ms, cli.start_delay_ms, cli.conf, cli.iou,
    cli.reliability.c_str(), cli.depth);
  fflush(stdout);

  rclcpp::init(args_len, args.data());

  const rclcpp::QoS qos = make_qos(cli);
  auto node_options = rclcpp::NodeOptions().use_intra_process_comms(true);
  auto executor = rclcpp::experimental::executors::EventsExecutor();

  int done_frames = 0;
  // EventsExecutor stores node *interfaces*, not owning references: a node that
  // only lives in a block-local shared_ptr is destroyed at the closing brace and
  // its timers/subscriptions silently stop. Every role keeps its handles here.
  std::vector<std::shared_ptr<void>> keep;

  // ------------------------------------------------------------ source
  if (cli.role == "source" || cli.role == "all") {
    if (cli.image.empty()) {
      fprintf(stderr, "error: --role source needs --image\n");
      return 2;
    }
    static Image img;
    if (!load_ppm(cli.image.c_str(), img)) { return 1; }
    printf("SOURCE_FRAME image=%dx%d bytes=%d\n", img.w, img.h, (int)img.rgb.size());
    fflush(stdout);
    auto node = std::make_shared<rclcpp::Node>("camera_source", node_options);
    auto pub = node->create_publisher<yolo_interface::msg::ImageFrame>("camera", qos);
    const double t_start = now_ms();
    auto timer = rclcpp::create_timer(
      node.get(), node->get_clock(),
      rclcpp::Duration::from_seconds(static_cast<double>(cli.period_ms) / 1000.0),
      [&, node, pub, t_start]() {
        // Publishing before the participants have matched turns a 2.6 MB
        // reliable sample into tens of seconds of retransmission on StarryOS
        // (清单 32). Hold the timer until discovery has had its window.
        if (now_ms() - t_start < static_cast<double>(cli.start_delay_ms)) { return; }
        static int sent = 0;
        if (sent >= cli.frames) {
          printf("SOURCE_DONE frames=%d\n", sent);
          fflush(stdout);
          rclcpp::shutdown();
          return;
        }
        auto msg = yolo_interface::msg::ImageFrame();
        msg.width = static_cast<uint32_t>(img.w);
        msg.height = static_cast<uint32_t>(img.h);
        msg.frame_id = static_cast<uint32_t>(sent);
        msg.data = img.rgb;
        const double t = now_ms();
        pub->publish(msg);
        // ts is CLOCK_MONOTONIC, so it is comparable with the detector/monitor
        // stamps: end-to-end latency is cross-process arithmetic, not a guess.
        printf("SOURCE_PUB frame_id=%d bytes=%d pub_ms=%.1f ts=%.1f\n",
          sent, (int)msg.data.size(), now_ms() - t, t);
        fflush(stdout);
        sent++;
      });
    printf("SOURCE_READY topic=camera frames=%d\n", cli.frames);
    fflush(stdout);
    executor.add_node(node->get_node_base_interface());
    keep.push_back(node);
    keep.push_back(pub);
    keep.push_back(timer);
  }

  // ---------------------------------------------------------- detector
  if (cli.role == "detector" || cli.role == "all") {
    if (cli.param.empty() || cli.bin.empty()) {
      fprintf(stderr, "error: --role detector needs --param and --bin\n");
      return 2;
    }
    auto node = std::make_shared<rclcpp::Node>("yolo_detector", node_options);
    auto net = std::make_shared<ncnn::Net>();
    net->opt.num_threads = 1;
    net->opt.use_packing_layout = false;
    const double tl0 = now_ms();
    if (net->load_param(cli.param.c_str()) != 0 || net->load_model(cli.bin.c_str()) != 0) {
      printf("error: failed to load model\n");
      return 1;
    }
    printf("DETECTOR_MODEL_LOADED load_ms=%.1f\n", now_ms() - tl0);
    fflush(stdout);

    auto pub = node->create_publisher<yolo_interface::msg::DetectionArray>("detections", qos);
    rclcpp::SubscriptionOptions sub_options;
    if (cli.qos_events) {
      sub_options.event_callbacks.incompatible_qos_callback =
        [node](rclcpp::QOSRequestedIncompatibleQoSInfo & info) {
          RCLCPP_INFO_STREAM(
            node->get_logger(),
            "INCOMPATIBLE_QOS total_count=" << info.total_count << " last_policy="
                                            << static_cast<int>(info.last_policy_kind));
        };
    }

    auto sub = node->create_subscription<yolo_interface::msg::ImageFrame>(
      "camera", qos,
      [&, node, pub, net](yolo_interface::msg::ImageFrame::ConstSharedPtr msg) {
        printf("DETECTOR_RX frame_id=%u bytes=%d\n",
          msg->frame_id, (int)msg->data.size());
        fflush(stdout);

        Image frame;
        frame.w = static_cast<int>(msg->width);
        frame.h = static_cast<int>(msg->height);
        frame.rgb.assign(msg->data.begin(), msg->data.end());
        if (frame.rgb.size() != (size_t)frame.w * frame.h * 3) {
          printf("error: frame size mismatch %d vs %dx%dx3\n",
            (int)frame.rgb.size(), frame.w, frame.h);
          return;
        }

        std::vector<Box> keep;
        if (!detect_frame(frame, *net, cli.conf, cli.iou, keep)) { return; }

        auto out = yolo_interface::msg::DetectionArray();
        out.stamp = node->now();
        out.frame_id = msg->frame_id;
        out.width = msg->width;
        out.height = msg->height;
        out.detections.resize(keep.size());
        for (size_t i = 0; i < keep.size(); i++) {
          out.detections[i].cls = keep[i].cls;
          out.detections[i].score = keep[i].score;
          out.detections[i].x1 = keep[i].x1;
          out.detections[i].y1 = keep[i].y1;
          out.detections[i].x2 = keep[i].x2;
          out.detections[i].y2 = keep[i].y2;
        }
        pub->publish(out);
        printf("DETECTOR_PUB frame_id=%u dets=%d\n", msg->frame_id, (int)keep.size());
        fflush(stdout);

        done_frames++;
        printf("DETECTOR_SUMMARY frames=%d\n", done_frames);
        fflush(stdout);
        if (done_frames >= cli.frames) { rclcpp::shutdown(); }
      },
      sub_options);
    printf("DETECTOR_READY topic=camera\n");
    fflush(stdout);
    executor.add_node(node->get_node_base_interface());
    keep.push_back(node);
    keep.push_back(pub);
    keep.push_back(sub);
  }

  // ----------------------------------------------------------- monitor
  if (cli.role == "monitor" || cli.role == "all") {
    auto node = std::make_shared<rclcpp::Node>("detection_monitor", node_options);
    rclcpp::SubscriptionOptions sub_options;
    if (cli.qos_events) {
      sub_options.event_callbacks.incompatible_qos_callback =
        [node](rclcpp::QOSRequestedIncompatibleQoSInfo & info) {
          RCLCPP_INFO_STREAM(
            node->get_logger(),
            "INCOMPATIBLE_QOS total_count=" << info.total_count << " last_policy="
                                            << static_cast<int>(info.last_policy_kind));
        };
    }
    auto sub = node->create_subscription<yolo_interface::msg::DetectionArray>(
      "detections", qos,
      [&, node](yolo_interface::msg::DetectionArray::ConstSharedPtr msg) {
        for (size_t i = 0; i < msg->detections.size(); i++) {
          const auto & d = msg->detections[i];
          printf("RESULT frame_id=%u cls=%d score=%.4f x1=%.2f y1=%.2f x2=%.2f y2=%.2f\n",
            msg->frame_id, d.cls, d.score, d.x1, d.y1, d.x2, d.y2);
        }
        printf("RESULT_FRAME frame_id=%u dets=%d ts=%.1f\n",
          msg->frame_id, (int)msg->detections.size(), now_ms());
        fflush(stdout);
        done_frames++;
        if (done_frames >= cli.frames) {
          printf("MONITOR_SUMMARY frames=%d\n", done_frames);
          fflush(stdout);
          rclcpp::shutdown();
        }
      },
      sub_options);
    printf("MONITOR_READY topic=detections\n");
    fflush(stdout);
    executor.add_node(node->get_node_base_interface());
    keep.push_back(node);
    keep.push_back(sub);
  }

  executor.spin();
  rclcpp::shutdown();
  return 0;
}
