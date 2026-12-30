#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <dlfcn.h>
#include <onnxruntime_c_api.h>

typedef struct CovOrtSession {
    const OrtApi *api;
    OrtSession *session;
    OrtMemoryInfo *mem_info;
    char *input_name;
    char *output_name;
    int64_t input_dims[8];
    size_t input_rank;
} CovOrtSession;

static pthread_mutex_t g_ort_env_mu = PTHREAD_MUTEX_INITIALIZER;
static OrtEnv *g_ort_env = NULL;
static const OrtApi *g_ort_api = NULL;
static void *g_ort_dl = NULL;

typedef const OrtApiBase *(*OrtGetApiBaseFn)(void);

static const OrtApi *get_ort_api(void) {
    pthread_mutex_lock(&g_ort_env_mu);
    if (!g_ort_api) {
        const char *env_lib = getenv("COVALENCE_ORT_LIB");
        if (env_lib && *env_lib) {
            g_ort_dl = dlopen(env_lib, RTLD_LAZY | RTLD_LOCAL);
        }
#ifdef COVALENCE_ORT_DEFAULT_LIB
        if (!g_ort_dl) {
            g_ort_dl = dlopen(COVALENCE_ORT_DEFAULT_LIB, RTLD_LAZY | RTLD_LOCAL);
        }
#endif
        if (!g_ort_dl) {
            g_ort_dl = dlopen("libonnxruntime.so.1", RTLD_LAZY | RTLD_LOCAL);
        }
        if (!g_ort_dl) {
            g_ort_dl = dlopen("libonnxruntime.so", RTLD_LAZY | RTLD_LOCAL);
        }
        if (g_ort_dl) {
            OrtGetApiBaseFn get_base = (OrtGetApiBaseFn)dlsym(g_ort_dl, "OrtGetApiBase");
            if (get_base) {
                const OrtApiBase *base = get_base();
                if (base) {
                    g_ort_api = base->GetApi(ORT_API_VERSION);
                }
            }
        }
    }
    const OrtApi *api = g_ort_api;
    pthread_mutex_unlock(&g_ort_env_mu);
    return api;
}

static OrtEnv *get_ort_env(const OrtApi *api) {
    pthread_mutex_lock(&g_ort_env_mu);
    if (!g_ort_env) {
        OrtStatus *st = api->CreateEnv(ORT_LOGGING_LEVEL_ERROR, "covalence", &g_ort_env);
        if (st) {
            api->ReleaseStatus(st);
            g_ort_env = NULL;
        }
    }
    OrtEnv *env = g_ort_env;
    pthread_mutex_unlock(&g_ort_env_mu);
    return env;
}

static char *dup_ort_str(const char *s) {
    if (!s) return NULL;
    size_t n = strlen(s);
    char *copy = (char *)malloc(n + 1);
    if (copy) memcpy(copy, s, n + 1);
    return copy;
}

CovOrtSession *cov_ort_session_new(const char *model_path, int intra_threads) {
    if (!model_path || !*model_path) return NULL;
    const OrtApi *api = get_ort_api();
    if (!api) return NULL;
    OrtEnv *env = get_ort_env(api);
    if (!env) return NULL;

    OrtSessionOptions *opts = NULL;
    OrtStatus *st = api->CreateSessionOptions(&opts);
    if (st) {
        api->ReleaseStatus(st);
        return NULL;
    }

    if (intra_threads < 1) intra_threads = 1;
    if (intra_threads > 8) intra_threads = 8;
    st = api->SetIntraOpNumThreads(opts, intra_threads);
    if (st) { api->ReleaseStatus(st); }
    st = api->SetInterOpNumThreads(opts, 1);
    if (st) { api->ReleaseStatus(st); }
    st = api->SetSessionGraphOptimizationLevel(opts, ORT_ENABLE_ALL);
    if (st) { api->ReleaseStatus(st); }

    OrtSession *session = NULL;
    st = api->CreateSession(env, model_path, opts, &session);
    api->ReleaseSessionOptions(opts);
    if (st || !session) {
        if (st) api->ReleaseStatus(st);
        return NULL;
    }

    OrtAllocator *alloc = NULL;
    st = api->GetAllocatorWithDefaultOptions(&alloc);
    if (st || !alloc) {
        if (st) api->ReleaseStatus(st);
        api->ReleaseSession(session);
        return NULL;
    }

    char *in_name_raw = NULL;
    char *out_name_raw = NULL;
    st = api->SessionGetInputName(session, 0, alloc, &in_name_raw);
    if (st || !in_name_raw) {
        if (st) api->ReleaseStatus(st);
        api->ReleaseSession(session);
        return NULL;
    }
    st = api->SessionGetOutputName(session, 0, alloc, &out_name_raw);
    if (st || !out_name_raw) {
        if (st) api->ReleaseStatus(st);
        OrtStatus *fst = api->AllocatorFree(alloc, in_name_raw);
        if (fst) api->ReleaseStatus(fst);
        api->ReleaseSession(session);
        return NULL;
    }

    char *in_name = dup_ort_str(in_name_raw);
    char *out_name = dup_ort_str(out_name_raw);
    {
        OrtStatus *fst = api->AllocatorFree(alloc, in_name_raw);
        if (fst) api->ReleaseStatus(fst);
        fst = api->AllocatorFree(alloc, out_name_raw);
        if (fst) api->ReleaseStatus(fst);
    }

    OrtMemoryInfo *mem_info = NULL;
    st = api->CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &mem_info);
    if (st || !mem_info || !in_name || !out_name) {
        if (st) api->ReleaseStatus(st);
        free(in_name);
        free(out_name);
        if (mem_info) api->ReleaseMemoryInfo(mem_info);
        api->ReleaseSession(session);
        return NULL;
    }

    CovOrtSession *s = (CovOrtSession *)calloc(1, sizeof(CovOrtSession));
    if (!s) {
        free(in_name);
        free(out_name);
        api->ReleaseMemoryInfo(mem_info);
        api->ReleaseSession(session);
        return NULL;
    }
    s->api = api;
    s->session = session;
    s->mem_info = mem_info;
    s->input_name = in_name;
    s->output_name = out_name;

    OrtTypeInfo *ti = NULL;
    st = api->SessionGetInputTypeInfo(session, 0, &ti);
    if (!st && ti) {
        const OrtTensorTypeAndShapeInfo *tsi = NULL;
        st = api->CastTypeInfoToTensorInfo(ti, &tsi);
        if (!st && tsi) {
            size_t rank = 0;
            st = api->GetDimensionsCount(tsi, &rank);
            if (!st && rank > 0 && rank <= 8) {
                st = api->GetDimensions(tsi, s->input_dims, rank);
                if (!st) {
                    s->input_rank = rank;
                } else {
                    api->ReleaseStatus(st);
                }
            } else if (st) {
                api->ReleaseStatus(st);
            }
        } else if (st) {
            api->ReleaseStatus(st);
        }
        api->ReleaseTypeInfo(ti);
    } else if (st) {
        api->ReleaseStatus(st);
    }

    return s;
}

