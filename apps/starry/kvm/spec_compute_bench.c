/* SPDX-License-Identifier: Apache-2.0 */
/*
 * Self-contained SPECint / SPECfp / STREAM compute & memory virtualization
 * benchmark for StarryOS L1 KVM vs L2 pure-Rust /dev/kvm vs L2 QEMU TCG.
 *
 * Workloads:
 *   1. specint_mcf_ptr   (505.mcf_r style): 16 MiB/thread Sattolo single-cycle
 *      pointer-chasing & integer cost relaxation stressing dependent loads and
 *      4-level nested page table (NPT) TLB misses.
 *   2. specint_lz_hash   (557.xz_r style): 4 MiB/thread hash-chain LZ77 match
 *      finder + token encoder + 64-bit FNV-1a integrity verification stressing
 *      branch prediction and unaligned byte/word accesses.
 *   3. specfp_dgemm_avx2 (519.lbm_r / LINPACK style): cache-tiled FP64 dense
 *      matrix multiplication C = A * B exercising 256-bit AVX2/FMA YMM state
 *      preservation across hardware #VMEXITs and timer interrupts, verified
 *      against an exact closed-form analytical product.
 *   4. stream_triad_npt  (McCalpin STREAM): 60 MiB (3 x 20 MiB FP64 vectors)
 *      measuring first-touch page-fault + NPT mapping throughput and 3-trial
 *      median Copy / Scale / Add / Triad memory bandwidth (GiB/s).
 */

#define _GNU_SOURCE
#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static double median3(double a, double b, double c) {
    if (a > b) {
        double t = a;
        a = b;
        b = t;
    }
    if (b > c) {
        double t = b;
        b = c;
        c = t;
    }
    if (a > b) {
        double t = a;
        a = b;
        b = t;
    }
    return b;
}

static uint64_t splitmix64(uint64_t *state) {
    uint64_t z = (*state += 0x9e3779b97f4a7c15ULL);
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
    return z ^ (z >> 31);
}

/* --- 1. SPECint MCF-style pointer-chasing & arc-potential relaxation --- */

struct mcf_node {
    uint32_t next;
    uint32_t mate;
    int32_t potential;
    int32_t cost;
};

struct mcf_worker_arg {
    int tid;
    size_t nr_nodes;
    size_t steps;
    pthread_barrier_t *barrier;
    uint64_t elapsed_ns;
    uint64_t checksum;
};

static void *mcf_worker(void * raw) {
    struct mcf_worker_arg *arg = (struct mcf_worker_arg *)raw;
    const size_t n = arg->nr_nodes; /* must be power of two */
    struct mcf_node *nodes = aligned_alloc(64, n * sizeof(*nodes));
    if (!nodes) {
        fprintf(stderr, "SPEC_BENCH_FAIL: mcf aligned_alloc failed\n");
        exit(1);
    }

    for (size_t i = 0; i < n; i++) {
        nodes[i].next = (uint32_t)i;
        nodes[i].mate = (uint32_t)((i * 2654435761U) & (n - 1));
        nodes[i].potential = (int32_t)((i & 1023U) - 512);
        nodes[i].cost = (int32_t)(((i * 97U + (size_t)arg->tid * 31U) & 255U) + 1);
    }
    /* Sattolo's algorithm produces a single cyclic permutation of length n. */
    uint64_t rng = 0x517cc1b727220a95ULL ^ ((uint64_t)arg->tid << 32);
    for (size_t i = n - 1; i > 0; i--) {
        size_t j = (size_t)(splitmix64(&rng) % i);
        uint32_t tmp = nodes[i].next;
        nodes[i].next = nodes[j].next;
        nodes[j].next = tmp;
    }

    pthread_barrier_wait(arg->barrier);
    uint64_t t0 = monotonic_ns();

    uint32_t cur = 0;
    int64_t acc = 0;
    size_t visited_zero = 0;
    const size_t steps = arg->steps;
    for (size_t s = 0; s < steps; s++) {
        struct mcf_node *nd = &nodes[cur];
        uint32_t nxt = nd->next;
        int32_t slack = nd->cost - nd->potential + nodes[nd->mate].potential;
        if (slack < 0) {
            nd->potential += slack >> 1;
            acc += slack;
        } else {
            nd->potential -= (slack >> 3) + 1;
            acc ^= (int64_t)(uint32_t)slack;
        }
        cur = nxt;
        if (cur == 0) {
            visited_zero++;
        }
    }
    __asm__ volatile("" : "+r"(acc), "+r"(cur) :: "memory");
    uint64_t t1 = monotonic_ns();

    /* Because Sattolo produces a cycle of exact length n, cur == 0 every n steps. */
    size_t expected_cycles = steps / n;
    if (visited_zero != expected_cycles || (steps % n == 0 && cur != 0)) {
        fprintf(stderr,
                "SPEC_BENCH_CHECKSUM_FAIL: mcf cycle corrupted (tid=%d visited=%zu expected=%zu cur=%u)\n",
                arg->tid, visited_zero, expected_cycles, cur);
        exit(2);
    }

    arg->elapsed_ns = t1 - t0;
    arg->checksum = (uint64_t)acc ^ ((uint64_t)cur << 17);
    free(nodes);
    return NULL;
}

