// LD_PRELOAD shim of test-tunnel-reconnect.mjs: what one daemon sees of the network
// and of time. It also keeps the daemon off the real network: only loopback and the
// addresses in LINK_ALLOW (those of this machine) are reachable.
//   *.test and LINK_LIST_HOST (mistlib's default relay list) resolve to WAN (127.0.0.77),
//   port 443 there becomes LINK_LIST_PORT; no other name resolves.
// LINK_STATE is a file of two int64: the link (0 up, 1 cut: datagrams are lost,
// 2 down: also no name resolution and no route) and the nanoseconds for which
// CLOCK_MONOTONIC stood still, as it does while a machine sleeps.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <netdb.h>
#include <netinet/in.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define REAL(name) static __typeof__(name) *real; if (!real) real = (__typeof__(name) *)dlsym(RTLD_NEXT, #name)
#define WAN "127.0.0.77"

static volatile int64_t up[2];
static volatile int64_t *state = up;

__attribute__((constructor)) static void init(void) {
  const char *file = getenv("LINK_STATE");
  int fd = file ? open(file, O_RDONLY | O_CLOEXEC) : -1;
  if (fd < 0) return;
  void *map = mmap(NULL, sizeof up, PROT_READ, MAP_SHARED, fd, 0);
  if (map != MAP_FAILED) state = map;
  close(fd);
}

static int is_wan(const struct sockaddr *to) {
  return to->sa_family == AF_INET && ((const struct sockaddr_in *)to)->sin_addr.s_addr == inet_addr(WAN);
}

static int allowed(const struct sockaddr *to) {
  char text[INET6_ADDRSTRLEN + 2] = ",";
  if (to->sa_family == AF_INET) {
    const struct in_addr *ip = &((const struct sockaddr_in *)to)->sin_addr;
    if ((ntohl(ip->s_addr) >> 24) == 127) return 1;
    inet_ntop(AF_INET, ip, text + 1, INET6_ADDRSTRLEN);
  } else if (to->sa_family == AF_INET6) {
    const struct in6_addr *ip = &((const struct sockaddr_in6 *)to)->sin6_addr;
    if (IN6_IS_ADDR_LOOPBACK(ip)) return 1;
    if (IN6_IS_ADDR_V4MAPPED(ip)) inet_ntop(AF_INET, &ip->s6_addr[12], text + 1, INET6_ADDRSTRLEN);
    else inet_ntop(AF_INET6, ip, text + 1, INET6_ADDRSTRLEN);
  } else return 1;
  strcat(text, ",");
  const char *list = getenv("LINK_ALLOW"); // ",a,b,"
  return list && strstr(list, text);
}

int getaddrinfo(const char *node, const char *service, const struct addrinfo *hints, struct addrinfo **res) {
  REAL(getaddrinfo);
  struct in6_addr ip;
  if (!node || !strcmp(node, "localhost") || inet_pton(AF_INET, node, &ip) == 1 || inet_pton(AF_INET6, node, &ip) == 1)
    return real(node, service, hints, res);
  size_t n = strlen(node);
  const char *list = getenv("LINK_LIST_HOST");
  if ((!list || strcmp(node, list)) && (n < 5 || strcmp(node + n - 5, ".test"))) return EAI_NONAME;
  return state[0] == 2 ? EAI_AGAIN : real(WAN, service, hints, res);
}

int connect(int fd, const struct sockaddr *to, socklen_t len) {
  REAL(connect);
  if (!allowed(to) || (is_wan(to) && state[0] == 2)) { errno = ENETUNREACH; return -1; }
  if (is_wan(to) && ((const struct sockaddr_in *)to)->sin_port == htons(443) && getenv("LINK_LIST_PORT")) {
    struct sockaddr_in list = *(const struct sockaddr_in *)to;
    list.sin_port = htons(atoi(getenv("LINK_LIST_PORT")));
    return real(fd, (struct sockaddr *)&list, sizeof list);
  }
  return real(fd, to, len);
}

static int lost(int fd, const struct sockaddr *to) {
  int type = 0;
  socklen_t len = sizeof type;
  if (!state[0] && (!to || allowed(to))) return 0;
  return !getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &len) && type == SOCK_DGRAM;
}
static size_t size_of(const struct msghdr *m) {
  size_t n = 0;
  for (size_t i = 0; i < m->msg_iovlen; i++) n += m->msg_iov[i].iov_len;
  return n;
}
ssize_t sendto(int fd, const void *buf, size_t n, int flags, const struct sockaddr *to, socklen_t len) {
  REAL(sendto);
  return lost(fd, to) ? (ssize_t)n : real(fd, buf, n, flags, to, len);
}
ssize_t send(int fd, const void *buf, size_t n, int flags) {
  REAL(send);
  return state[0] && lost(fd, NULL) ? (ssize_t)n : real(fd, buf, n, flags);
}
ssize_t sendmsg(int fd, const struct msghdr *m, int flags) {
  REAL(sendmsg);
  return lost(fd, m->msg_name) ? (ssize_t)size_of(m) : real(fd, m, flags);
}
int sendmmsg(int fd, struct mmsghdr *v, unsigned int n, int flags) {
  REAL(sendmmsg);
  if (!n || !lost(fd, v[0].msg_hdr.msg_name)) return real(fd, v, n, flags);
  for (unsigned int i = 0; i < n; i++) v[i].msg_len = size_of(&v[i].msg_hdr);
  return n;
}

static void shift(struct timespec *t, int64_t ns) {
  int64_t at = t->tv_sec * 1000000000LL + t->tv_nsec + ns;
  t->tv_sec = at / 1000000000LL;
  t->tv_nsec = at % 1000000000LL;
}
int clock_gettime(clockid_t clock, struct timespec *t) {
  REAL(clock_gettime);
  int r = real(clock, t);
  if (!r && state[1] && (clock == CLOCK_MONOTONIC || clock == CLOCK_MONOTONIC_RAW || clock == CLOCK_MONOTONIC_COARSE))
    shift(t, -state[1]);
  return r;
}
// Rust's std waits for absolute monotonic times through syscall(SYS_futex).
long syscall(long number, ...) {
  REAL(syscall);
  long a[6];
  va_list args;
  va_start(args, number);
  for (int i = 0; i < 6; i++) a[i] = va_arg(args, long);
  va_end(args);
  struct timespec until;
  if (number == SYS_futex && state[1] && a[3] && (a[1] & FUTEX_CMD_MASK) == FUTEX_WAIT_BITSET && !(a[1] & FUTEX_CLOCK_REALTIME)) {
    until = *(struct timespec *)a[3];
    shift(&until, state[1]);
    a[3] = (long)&until;
  }
  return real(number, a[0], a[1], a[2], a[3], a[4], a[5]);
}
