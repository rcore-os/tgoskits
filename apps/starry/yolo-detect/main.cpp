// yolo-detect: minimal YOLO11n inference node for StarryOS.
//
// Model: yolo11n_320.onnx converted to ncnn (param + bin), static input 320x320.
// Every numeric step below is fixed by apps/starry/ros2-yolo-notes/tensor-contract.md:
//   letterbox(scale-in-pad-114) -> RGB -> /255 -> ncnn -> [84,2100] -> conf 0.25
//   -> NMS IoU 0.45 -> un-letterbox back to source pixels.
//
// Kept as one translation unit with no dependencies beyond ncnn + libc so the
// same source builds for x86_64 (host baseline check) and riscv64-musl (StarryOS).
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <time.h>
#include <vector>
#include <algorithm>

#include "net.h"

#define S 320           // static input edge
#define PAD 114.0f      // letterbox fill, matches ultralytics
#define CONF 0.25f
#define IOU 0.45f

struct Box {
    float x1, y1, x2, y2, score;
    int cls;
};

struct Image {
    int w, h;
    std::vector<unsigned char> rgb;
};

static double now_ms() {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000.0 + ts.tv_nsec / 1e6;
}

// P6 binary PPM only: the frame format used by the QEMU validation, so the
// node never needs a JPEG decoder on target.
static bool load_ppm(const char *path, Image &img) {
    FILE *f = fopen(path, "rb");
    if (!f) { printf("error: cannot open %s\n", path); return false; }
    char magic[3] = {0};
    int maxv = 0;
    if (fscanf(f, "%2s", magic) != 1 || strcmp(magic, "P6") != 0) {
        printf("error: %s is not P6 ppm\n", path); fclose(f); return false;
    }
    // Skip whitespace and '#' comments between header fields.
    int vals[2] = {0, 0}, got = 0;
    while (got < 2) {
        int c = fgetc(f);
        if (c == '#') { while (c != '\n' && c != EOF) c = fgetc(f); }
        else if (c >= '0' && c <= '9') {
            int v = 0;
            while (c >= '0' && c <= '9') { v = v * 10 + (c - '0'); c = fgetc(f); }
            vals[got++] = v;
            ungetc(c, f);
        } else if (c == EOF) { fclose(f); return false; }
    }
    if (fscanf(f, "%d", &maxv) != 1 || maxv != 255) {
        printf("error: unsupported ppm maxval %d\n", maxv); fclose(f); return false;
    }
    // P6 spec: a single whitespace byte separates maxval from the raster.
    // fscanf stops before it, so consume it explicitly -- otherwise the pixel
    // buffer starts one byte early (channels rotate, last byte cut).
    int ws = fgetc(f);
    if (ws == EOF) { printf("error: truncated ppm header\n"); fclose(f); return false; }
    img.w = vals[0];
    img.h = vals[1];
    img.rgb.resize((size_t)img.w * img.h * 3);
    if (fread(img.rgb.data(), 1, img.rgb.size(), f) != img.rgb.size()) {
        printf("error: truncated ppm\n"); fclose(f); return false;
    }
    fclose(f);
    return true;
}

// Bilinear resize of one channel plane into 'dst' (dw x dh), source is
// interleaved RGB. Equivalent to cv2.INTER_LINEAR with half-pixel centres.
static void resize_bilinear(const Image &src, unsigned char *dst, int dw, int dh) {
    float sx = (float)src.w / dw, sy = (float)src.h / dh;
    for (int y = 0; y < dh; y++) {
        float fy = (y + 0.5f) * sy - 0.5f;
        if (fy < 0) fy = 0;
        int y0 = (int)fy;
        int y1 = y0 + 1 < src.h ? y0 + 1 : src.h - 1;
        float wy = fy - y0;
        for (int x = 0; x < dw; x++) {
            float fx = (x + 0.5f) * sx - 0.5f;
            if (fx < 0) fx = 0;
            int x0 = (int)fx;
            int x1 = x0 + 1 < src.w ? x0 + 1 : src.w - 1;
            float wx = fx - x0;
            for (int c = 0; c < 3; c++) {
                const unsigned char *p = src.rgb.data();
                float p00 = p[((size_t)y0 * src.w + x0) * 3 + c];
                float p01 = p[((size_t)y0 * src.w + x1) * 3 + c];
                float p10 = p[((size_t)y1 * src.w + x0) * 3 + c];
                float p11 = p[((size_t)y1 * src.w + x1) * 3 + c];
                float top = p00 + (p01 - p00) * wx;
                float bot = p10 + (p11 - p10) * wx;
                float v = top + (bot - top) * wy;
                int iv = (int)(v + 0.5f);
                dst[((size_t)y * dw + x) * 3 + c] = (unsigned char)(iv < 0 ? 0 : (iv > 255 ? 255 : iv));
            }
        }
    }
}

static float iou(const Box &a, const Box &b) {
    float x1 = std::max(a.x1, b.x1), y1 = std::max(a.y1, b.y1);
    float x2 = std::min(a.x2, b.x2), y2 = std::min(a.y2, b.y2);
    float w = x2 - x1, h = y2 - y1;
    if (w <= 0 || h <= 0) return 0.f;
    float inter = w * h;
    float ua = (a.x2 - a.x1) * (a.y2 - a.y1) + (b.x2 - b.x1) * (b.y2 - b.y1) - inter;
    return ua > 0 ? inter / ua : 0.f;
}