static double run_mcf_trial(int threads, size_t nr_nodes, size_t steps_per_thread, uint64_t *chk_out) {
    pthread_t tids[64];
    struct mcf_worker_arg args[64];
    pthread_barrier_t barrier;
    pthread_barrier_init(&barrier, NULL, (unsigned)threads);

    for (int i = 0; i < threads; i++) {
        args[i].tid = i;
        args[i].nr_nodes = nr_nodes;
        args[i].steps = steps_per_thread;
        args[i].barrier = &barrier;
        args[i].elapsed_ns = 0;
        args[i].checksum = 0;
        if (pthread_create(&tids[i], NULL, mcf_worker, &args[i]) != 0) {
            perror("pthread_create mcf");
            exit(1);
        }
    }

    uint64_t max_ns = 0;
    uint64_t chk = 0;
    for (int i = 0; i < threads; i++) {
        pthread_join(tids[i], NULL);
        if (args[i].elapsed_ns > max_ns) {
            max_ns = args[i].elapsed_ns;
        }
        chk ^= args[i].checksum + ((uint64_t)i * 0x9e3779b9ULL);
    }
    pthread_barrier_destroy(&barrier);
    *chk_out = chk;
    double total_mops = ((double)threads * (double)steps_per_thread) / 1e6;
    return total_mops / ((double)max_ns / 1e9);
}

/* --- 2. SPECint LZ77 Hash-Chain Compression & Decompression Verification --- */

#define LZ_HASH_BITS 15
#define LZ_HASH_SIZE (1U << LZ_HASH_BITS)
#define LZ_WINDOW_MASK 0x7fffU

struct lz_worker_arg {
    int tid;
    size_t buf_size;
    int rounds;
    pthread_barrier_t *barrier;
    uint64_t elapsed_ns;
    uint64_t checksum;
};

static inline uint32_t lz_hash4(uint32_t v) {
    return (v * 2654435761U) >> (32 - LZ_HASH_BITS);
}