size_t cov_ort_session_input_shape(
    const CovOrtSession *s,
    int64_t *dims_out,
    size_t max_rank
) {
    if (!s || !dims_out) return 0;
    size_t n = s->input_rank < max_rank ? s->input_rank : max_rank;
    for (size_t i = 0; i < n; ++i) {
        dims_out[i] = s->input_dims[i];
    }
    return s->input_rank;
}

int cov_ort_session_run_f32(
    CovOrtSession *s,
    const float *input_data,
    size_t input_len,
    const int64_t *input_shape,
    size_t input_rank,
    float **out_data,
    size_t *out_len,
    int64_t *out_shape,
    size_t *out_rank
) {
    if (!s || !input_data || !input_shape || input_rank == 0 || !out_data || !out_len || !out_shape || !out_rank) {
        return -1;
    }
    *out_data = NULL;
    *out_len = 0;
    *out_rank = 0;

    const OrtApi *api = s->api;
    OrtValue *in_tensor = NULL;
    OrtStatus *st = api->CreateTensorWithDataAsOrtValue(
        s->mem_info,
        (void *)input_data,
        input_len * sizeof(float),
        input_shape,
        input_rank,
        ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT,
        &in_tensor
    );
    if (st || !in_tensor) {
        if (st) api->ReleaseStatus(st);
        return -2;
    }

    const char *in_names[1] = { s->input_name };
    const char *out_names[1] = { s->output_name };
    OrtValue *out_tensor = NULL;
    st = api->Run(
        s->session,
        NULL,
        in_names,
        (const OrtValue *const *)&in_tensor,
        1,
        out_names,
        1,
        &out_tensor
    );
    api->ReleaseValue(in_tensor);
    if (st || !out_tensor) {
        if (st) api->ReleaseStatus(st);
        return -3;
    }

    OrtTensorTypeAndShapeInfo *tsi = NULL;
    st = api->GetTensorTypeAndShape(out_tensor, &tsi);
    if (st || !tsi) {
        if (st) api->ReleaseStatus(st);
        api->ReleaseValue(out_tensor);
        return -4;
    }

    size_t rank = 0;
    st = api->GetDimensionsCount(tsi, &rank);
    if (st || rank == 0 || rank > 8) {
        if (st) api->ReleaseStatus(st);
        api->ReleaseTensorTypeAndShapeInfo(tsi);
        api->ReleaseValue(out_tensor);
        return -5;
    }

    st = api->GetDimensions(tsi, out_shape, rank);
    api->ReleaseTensorTypeAndShapeInfo(tsi);
    if (st) {
        api->ReleaseStatus(st);
        api->ReleaseValue(out_tensor);
        return -6;
    }

    size_t total = 1;
    for (size_t i = 0; i < rank; ++i) {
        if (out_shape[i] <= 0) {
            api->ReleaseValue(out_tensor);
            return -7;
        }
        total *= (size_t)out_shape[i];
    }

    void *raw_out = NULL;
    st = api->GetTensorMutableData(out_tensor, &raw_out);
    if (st || !raw_out) {
        if (st) api->ReleaseStatus(st);
        api->ReleaseValue(out_tensor);
        return -8;
    }

    float *buf = (float *)malloc(total * sizeof(float));
    if (!buf) {
        api->ReleaseValue(out_tensor);
        return -9;
    }
    memcpy(buf, raw_out, total * sizeof(float));
    api->ReleaseValue(out_tensor);

    *out_data = buf;
    *out_len = total;
    *out_rank = rank;
    return 0;
}

void cov_ort_free_f32(float *p) {
    free(p);
}

void cov_ort_session_destroy(CovOrtSession *s) {
    if (!s) return;
    if (s->session) s->api->ReleaseSession(s->session);
    if (s->mem_info) s->api->ReleaseMemoryInfo(s->mem_info);
    free(s->input_name);
    free(s->output_name);
    free(s);
}
