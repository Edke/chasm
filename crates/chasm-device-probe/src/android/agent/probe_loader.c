#define _GNU_SOURCE

#include <errno.h>
#include <jni.h>
#include <jvmti.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

#include "probe_dex.h"

#define COMPOSE_INSPECT_SIG "Landroidx/compose/ui/platform/InspectableValueKt;"
#define MAX_SOCK_NAME 106
#define MAX_CMD_LEN 64

static JavaVM *g_vm = NULL;
static jvmtiEnv *g_jvmti = NULL;
static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
static char g_socket_name[MAX_SOCK_NAME + 1] = {0};
static int g_server_started = 0;
static atomic_int g_compose_flipped = 0;
static jclass g_probe_class = NULL;
static jmethodID g_snapshot_method = NULL;

static void flip_compose_inspector(JNIEnv *env, jclass cls) {
    if (env == NULL || cls == NULL) {
        return;
    }
    jmethodID setter = (*env)->GetStaticMethodID(
        env, cls, "setDebugInspectorInfoEnabled", "(Z)V");
    if (setter != NULL) {
        (*env)->CallStaticVoidMethod(env, cls, setter, JNI_TRUE);
        (*env)->ExceptionClear(env);
        atomic_store_explicit(&g_compose_flipped, 1, memory_order_release);
        return;
    }
    (*env)->ExceptionClear(env);

    jfieldID field = (*env)->GetStaticFieldID(
        env, cls, "isDebugInspectorInfoEnabled", "Z");
    if (field != NULL) {
        (*env)->SetStaticBooleanField(env, cls, field, JNI_TRUE);
        (*env)->ExceptionClear(env);
        atomic_store_explicit(&g_compose_flipped, 1, memory_order_release);
        return;
    }
    (*env)->ExceptionClear(env);
}

static void JNICALL on_class_prepare(
    jvmtiEnv *jvmti,
    JNIEnv *env,
    jthread thread,
    jclass klass
) {
    (void)thread;
    char *sig = NULL;
    if ((*jvmti)->GetClassSignature(jvmti, klass, &sig, NULL) != JVMTI_ERROR_NONE || sig == NULL) {
        return;
    }
    if (strcmp(sig, COMPOSE_INSPECT_SIG) == 0) {
        flip_compose_inspector(env, klass);
        (*jvmti)->SetEventNotificationMode(
            jvmti, JVMTI_DISABLE, JVMTI_EVENT_CLASS_PREPARE, NULL);
    }
    (*jvmti)->Deallocate(jvmti, (unsigned char *)sig);
}

static void check_loaded_compose(jvmtiEnv *jvmti, JNIEnv *env) {
    jint count = 0;
    jclass *classes = NULL;
    if ((*jvmti)->GetLoadedClasses(jvmti, &count, &classes) != JVMTI_ERROR_NONE || classes == NULL) {
        return;
    }
    for (jint i = 0; i < count; i++) {
        if (!atomic_load_explicit(&g_compose_flipped, memory_order_acquire)) {
            char *sig = NULL;
            if ((*jvmti)->GetClassSignature(jvmti, classes[i], &sig, NULL) == JVMTI_ERROR_NONE
                    && sig != NULL) {
                if (strcmp(sig, COMPOSE_INSPECT_SIG) == 0) {
                    flip_compose_inspector(env, classes[i]);
                }
                (*jvmti)->Deallocate(jvmti, (unsigned char *)sig);
            }
        }
        (*env)->DeleteLocalRef(env, classes[i]);
    }
    (*jvmti)->Deallocate(jvmti, (unsigned char *)classes);
}