static size_t lz_compress_stream(const uint8_t *src, size_t len, uint8_t *dst,
                                 int32_t *head, int32_t *prev) {
    for (size_t i = 0; i < LZ_HASH_SIZE; i++) {
        head[i] = -1;
    }
    size_t ip = 0;
    size_t op = 0;
    const size_t limit = len > 12 ? len - 12 : 0;

    while (ip < limit) {
        uint32_t seq4;
        memcpy(&seq4, src + ip, 4);
        uint32_t h = lz_hash4(seq4);
        int32_t cand = head[h];
        prev[ip & LZ_WINDOW_MASK] = cand;
        head[h] = (int32_t)ip;

        size_t best_len = 3;
        size_t best_dist = 0;
        int chain = 0;
        while (cand >= 0 && (ip - (size_t)cand) <= LZ_WINDOW_MASK && chain < 12) {
            uint32_t cand4;
            memcpy(&cand4, src + cand, 4);
            if (cand4 == seq4) {
                size_t mlen = 4;
                size_t max_m = len - ip;
                if (max_m > 258) {
                    max_m = 258;
                }
                while (mlen < max_m && src[cand + mlen] == src[ip + mlen]) {
                    mlen++;
                }
                if (mlen > best_len) {
                    best_len = mlen;
                    best_dist = ip - (size_t)cand;
                    if (mlen >= 64) {
                        break;
                    }
                }
            }
            cand = prev[(size_t)cand & LZ_WINDOW_MASK];
            chain++;
        }

        if (best_len >= 4) {
            /* Token: 0x80 | (len - 4 < 127), followed by 2-byte distance */
            uint8_t tag = (uint8_t)(0x80U | (best_len - 4 > 126 ? 126 : best_len - 4));
            size_t emit_len = (tag & 0x7fU) + 4;
            dst[op++] = tag;
            dst[op++] = (uint8_t)(best_dist & 0xffU);
            dst[op++] = (uint8_t)((best_dist >> 8) & 0xffU);
            for (size_t k = 1; k < emit_len; k++) {
                size_t pos = ip + k;
                if (pos < limit) {
                    uint32_t s4;
                    memcpy(&s4, src + pos, 4);
                    uint32_t hk = lz_hash4(s4);
                    prev[pos & LZ_WINDOW_MASK] = head[hk];
                    head[hk] = (int32_t)pos;
                }
            }
            ip += emit_len;
        } else {
            uint8_t lit = src[ip++];
            if (lit >= 0x80U) {
                dst[op++] = 0xffU;
            }
            dst[op++] = lit;
        }
    }
    while (ip < len) {
        uint8_t lit = src[ip++];
        if (lit >= 0x80U) {
            dst[op++] = 0xffU;
        }
        dst[op++] = lit;
    }
    return op;
}

static size_t lz_decompress_verify(const uint8_t *comp, size_t clen, uint8_t *out, size_t max_out) {
    size_t ip = 0;
    size_t op = 0;
    while (ip < clen) {
        uint8_t tag = comp[ip++];
        if (tag == 0xffU) {
            if (ip >= clen || op >= max_out) return 0;
            out[op++] = comp[ip++];
        } else if ((tag & 0x80U) != 0) {
            if (ip + 1 >= clen) return 0;
            size_t dist = (size_t)comp[ip] | ((size_t)comp[ip + 1] << 8);
            ip += 2;
            size_t mlen = (size_t)(tag & 0x7fU) + 4;
            if (dist == 0 || dist > op || op + mlen > max_out) return 0;
            for (size_t k = 0; k < mlen; k++) {
                out[op] = out[op - dist];
                op++;
            }
        } else {
            if (op >= max_out) return 0;
            out[op++] = tag;
        }
    }
    return op;
}

