#include "test_framework.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#ifdef _WIN32
#include <windows.h>
#else
#include <unistd.h>
#include <sys/time.h>
#endif

/* Global test statistics */
TestStats g_test_stats = {0, 0, 0};

void test_sleep_ms(int milliseconds) {
#ifdef _WIN32
    Sleep(milliseconds);
#else
    usleep(milliseconds * 1000);
#endif
}

uint64_t test_timestamp_ms(void) {
#ifdef _WIN32
    return GetTickCount64();
#else
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return (uint64_t)tv.tv_sec * 1000 + (uint64_t)tv.tv_usec / 1000;
#endif
}

/* Relay configuration (see test_framework.h) */
static char g_relay_url[2048];
static char g_relay_display[512];
static int g_relay_loaded = 0;

static void load_relay(void) {
    if (g_relay_loaded) {
        return;
    }
    g_relay_loaded = 1;
    const char* base = getenv("MOQ_FFI_TEST_RELAY_URL");
    const char* token = getenv("MOQ_FFI_TEST_RELAY_TOKEN");
    if (base && base[0]) {
        size_t len = strlen(base);
        while (len > 0 && base[len - 1] == '/') {
            len--;
        }
        if (token && token[0]) {
            snprintf(g_relay_url, sizeof g_relay_url, "%.*s/%s", (int)len, base, token);
        } else {
            snprintf(g_relay_url, sizeof g_relay_url, "%.*s", (int)len, base);
        }
    }
    /* scheme://authority of the address, without any path */
    const char* address = (base && base[0]) ? base : TEST_RELAY_DEFAULT_URL;
    const char* authority = strstr(address, "://");
    authority = authority ? authority + 3 : address;
    size_t end = strcspn(authority, "/?#");
    snprintf(g_relay_display, sizeof g_relay_display, "%.*s%.*s",
             (int)(authority - address), address, (int)end, authority);
}

const char* test_relay_url(void) {
    load_relay();
    return g_relay_url[0] ? g_relay_url : NULL;
}

const char* test_relay_display(void) {
    load_relay();
    return g_relay_display;
}

bool test_relay_configured(const char* test_name) {
    if (test_relay_url()) {
        return true;
    }
    printf("%s: skipped: MOQ_FFI_TEST_RELAY_URL not set\n", test_name);
    return false;
}