static jobject get_app_class_loader(JNIEnv *env) {
    jclass at = (*env)->FindClass(env, "android/app/ActivityThread");
    if (at != NULL) {
        jmethodID cur_app = (*env)->GetStaticMethodID(
            env, at, "currentApplication", "()Landroid/app/Application;");
        if (cur_app != NULL) {
            jobject app = (*env)->CallStaticObjectMethod(env, at, cur_app);
            if (app != NULL && !(*env)->ExceptionCheck(env)) {
                jclass app_cls = (*env)->GetObjectClass(env, app);
                jmethodID get_cl = (*env)->GetMethodID(
                    env, app_cls, "getClassLoader", "()Ljava/lang/ClassLoader;");
                jobject cl = NULL;
                if (get_cl != NULL) {
                    cl = (*env)->CallObjectMethod(env, app, get_cl);
                    if ((*env)->ExceptionCheck(env)) {
                        (*env)->ExceptionClear(env);
                        cl = NULL;
                    }
                }
                (*env)->DeleteLocalRef(env, app_cls);
                (*env)->DeleteLocalRef(env, app);
                (*env)->DeleteLocalRef(env, at);
                if (cl != NULL) {
                    return cl;
                }
            }
            if (app != NULL) {
                (*env)->DeleteLocalRef(env, app);
            }
        }
        (*env)->DeleteLocalRef(env, at);
    }
    (*env)->ExceptionClear(env);

    jclass cl_cls = (*env)->FindClass(env, "java/lang/ClassLoader");
    if (cl_cls == NULL) {
        (*env)->ExceptionClear(env);
        return NULL;
    }
    jmethodID get_sys = (*env)->GetStaticMethodID(
        env, cl_cls, "getSystemClassLoader", "()Ljava/lang/ClassLoader;");
    jobject sys_cl = NULL;
    if (get_sys != NULL) {
        sys_cl = (*env)->CallStaticObjectMethod(env, cl_cls, get_sys);
        if ((*env)->ExceptionCheck(env)) {
            (*env)->ExceptionClear(env);
            sys_cl = NULL;
        }
    }
    (*env)->DeleteLocalRef(env, cl_cls);
    return sys_cl;
}