static void fill_structured_corpus(uint8_t *buf, size_t len, int tid) {
    static const char *tokens[] = {
        "fn vcpu_run_loop(vcpu: &Arc<KvmVcpu>, current: &UserTaskRef) -> StarryResult<usize> {\n",
        "    let npt_root = vcpu.vm.memory.lock().root_paddr().as_usize() as u64;\n",
        "    if vcpu.kick_requested.load(Ordering::SeqCst) { return Ok(None); }\n",
        "    {\"exit_reason\":\"KVM_EXIT_IO\",\"port\":1016,\"size\":1,\"mmio\":false}\n",
        "    controls.image_mut().control.tlb_control.set(svm_tlb as u8);\n",
        "    state.vlapic.handle_mmio_write(0xfee0_00b0, X86AccessWidth::Dword, 0);\n",
    };
    uint64_t rng = 0x243f6a8885a308d3ULL ^ (uint64_t)tid;
    size_t pos = 0;
    while (pos < len) {
        uint64_t r = splitmix64(&rng);
        if ((r & 3ULL) != 0) {
            const char *tok = tokens[r % 6];
            size_t tlen = strlen(tok);
            if (pos + tlen > len) tlen = len - pos;
            memcpy(buf + pos, tok, tlen);
            pos += tlen;
        } else {
            size_t blen = 16 + (size_t)((r >> 8) & 31ULL);
            if (pos + blen > len) blen = len - pos;
            for (size_t i = 0; i < blen; i++) {
                buf[pos + i] = (uint8_t)((r >> ((i & 7) * 8)) ^ (i * 17U));
            }
            pos += blen;
        }
    }
}

static void *lz_worker(void *raw) {
    struct lz_worker_arg *arg = (struct lz_worker_arg *)raw;
    const size_t len = arg->buf_size;
    uint8_t *src = malloc(len);
    uint8_t *comp = malloc(len * 2 + 64);
    uint8_t *ver = malloc(len);
    int32_t *head = malloc(LZ_HASH_SIZE * sizeof(*head));
    int32_t *prev = malloc((LZ_WINDOW_MASK + 1U) * sizeof(*prev));
    if (!src || !comp || !ver || !head || !prev) {
        fprintf(stderr, "SPEC_BENCH_FAIL: lz malloc failed\n");
        exit(1);
    }

    fill_structured_corpus(src, len, arg->tid);

    pthread_barrier_wait(arg->barrier);
    uint64_t t0 = monotonic_ns();

    size_t clen = 0;
    uint64_t fnv = 0xcbf29ce484222325ULL;
    for (int r = 0; r < arg->rounds; r++) {
        src[r & (len - 1)] ^= (uint8_t)(r + 1);
        clen = lz_compress_stream(src, len, comp, head, prev);
        for (size_t i = 0; i < clen; i += 64) {
            fnv ^= comp[i];
            fnv *= 0x100000001b3ULL;
        }
    }
    __asm__ volatile("" : "+r"(fnv) :: "memory");
    uint64_t t1 = monotonic_ns();

    /* Decompress final round and prove bit-exact roundtrip recovery! */
    size_t dlen = lz_decompress_verify(comp, clen, ver, len);
    if (dlen != len || memcmp(src, ver, len) != 0 || clen >= len) {
        fprintf(stderr,
                "SPEC_BENCH_CHECKSUM_FAIL: lz roundtrip mismatch (tid=%d len=%zu clen=%zu dlen=%zu)\n",
                arg->tid, len, clen, dlen);
        exit(2);
    }

    arg->elapsed_ns = t1 - t0;
    arg->checksum = fnv ^ (uint64_t)clen;
    free(src);
    free(comp);
    free(ver);
    free(head);
    free(prev);
    return NULL;
}

static double run_lz_trial(int threads, size_t buf_size, int rounds, uint64_t *chk_out) {
    pthread_t tids[64];
    struct lz_worker_arg args[64];
    pthread_barrier_t barrier;
    pthread_barrier_init(&barrier, NULL, (unsigned)threads);

    for (int i = 0; i < threads; i++) {
        args[i].tid = i;
        args[i].buf_size = buf_size;
        args[i].rounds = rounds;
        args[i].barrier = &barrier;
        args[i].elapsed_ns = 0;
        args[i].checksum = 0;
        if (pthread_create(&tids[i], NULL, lz_worker, &args[i]) != 0) {
            perror("pthread_create lz");
            exit(1);
        }
    }

    uint64_t max_ns = 0;
    uint64_t chk = 0;
    for (int i = 0; i < threads; i++) {
        pthread_join(tids[i], NULL);
        if (args[i].elapsed_ns > max_ns) {
            max_ns = args[i].elapsed_ns;
        }
        chk ^= args[i].checksum;
    }
    pthread_barrier_destroy(&barrier);
    *chk_out = chk;
    double total_mib = ((double)threads * (double)buf_size * (double)rounds) / (1024.0 * 1024.0);
    return total_mib / ((double)max_ns / 1e9);
}

