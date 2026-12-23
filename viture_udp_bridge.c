#include <arpa/inet.h>
#include <math.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
#include "viture.h"

static volatile sig_atomic_t running = 1;
static int udp_fd = -1;
static struct sockaddr_in udp_addr;
static bool have_zero = false;
static bool have_sent = false;
static float zero_yaw = 0.0f, zero_pitch = 0.0f;
static float last_sent_yaw = 0.0f, last_sent_pitch = 0.0f, last_sent_roll = 0.0f;
static uint64_t cb_count = 0;

static float read_f32_be(const uint8_t *p) {
    uint8_t b[4] = { p[3], p[2], p[1], p[0] };
    float out = 0.0f;
    memcpy(&out, b, sizeof(out));
    return out;
}

static float wrap_deg(float deg) {
    return remainderf(deg, 360.0f);
}

static void on_sig(int sig) {
    (void)sig;
    running = 0;
}

static void on_imu(uint8_t *data, uint16_t len, uint32_t ts) {
    (void)ts;
    if (!running || udp_fd < 0 || data == NULL || len < 12) return;

    float roll  = read_f32_be(data + 0);
    float pitch = read_f32_be(data + 4);
    float yaw   = read_f32_be(data + 8);
    if (!isfinite(roll) || !isfinite(pitch) || !isfinite(yaw)) return;
    if (fabsf(roll) > 10000.0f || fabsf(pitch) > 10000.0f || fabsf(yaw) > 10000.0f) return;

    if (!have_zero) {
        zero_yaw = yaw;
        zero_pitch = pitch;
        have_zero = true;
    }

    float dy = wrap_deg(yaw - zero_yaw);
    float dp = wrap_deg(pitch - zero_pitch);

    if (cb_count == 0) {
        fprintf(stderr, "first IMU frame: yaw=%.2f pitch=%.2f roll=%.2f len=%u\n", yaw, pitch, roll, len);
    }
    cb_count++;

    if (have_sent &&
        fabsf(dy - last_sent_yaw) < 0.05f &&
        fabsf(dp - last_sent_pitch) < 0.05f &&
        fabsf(roll - last_sent_roll) < 0.05f &&
        (cb_count % 4) != 0) {
        return;
    }
    have_sent = true;
    last_sent_yaw = dy;
    last_sent_pitch = dp;
    last_sent_roll = roll;

    char msg[128];
    int n = snprintf(msg, sizeof(msg), "%.3f,%.3f,%.3f\n", dy, dp, roll);
    if (n > 0 && (size_t)n < sizeof(msg)) {
        sendto(udp_fd, msg, (size_t)n, 0, (struct sockaddr *)&udp_addr, sizeof(udp_addr));
    }
}

static void on_mcu(uint16_t msgid, uint8_t *data, uint16_t len, uint32_t ts) {
    (void)msgid; (void)data; (void)len; (void)ts;
}

int main(void) {
    setvbuf(stderr, NULL, _IONBF, 0);
    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);

    udp_fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (udp_fd < 0) {
        perror("socket");
        return 1;
    }
    memset(&udp_addr, 0, sizeof(udp_addr));
    udp_addr.sin_family = AF_INET;
    udp_addr.sin_port = htons(4242);
    inet_pton(AF_INET, "127.0.0.1", &udp_addr.sin_addr);

    bool ok = init(on_imu, on_mcu);
    fprintf(stderr, "init() -> %d\n", ok ? 1 : 0);
    if (!ok) {
        close(udp_fd);
        return 1;
    }

    int imu_rc = set_imu(true);
    if (imu_rc != ERR_SUCCESS) {
        fprintf(stderr, "set_imu(true) failed: %d\n", imu_rc);
        deinit();
        close(udp_fd);
        return 1;
    }

    while (running) {
        sleep(1);
    }

    set_imu(false);
    deinit();
    close(udp_fd);
    return 0;
}