static bool ensure_probe_loaded(JNIEnv *env) {
    if (g_probe_class != NULL && g_snapshot_method != NULL) {
        return true;
    }

    jobject parent_cl = get_app_class_loader(env);
    jbyteArray dex_arr = (*env)->NewByteArray(env, (jsize)PROBE_DEX_LEN);
    if (dex_arr == NULL) {
        (*env)->ExceptionClear(env);
        if (parent_cl != NULL) (*env)->DeleteLocalRef(env, parent_cl);
        return false;
    }
    (*env)->SetByteArrayRegion(env, dex_arr, 0, (jsize)PROBE_DEX_LEN, (const jbyte *)PROBE_DEX);

    jclass bb_cls = (*env)->FindClass(env, "java/nio/ByteBuffer");
    jobject bb = NULL;
    if (bb_cls != NULL) {
        jmethodID wrap = (*env)->GetStaticMethodID(
            env, bb_cls, "wrap", "([B)Ljava/nio/ByteBuffer;");
        if (wrap != NULL) {
            bb = (*env)->CallStaticObjectMethod(env, bb_cls, wrap, dex_arr);
        }
        (*env)->DeleteLocalRef(env, bb_cls);
    }
    (*env)->DeleteLocalRef(env, dex_arr);
    if (bb == NULL || (*env)->ExceptionCheck(env)) {
        (*env)->ExceptionClear(env);
        if (bb != NULL) (*env)->DeleteLocalRef(env, bb);
        if (parent_cl != NULL) (*env)->DeleteLocalRef(env, parent_cl);
        return false;
    }

    jclass loader_cls = (*env)->FindClass(env, "dalvik/system/InMemoryDexClassLoader");
    jobject loader = NULL;
    if (loader_cls != NULL) {
        jmethodID ctor = (*env)->GetMethodID(
            env, loader_cls, "<init>", "(Ljava/nio/ByteBuffer;Ljava/lang/ClassLoader;)V");
        if (ctor != NULL) {
            loader = (*env)->NewObject(env, loader_cls, ctor, bb, parent_cl);
        }
    }
    (*env)->DeleteLocalRef(env, bb);
    if (parent_cl != NULL) (*env)->DeleteLocalRef(env, parent_cl);
    if (loader == NULL || (*env)->ExceptionCheck(env)) {
        (*env)->ExceptionClear(env);
        if (loader_cls != NULL) (*env)->DeleteLocalRef(env, loader_cls);
        if (loader != NULL) (*env)->DeleteLocalRef(env, loader);
        return false;
    }

    jmethodID load_class = (*env)->GetMethodID(
        env, loader_cls, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;");
    (*env)->DeleteLocalRef(env, loader_cls);
    jstring cls_name = (*env)->NewStringUTF(env, "ProbeAgent");
    jclass loaded = NULL;
    if (load_class != NULL && cls_name != NULL) {
        loaded = (jclass)(*env)->CallObjectMethod(env, loader, load_class, cls_name);
    }
    if (cls_name != NULL) (*env)->DeleteLocalRef(env, cls_name);
    (*env)->DeleteLocalRef(env, loader);

    if (loaded == NULL || (*env)->ExceptionCheck(env)) {
        (*env)->ExceptionClear(env);
        if (loaded != NULL) (*env)->DeleteLocalRef(env, loaded);
        return false;
    }

    jmethodID snap = (*env)->GetStaticMethodID(env, loaded, "snapshot", "()[B");
    if (snap == NULL || (*env)->ExceptionCheck(env)) {
        (*env)->ExceptionClear(env);
        (*env)->DeleteLocalRef(env, loaded);
        return false;
    }

    g_probe_class = (jclass)(*env)->NewGlobalRef(env, loaded);
    (*env)->DeleteLocalRef(env, loaded);
    if (g_probe_class == NULL) {
        (*env)->ExceptionClear(env);
        return false;
    }
    g_snapshot_method = snap;
    return true;
}

static bool write_all(int fd, const uint8_t *buf, size_t len) {
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, buf + sent, len - sent, MSG_NOSIGNAL);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (n == 0) {
            return false;
        }
        sent += (size_t)n;
    }
    return true;
}