/* --- 3. SPECfp Dense FP64 Tiled Matrix Multiply (AVX2/FMA YMM state check) --- */

struct dgemm_worker_arg {
    int tid;
    int n;
    int repeats;
    pthread_barrier_t *barrier;
    uint64_t elapsed_ns;
    double max_err;
};

static void *dgemm_worker(void *raw) {
    struct dgemm_worker_arg *arg = (struct dgemm_worker_arg *)raw;
    const int n = arg->n;
    const size_t bytes = (size_t)n * (size_t)n * sizeof(double);
    double *a = aligned_alloc(64, bytes);
    double *b = aligned_alloc(64, bytes);
    double *c = aligned_alloc(64, bytes);
    if (!a || !b || !c) {
        fprintf(stderr, "SPEC_BENCH_FAIL: dgemm aligned_alloc failed\n");
        exit(1);
    }

    /*
     * Choose A[i,k] = (i + 1) * (k + 1) / N^2 and B[k,j] = (k + 1) * (j + 2) / N^2
     * so C[i,j] has an exact closed-form analytical value:
     *   sum_{k=1..N} k^2 = N*(N+1)*(2N+1)/6
     *   => C[i,j] = repeats * (i + 1) * (j + 2) * (N*(N+1)*(2N+1)/6) / N^4
     * Any corruption of YMM0..YMM15 across #VMEXIT / GuestXstate immediately breaks C!
     */
    const double inv_n2 = 1.0 / ((double)n * (double)n);
    for (int i = 0; i < n; i++) {
        for (int j = 0; j < n; j++) {
            a[i * n + j] = (double)(i + 1 + arg->tid) * (double)(j + 1) * inv_n2;
            b[i * n + j] = (double)(i + 1) * (double)(j + 2) * inv_n2;
            c[i * n + j] = 0.0;
        }
    }

    pthread_barrier_wait(arg->barrier);
    uint64_t t0 = monotonic_ns();

    const int tile = 32;
    for (int rep = 0; rep < arg->repeats; rep++) {
        for (int ii = 0; ii < n; ii += tile) {
            int i_end = ii + tile < n ? ii + tile : n;
            for (int kk = 0; kk < n; kk += tile) {
                int k_end = kk + tile < n ? kk + tile : n;
                for (int jj = 0; jj < n; jj += tile) {
                    int j_end = jj + tile < n ? jj + tile : n;
                    for (int i = ii; i < i_end; i++) {
                        double * restrict ci = &c[i * n];
                        const double * restrict ai = &a[i * n];
                        for (int k = kk; k < k_end; k++) {
                            double aik = ai[k];
                            const double * restrict bk = &b[k * n];
                            for (int j = jj; j < j_end; j++) {
                                ci[j] += aik * bk[j];
                            }
                        }
                    }
                }
            }
        }
        __asm__ volatile("" :: "r"(c) : "memory");
    }
    uint64_t t1 = monotonic_ns();

    const double sum_k2 = ((double)n * (double)(n + 1) * (double)(2 * n + 1)) / 6.0;
    const double scale = (double)arg->repeats * sum_k2 * inv_n2 * inv_n2;
    double max_rel_err = 0.0;
    for (int i = 0; i < n; i += 7) {
        for (int j = 0; j < n; j += 11) {
            double expected = (double)(i + 1 + arg->tid) * (double)(j + 2) * scale;
            double got = c[i * n + j];
            double rel = fabs(got - expected) / (fabs(expected) + 1e-15);
            if (rel > max_rel_err) {
                max_rel_err = rel;
            }
        }
    }
    if (!(max_rel_err < 1e-10)) {
        fprintf(stderr,
                "SPEC_BENCH_CHECKSUM_FAIL: dgemm FP64/AVX2 state corrupted (tid=%d max_rel_err=%.3e)\n",
                arg->tid, max_rel_err);
        exit(2);
    }

    arg->elapsed_ns = t1 - t0;
    arg->max_err = max_rel_err;
    free(a);
    free(b);
    free(c);
    return NULL;
}

