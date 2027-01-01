/* Host regression for server-edition power permissions.
 *
 * The service layer checks UID_CAP_POWER for SYS_POWEROFF / SYS_REBOOT and the
 * trap layer additionally calls session_power_allowed(). Server builds boot
 * straight into nsh without a login screen, so both gates have to admit nsh
 * there while the desktop build keeps its existing restrictions. This builds
 * the real kernel/uid.c and pins both the capability table and the pure
 * session policy function; the script runs it twice (server=1 and server=0).
 */
#include <stdio.h>
#include <string.h>

#ifndef EXPECT_SERVER_MODE
#define EXPECT_SERVER_MODE 1
#endif

#define IRQ_SAVE() 0u
#define IRQ_RESTORE(flags) do { (void)(flags); } while (0)

#include "../kernel/uid.h"
#include "../kernel/session.h"
#include "../kernel/uid.c"

void kputs(const char *s) { (void)s; }
void kputs_dec(UINT64 v) { (void)v; }
void kputs_hex(UINT64 v) { (void)v; }
task_t *sched_current(void) { return 0; }

static int checks;
static int fails;

#define CHECK(c)                                                               \
  do {                                                                         \
    checks++;                                                                  \
    if (!(c)) {                                                                \
      fails++;                                                                 \
      printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #c);                     \
    }                                                                          \
  } while (0)

int main(void) {
  UINT32 caps;
  UINT32 base = UID_CAP_FS | UID_CAP_MEM;

  CHECK(UID_CAP_POWER == (1u << 3));

  caps = uid_caps_for("nsh");
  CHECK((caps & base) == base);
  CHECK((caps & UID_CAP_GPU) != 0u);
  CHECK((caps & UID_CAP_DIAG) != 0u);
  CHECK((caps & UID_CAP_TIME) != 0u);
#if EXPECT_SERVER_MODE
  CHECK((caps & UID_CAP_POWER) != 0u);
  CHECK((caps & UID_CAP_UPDATE) != 0u);
  CHECK((caps & UID_CAP_NET) != 0u);
#else
  CHECK((caps & UID_CAP_POWER) == 0u);
  CHECK((caps & UID_CAP_UPDATE) == 0u);
  CHECK((caps & UID_CAP_NET) == 0u);
#endif

  CHECK((uid_caps_for("setup") & UID_CAP_POWER) != 0u);
  CHECK((uid_caps_for("dwm") & UID_CAP_POWER) != 0u);
  CHECK((uid_caps_for("session") & UID_CAP_POWER) != 0u);
  CHECK((uid_caps_for("oobe") & UID_CAP_POWER) == 0u);
  CHECK((uid_caps_for("settings") & UID_CAP_POWER) == 0u);
  CHECK((uid_caps_for("settings") & UID_CAP_UPDATE) != 0u);
  CHECK((uid_caps_for("browser") & UID_CAP_NET) != 0u);
  CHECK((uid_caps_for("browser") & UID_CAP_POWER) == 0u);
  CHECK((uid_caps_for("novusd") & (UID_CAP_UPDATE | UID_CAP_NET)) ==
        (UID_CAP_UPDATE | UID_CAP_NET));
  CHECK((uid_caps_for("novusd") & UID_CAP_POWER) == 0u);
  CHECK(uid_caps_for(NULL) == base);

  /* Pure policy: logged-in, session manager, server shell. */
  CHECK(session_power_policy(1, 0, 0) == 1);
  CHECK(session_power_policy(0, 1, 0) == 1);
  CHECK(session_power_policy(0, 0, 1) == 1);
  CHECK(session_power_policy(0, 0, 0) == 0);
  CHECK(session_power_policy(1, 1, 1) == 1);

  uid_init();
  {
    uid_t u = uid_alloc("nsh", caps, UID_MEM_PAGES_MIN);
    CHECK(u != UID_KERNEL);
    CHECK(uid_has(u, UID_CAP_POWER) == (((caps & UID_CAP_POWER) != 0u) ? 1 : 0));
    CHECK(uid_has(u, UID_CAP_FS) == 1);
    uid_release(u);
    CHECK(uid_count() == 0u);
  }

  printf("server-power-selftest(server=%d): %d checks, %d failures\n",
         EXPECT_SERVER_MODE, checks, fails);
  return fails == 0 ? 0 : 1;
}