static ssize_t read_line(int fd, char *buf, size_t cap) {
    size_t n = 0;
    while (n + 1 < cap) {
        char ch = 0;
        ssize_t r = recv(fd, &ch, 1, 0);
        if (r < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (r == 0) {
            break;
        }
        buf[n++] = ch;
        if (ch == '\n') {
            break;
        }
    }
    buf[n] = '\0';
    return (ssize_t)n;
}

static void handle_snap(int client, JNIEnv **env_slot) {
    if (*env_slot == NULL) {
        if ((*g_vm)->AttachCurrentThreadAsDaemon(g_vm, env_slot, NULL) != JNI_OK) {
            return;
        }
    }
    JNIEnv *env = *env_slot;
    if (!ensure_probe_loaded(env)) {
        return;
    }
    jbyteArray out = (jbyteArray)(*env)->CallStaticObjectMethod(
        env, g_probe_class, g_snapshot_method);
    if ((*env)->ExceptionCheck(env)) {
        (*env)->ExceptionClear(env);
        if (out != NULL) (*env)->DeleteLocalRef(env, out);
        return;
    }
    if (out == NULL) {
        return;
    }
    jsize len = (*env)->GetArrayLength(env, out);
    if (len > 0) {
        jbyte *bytes = (*env)->GetByteArrayElements(env, out, NULL);
        if (bytes != NULL) {
            write_all(client, (const uint8_t *)bytes, (size_t)len);
            (*env)->ReleaseByteArrayElements(env, out, bytes, JNI_ABORT);
        }
    }
    (*env)->DeleteLocalRef(env, out);
}

static void *server_thread(void *arg) {
    (void)arg;
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        return NULL;
    }

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    addr.sun_path[0] = '\0';
    size_t name_len = strlen(g_socket_name);
    memcpy(addr.sun_path + 1, g_socket_name, name_len);
    socklen_t addr_len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + name_len);

    if (bind(fd, (struct sockaddr *)&addr, addr_len) != 0 || listen(fd, 4) != 0) {
        close(fd);
        return NULL;
    }

    JNIEnv *env = NULL;
    for (;;) {
        int client = accept(fd, NULL, NULL);
        if (client < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }

        struct ucred cred;
        socklen_t cred_len = sizeof(cred);
        if (getsockopt(client, SOL_SOCKET, SO_PEERCRED, &cred, &cred_len) != 0
                || (cred.uid != 2000 && cred.uid != 0)) {
            close(client);
            continue;
        }

        struct timeval rcv = { .tv_sec = 2, .tv_usec = 0 };
        struct timeval snd = { .tv_sec = 5, .tv_usec = 0 };
        setsockopt(client, SOL_SOCKET, SO_RCVTIMEO, &rcv, sizeof(rcv));
        setsockopt(client, SOL_SOCKET, SO_SNDTIMEO, &snd, sizeof(snd));

        char cmd[MAX_CMD_LEN];
        ssize_t n = read_line(client, cmd, sizeof(cmd));
        if (n > 0) {
            if (strcmp(cmd, "HELLO\n") == 0 || strcmp(cmd, "HELLO\r\n") == 0) {
                static const uint8_t ok[] = "OK\n";
                write_all(client, ok, sizeof(ok) - 1);
            } else if (strcmp(cmd, "SNAP\n") == 0 || strcmp(cmd, "SNAP\r\n") == 0) {
                handle_snap(client, &env);
            }
        }
        close(client);
    }
    close(fd);
    return NULL;
}

__attribute__((visibility("default")))
JNIEXPORT jint JNICALL Agent_OnAttach(JavaVM *vm, char *options, void *reserved) {
    (void)reserved;
    if (vm == NULL || options == NULL || options[0] == '\0') {
        return JNI_ERR;
    }
    size_t len = strlen(options);
    if (len > MAX_SOCK_NAME) {
        return JNI_ERR;
    }

    pthread_mutex_lock(&g_mu);
    if (g_server_started) {
        pthread_mutex_unlock(&g_mu);
        return JNI_OK;
    }

    g_vm = vm;
    memcpy(g_socket_name, options, len + 1);

    if ((*vm)->GetEnv(vm, (void **)&g_jvmti, JVMTI_VERSION_1_2) != JNI_OK || g_jvmti == NULL) {
        pthread_mutex_unlock(&g_mu);
        return JNI_ERR;
    }

    JNIEnv *env = NULL;
    if ((*vm)->GetEnv(vm, (void **)&env, JNI_VERSION_1_6) == JNI_OK && env != NULL) {
        check_loaded_compose(g_jvmti, env);
    }

    if (!atomic_load_explicit(&g_compose_flipped, memory_order_acquire)) {
        jvmtiEventCallbacks callbacks;
        memset(&callbacks, 0, sizeof(callbacks));
        callbacks.ClassPrepare = on_class_prepare;
        if ((*g_jvmti)->SetEventCallbacks(g_jvmti, &callbacks, (jint)sizeof(callbacks))
                == JVMTI_ERROR_NONE) {
            (*g_jvmti)->SetEventNotificationMode(
                g_jvmti, JVMTI_ENABLE, JVMTI_EVENT_CLASS_PREPARE, NULL);
        }
    }

    pthread_t tid;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    int rc = pthread_create(&tid, &attr, server_thread, NULL);
    pthread_attr_destroy(&attr);
    if (rc != 0) {
        pthread_mutex_unlock(&g_mu);
        return JNI_ERR;
    }

    g_server_started = 1;
    pthread_mutex_unlock(&g_mu);
    return JNI_OK;
}