int main(int argc, char **argv) {
    if (argc < 4) {
        printf("usage: %s model.param model.bin image.ppm [conf] [iou]\n", argv[0]);
        return 2;
    }
    const char *param_path = argv[1], *bin_path = argv[2], *img_path = argv[3];
    float conf_th = argc > 4 ? (float)atof(argv[4]) : CONF;
    float iou_th = argc > 5 ? (float)atof(argv[5]) : IOU;

    Image img;
    if (!load_ppm(img_path, img)) return 1;
    printf("YOLO_INPUT image=%dx%d\n", img.w, img.h);

    double t0 = now_ms();
    // letterbox: scale into a 320 square, pad with 114.
    float scale = std::min((float)S / img.w, (float)S / img.h);
    int nw = (int)(img.w * scale + 0.5f), nh = (int)(img.h * scale + 0.5f);
    if (nw < 1) nw = 1;
    if (nh < 1) nh = 1;
    int pad_x = (S - nw) / 2, pad_y = (S - nh) / 2;

    std::vector<unsigned char> canvas((size_t)S * S * 3, 114);
    std::vector<unsigned char> resized((size_t)nw * nh * 3);
    resize_bilinear(img, resized.data(), nw, nh);
    for (int y = 0; y < nh; y++) {
        memcpy(&canvas[((size_t)(y + pad_y) * S + pad_x) * 3],
               &resized[(size_t)y * nw * 3], (size_t)nw * 3);
    }
    double t1 = now_ms();

    // NCHW float, /255, RGB (ppm is already RGB).
    ncnn::Mat in(S, S, 3);
    for (int c = 0; c < 3; c++) {
        float *p = in.channel(c);
        for (int i = 0; i < S * S; i++) p[i] = canvas[(size_t)i * 3 + c] / 255.0f;
    }

    ncnn::Net net;
    net.opt.num_threads = 1;      // one core on StarryOS; keeps timing readable
    net.opt.use_packing_layout = false;
    if (net.load_param(param_path) != 0 || net.load_model(bin_path) != 0) {
        printf("error: failed to load model\n");
        return 1;
    }
    double t2 = now_ms();

    ncnn::Extractor ex = net.create_extractor();
    ex.input("in0", in);
    ncnn::Mat out;
    if (ex.extract("out0", out) != 0) {
        printf("error: failed to run model\n");
        return 1;
    }
    double t3 = now_ms();

    // Output is [4+nc, 2100] in ncnn order (w=2100, h=4+nc) or transposed
    // depending on the converter; pick whichever axis carries the channel count.
    int nc = 0, ncols = 0;
    const float *data = NULL;
    if (out.h > 4 && out.w == 2100) { nc = out.h - 4; ncols = out.w; data = out; }
    else if (out.w > 4 && out.h == 2100) { nc = out.w - 4; ncols = out.h; data = out; }
    else {
        printf("error: unexpected output shape w=%d h=%d c=%d\n", out.w, out.h, out.c);
        return 1;
    }
    int rows = nc + 4;
    printf("YOLO_OUTPUT w=%d h=%d c=%d nc=%d\n", out.w, out.h, out.c, nc);

    std::vector<Box> boxes;
    int max_cls = 0;
    float best = -1.f;
    for (int i = 0; i < ncols; i++) {
        float cx, cy, w, h;
        if (data == out) {  // row-major over rows
            cx = data[0 * ncols + i]; cy = data[1 * ncols + i];
            w  = data[2 * ncols + i]; h  = data[3 * ncols + i];
        } else {            // column-major
            cx = data[(size_t)i * rows + 0]; cy = data[(size_t)i * rows + 1];
            w  = data[(size_t)i * rows + 2]; h  = data[(size_t)i * rows + 3];
        }
        float s = -1.f; int c = 0;
        for (int k = 0; k < nc; k++) {
            float v = (data == out) ? data[(4 + k) * ncols + i] : data[(size_t)i * rows + 4 + k];
            if (v > s) { s = v; c = k; }
        }
        if (s > best) { best = s; max_cls = c; }
        if (s < conf_th) continue;
        Box b;
        b.x1 = cx - w * 0.5f; b.y1 = cy - h * 0.5f;
        b.x2 = cx + w * 0.5f; b.y2 = cy + h * 0.5f;
        b.score = s; b.cls = c;
        boxes.push_back(b);
    }
    printf("YOLO_STATS raw_det=%d best=%.4f best_cls=%d\n", (int)boxes.size(), best, max_cls);

    // Greedy NMS. Global (not per class) to match the numpy baseline the tensor
    // contract was validated against; per-class grouping is a known refinement.
    std::sort(boxes.begin(), boxes.end(), [](const Box &a, const Box &b) { return a.score > b.score; });
    std::vector<Box> keep;
    std::vector<char> dead(boxes.size(), 0);
    for (size_t i = 0; i < boxes.size(); i++) {
        if (dead[i]) continue;
        keep.push_back(boxes[i]);
        for (size_t j = i + 1; j < boxes.size(); j++)
            if (!dead[j] && iou(boxes[i], boxes[j]) > iou_th) dead[j] = 1;
    }
    double t4 = now_ms();

    for (size_t i = 0; i < keep.size(); i++) {
        Box &b = keep[i];
        // un-letterbox to source pixels
        float x1 = (b.x1 - pad_x) / scale, y1 = (b.y1 - pad_y) / scale;
        float x2 = (b.x2 - pad_x) / scale, y2 = (b.y2 - pad_y) / scale;
        printf("DET cls=%d score=%.4f x1=%.2f y1=%.2f x2=%.2f y2=%.2f\n",
               b.cls, b.score, x1, y1, x2, y2);
    }
    printf("YOLO_DETECT_COUNT %d\n", (int)keep.size());
    printf("YOLO_TIMING pre=%.2f load=%.2f infer=%.2f post=%.2f total=%.2f\n",
           t1 - t0, t2 - t1, t3 - t2, t4 - t3, t4 - t0);
    return 0;
}