static double run_dgemm_trial(int threads, int n, int repeats, double *err_out) {
    pthread_t tids[64];
    struct dgemm_worker_arg args[64];
    pthread_barrier_t barrier;
    pthread_barrier_init(&barrier, NULL, (unsigned)threads);

    for (int i = 0; i < threads; i++) {
        args[i].tid = i;
        args[i].n = n;
        args[i].repeats = repeats;
        args[i].barrier = &barrier;
        args[i].elapsed_ns = 0;
        args[i].max_err = 0.0;
        if (pthread_create(&tids[i], NULL, dgemm_worker, &args[i]) != 0) {
            perror("pthread_create dgemm");
            exit(1);
        }
    }

    uint64_t max_ns = 0;
    double worst_err = 0.0;
    for (int i = 0; i < threads; i++) {
        pthread_join(tids[i], NULL);
        if (args[i].elapsed_ns > max_ns) {
            max_ns = args[i].elapsed_ns;
        }
        if (args[i].max_err > worst_err) {
            worst_err = args[i].max_err;
        }
    }
    pthread_barrier_destroy(&barrier);
    *err_out = worst_err;
    double flops = (double)threads * (double)repeats * 2.0 * (double)n * (double)n * (double)n;
    return (flops / 1e9) / ((double)max_ns / 1e9);
}

/* --- 4. McCalpin STREAM Triad & First-Touch NPT Fault Bandwidth --- */

struct stream_slice_arg {
    double *a;
    double *b;
    double *c;
    size_t begin;
    size_t end;
    double scalar;
    int op; /* 0=copy, 1=scale, 2=add, 3=triad */
    pthread_barrier_t *barrier;
};

static void *stream_worker(void *raw) {
    struct stream_slice_arg *s = (struct stream_slice_arg *)raw;
    double * restrict a = s->a;
    double * restrict b = s->b;
    double * restrict c = s->c;
    const size_t begin = s->begin;
    const size_t end = s->end;
    const double q = s->scalar;

    pthread_barrier_wait(s->barrier);
    switch (s->op) {
        case 0:
            for (size_t i = begin; i < end; i++) c[i] = a[i];
            break;
        case 1:
            for (size_t i = begin; i < end; i++) b[i] = q * c[i];
            break;
        case 2:
            for (size_t i = begin; i < end; i++) c[i] = a[i] + b[i];
            break;
        case 3:
            for (size_t i = begin; i < end; i++) a[i] = b[i] + q * c[i];
            break;
    }
    __asm__ volatile("" :: "r"(a), "r"(b), "r"(c) : "memory");
    pthread_barrier_wait(s->barrier);
    return NULL;
}

static double run_stream_op(int threads, double *a, double *b, double *c,
                            size_t elems, int op, double bytes_mult) {
    pthread_t tids[64];
    struct stream_slice_arg args[64];
    pthread_barrier_t barrier;
    pthread_barrier_init(&barrier, NULL, (unsigned)threads + 1U);

    size_t chunk = elems / (size_t)threads;
    for (int i = 0; i < threads; i++) {
        args[i].a = a;
        args[i].b = b;
        args[i].c = c;
        args[i].begin = (size_t)i * chunk;
        args[i].end = (i == threads - 1) ? elems : ((size_t)(i + 1) * chunk);
        args[i].scalar = 3.0;
        args[i].op = op;
        args[i].barrier = &barrier;
        if (pthread_create(&tids[i], NULL, stream_worker, &args[i]) != 0) {
            perror("pthread_create stream");
            exit(1);
        }
    }

    pthread_barrier_wait(&barrier);
    uint64_t t0 = monotonic_ns();
    pthread_barrier_wait(&barrier);
    uint64_t t1 = monotonic_ns();

    for (int i = 0; i < threads; i++) {
        pthread_join(tids[i], NULL);
    }
    pthread_barrier_destroy(&barrier);

    double total_gib = (bytes_mult * (double)elems * sizeof(double)) / (1024.0 * 1024.0 * 1024.0);
    return total_gib / ((double)(t1 - t0) / 1e9);
}

static void run_stream_suite(const char *label, int threads, size_t total_mib,
                             double *firsttouch_ms_out, double *triad_gibs_out) {
    size_t array_bytes = (total_mib * 1024ULL * 1024ULL) / 3ULL;
    array_bytes &= ~63ULL;
    size_t elems = array_bytes / sizeof(double);

    double *a = malloc(array_bytes);
    double *b = malloc(array_bytes);
    double *c = malloc(array_bytes);
    if (!a || !b || !c) {
        fprintf(stderr, "SPEC_BENCH_FAIL: stream malloc(%zu MiB) failed\n", total_mib);
        exit(1);
    }

    /* Measure first-touch demand-paging + NPT leaf population across all 3 arrays */
    uint64_t ft0 = monotonic_ns();
    for (size_t i = 0; i < elems; i++) {
        a[i] = 1.0;
        b[i] = 2.0;
        c[i] = 0.0;
    }
    __asm__ volatile("" :: "r"(a), "r"(b), "r"(c) : "memory");
    uint64_t ft1 = monotonic_ns();
    double ft_ms = (double)(ft1 - ft0) / 1e6;

    double copy_s[3], scale_s[3], add_s[3], triad_s[3];
    for (int t = 0; t < 3; t++) {
        copy_s[t] = run_stream_op(threads, a, b, c, elems, 0, 2.0);
        scale_s[t] = run_stream_op(threads, a, b, c, elems, 1, 2.0);
        add_s[t] = run_stream_op(threads, a, b, c, elems, 2, 3.0);
        triad_s[t] = run_stream_op(threads, a, b, c, elems, 3, 3.0);
    }

    /* Analytical verification after 3 full Copy -> Scale(3) -> Add -> Triad(3) cycles:
     * Initial: a0 = 1, b0 = 2, c0 = 0
     * Cycle:   c = a; b = 3*c = 3*a; c = a + b = 4*a; a_next = b + 3*c = 3*a + 12*a = 15*a
     * After 3 cycles: a = 15^3 = 3375, b = 3 * 15^2 = 675, c = 4 * 15^2 = 900.
     */
    for (size_t i = 0; i < elems; i += 4093) {
        if (fabs(a[i] - 3375.0) > 1e-9 || fabs(b[i] - 675.0) > 1e-9 || fabs(c[i] - 900.0) > 1e-9) {
            fprintf(stderr,
                    "SPEC_BENCH_CHECKSUM_FAIL: STREAM analytical mismatch at idx=%zu (a=%.3f b=%.3f c=%.3f)\n",
                    i, a[i], b[i], c[i]);
            exit(2);
        }
    }

    double copy_med = median3(copy_s[0], copy_s[1], copy_s[2]);
    double scale_med = median3(scale_s[0], scale_s[1], scale_s[2]);
    double add_med = median3(add_s[0], add_s[1], add_s[2]);
    double triad_med = median3(triad_s[0], triad_s[1], triad_s[2]);

    printf("SPEC_STREAM label=%s threads=%d working_set_mib=%zu firsttouch_ms=%.2f "
           "copy_gibs=%.2f scale_gibs=%.2f add_gibs=%.2f triad_gibs=%.2f\n",
           label, threads, (elems * 3 * sizeof(double)) / (1024 * 1024),
           ft_ms, copy_med, scale_med, add_med, triad_med);

    *firsttouch_ms_out = ft_ms;
    *triad_gibs_out = triad_med;
    free(a);
    free(b);
    free(c);
}

static void usage(const char *prog) {
    fprintf(stderr,
            "Usage: %s [--label NAME] [--threads N] [--stream-mib M] [--quick]\n",
            prog);
}

int main(int argc, char **argv) {
    const char *label = "starry";
    int threads = 1;
    size_t stream_mib = 60;
    int quick = 0;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--label") == 0 && i + 1 < argc) {
            label = argv[++i];
        } else if (strcmp(argv[i], "--threads") == 0 && i + 1 < argc) {
            threads = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--stream-mib") == 0 && i + 1 < argc) {
            stream_mib = (size_t)atol(argv[++i]);
        } else if (strcmp(argv[i], "--quick") == 0) {
            quick = 1;
        } else if (strcmp(argv[i], "-h") == 0 || strcmp(argv[i], "--help") == 0) {
            usage(argv[0]);
            return 0;
        } else {
            fprintf(stderr, "error: unknown option '%s'\n", argv[i]);
            usage(argv[0]);
            return 1;
        }
    }

    if (threads < 1 || threads > 64) {
        fprintf(stderr, "error: --threads must be in 1..64 (got %d)\n", threads);
        return 1;
    }

    /* Workload sizing: full benchmark vs quick self-test mode */
    size_t mcf_nodes = quick ? (1ULL << 16) : (1ULL << 20); /* 1 MiB quick, 16 MiB/thread full */
    size_t mcf_steps = quick ? (1ULL << 17) : (1ULL << 22); /* 4.19M dependent hops/thread */
    size_t lz_bytes  = quick ? (256ULL * 1024ULL) : (2ULL * 1024ULL * 1024ULL);
    int    lz_rounds = quick ? 1 : 3;
    int    dgemm_n   = quick ? 128 : 320;
    int    dgemm_rep = quick ? 1 : 2;
    if (quick) {
        stream_mib = 12;
    }

    double mcf_s[3], lz_s[3], fp_s[3];
    uint64_t mcf_chk = 0, lz_chk = 0;
    double fp_err = 0.0;
    int trials = quick ? 1 : 3;

    for (int t = 0; t < trials; t++) {
        mcf_s[t] = run_mcf_trial(threads, mcf_nodes, mcf_steps, &mcf_chk);
        lz_s[t] = run_lz_trial(threads, lz_bytes, lz_rounds, &lz_chk);
        fp_s[t] = run_dgemm_trial(threads, dgemm_n, dgemm_rep, &fp_err);
    }

    double mcf_med = (trials == 3) ? median3(mcf_s[0], mcf_s[1], mcf_s[2]) : mcf_s[0];
    double lz_med  = (trials == 3) ? median3(lz_s[0], lz_s[1], lz_s[2])   : lz_s[0];
    double fp_med  = (trials == 3) ? median3(fp_s[0], fp_s[1], fp_s[2])   : fp_s[0];

    double ft_ms = 0.0, triad_gibs = 0.0;
    run_stream_suite(label, threads, stream_mib, &ft_ms, &triad_gibs);

    printf("SPEC_METRIC label=%s threads=%d specint_mcf_mops=%.2f specint_lz_mibs=%.2f "
           "specfp_dgemm_gflops=%.2f stream_triad_gibs=%.2f firsttouch_ms=%.2f "
           "mcf_chk=%#llx lz_chk=%#llx fp_err=%.2e\n",
           label, threads, mcf_med, lz_med, fp_med, triad_gibs, ft_ms,
           (unsigned long long)mcf_chk, (unsigned long long)lz_chk, fp_err);
    return 0;
}
