/* Host regression for kernel/autoinst_cfg.c (AUTOINST.CFG parser).
 *
 * The boot-stage text installer must be fail-closed: an unknown key, a bad
 * value or a missing required field has to stop before any disk is touched and
 * name the offending line. These cases pin the accepted grammar, defaults,
 * validation and the exact error surface. */
#include <stdio.h>
#include <string.h>

#include "../kernel/autoinst_cfg.h"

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

static int parse_str(const char *s, autoinst_cfg_t *cfg, char *err,
                     UINT32 err_cap) {
  return autoinst_parse(s, (UINT32)strlen(s), cfg, err, err_cap);
}

static int has(const char *hay, const char *needle) {
  return strstr(hay, needle) != NULL;
}

static void test_valid_full(void) {
  const char *s = "# Novus server kickstart\r\n"
                  "disk = nvme0 \r\n"
                  "lang=en\r\n"
                  "timezone=UTC+8\r\n"
                  "user=admin\r\n"
                  "password=Passw0rd!\r\n"
                  "terms=accept\r\n"
                  "network=static\r\n"
                  "ip=192.168.1.10\r\n"
                  "netmask=255.255.255.0\r\n"
                  "gateway=192.168.1.1\r\n"
                  "action=poweroff\r\n";
  autoinst_cfg_t cfg;
  char err[AUTOINST_ERR_MAX];

  CHECK(parse_str(s, &cfg, err, sizeof(err)) == 0);
  CHECK(strcmp(cfg.disk, "nvme0") == 0);
  CHECK(cfg.lang_set == 1u && strcmp(cfg.lang, "en") == 0);
  CHECK(cfg.tz_set == 1u && cfg.tz_hours == 8);
  CHECK(cfg.user_set == 1u && strcmp(cfg.username, "admin") == 0);
  CHECK(cfg.pass_set == 1u && strcmp(cfg.password, "Passw0rd!") == 0);
  CHECK(cfg.terms_accepted == 1u);
  CHECK(cfg.net_mode == NVUS_NET_MODE_STATIC);
  CHECK(cfg.net_ip == (192u | (168u << 8) | (1u << 16) | (10u << 24)));
  CHECK(cfg.net_mask == (255u | (255u << 8) | (255u << 16) | (0u << 24)));
  CHECK(cfg.net_gw == (192u | (168u << 8) | (1u << 16) | (1u << 24)));
  CHECK(strcmp(cfg.action, "poweroff") == 0);
}

static void test_defaults_and_minimal(void) {
  autoinst_cfg_t cfg;
  char err[AUTOINST_ERR_MAX];
  const char *s = "; comment line\n"
                  "\n"
                  "user=alice\n"
                  "password=secret\n"
                  "terms=accept\n";

  CHECK(parse_str(s, &cfg, err, sizeof(err)) == 0);
  CHECK(strcmp(cfg.disk, "auto") == 0);
  CHECK(strcmp(cfg.action, "reboot") == 0);
  CHECK(cfg.net_mode == NVUS_NET_MODE_DHCP);
  CHECK(cfg.lang_set == 0u && cfg.tz_set == 0u);
  CHECK(cfg.net_ip_set == 0u && cfg.net_mask_set == 0u && cfg.net_gw_set == 0u);
  CHECK(strcmp(cfg.username, "alice") == 0);
}

static void test_timezone_and_lang(void) {
  autoinst_cfg_t cfg;
  char err[AUTOINST_ERR_MAX];
  const char *base = "user=u\npassword=pass\nterms=accept\n";

  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%stimezone=-5\nlang=zh\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) == 0);
    CHECK(cfg.tz_hours == -5 && strcmp(cfg.lang, "zh") == 0);
  }
  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%stimezone=14\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) == 0 && cfg.tz_hours == 14);
  }
  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%stimezone=-14\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) == 0 && cfg.tz_hours == -14);
  }
  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%stimezone=+0\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) == 0 && cfg.tz_hours == 0);
  }
  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%stimezone=15\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "timezone"));
  }
  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%stimezone=-15\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "timezone"));
  }
  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%stimezone=8x\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "timezone"));
  }
  {
    char buf[256];
    snprintf(buf, sizeof(buf), "%slang=fr\n", base);
    CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "line 4"));
    CHECK(has(err, "invalid language"));
  }
}

static void test_syntax_errors(void) {
  autoinst_cfg_t cfg;
  char err[AUTOINST_ERR_MAX];

  CHECK(parse_str("", &cfg, err, sizeof(err)) != 0 && has(err, "empty"));
  CHECK(autoinst_parse(NULL, 10, &cfg, err, sizeof(err)) != 0);
  {
    static char big[4097];
    memset(big, '#', sizeof(big));
    CHECK(autoinst_parse(big, sizeof(big), &cfg, err, sizeof(err)) != 0 &&
          has(err, "too large"));
  }
  CHECK(parse_str("user\npassword=pass\nterms=accept\n", &cfg, err,
                  sizeof(err)) != 0 && has(err, "line 1") &&
        has(err, "missing '='"));
  CHECK(parse_str("=value\n", &cfg, err, sizeof(err)) != 0 &&
        has(err, "missing key name"));
  CHECK(parse_str("user=\n", &cfg, err, sizeof(err)) != 0 &&
        has(err, "empty value"));
  CHECK(parse_str("# c\nfoo=bar\n", &cfg, err, sizeof(err)) != 0 &&
        has(err, "line 2") && has(err, "unknown key 'foo'"));
  CHECK(parse_str("user=a\nuser=b\n", &cfg, err, sizeof(err)) != 0 &&
        has(err, "line 2") && has(err, "duplicate key 'user'"));
}

static void test_disk_and_account_validation(void) {
  autoinst_cfg_t cfg;
  char err[AUTOINST_ERR_MAX];
  const char *base = "user=u\npassword=pass\nterms=accept\n";
  char buf[256];

  snprintf(buf, sizeof(buf), "%sdisk=NVME0\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "disk"));
  snprintf(buf, sizeof(buf), "%sdisk=a/b\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "disk"));
  snprintf(buf, sizeof(buf), "%sdisk=abcdefghijklmnopq\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "disk"));
  snprintf(buf, sizeof(buf), "%sdisk=auto\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) == 0);

  CHECK(parse_str("password=pass\nterms=accept\nuser=u\n", &cfg, err,
                  sizeof(err)) == 0);
  CHECK(parse_str("user=u\nterms=accept\n", &cfg, err, sizeof(err)) != 0 &&
        has(err, "password"));
  CHECK(parse_str("password=pass\nterms=accept\n", &cfg, err, sizeof(err)) != 0 &&
        has(err, "user"));
  CHECK(parse_str("user=u\npassword=pass\n", &cfg, err, sizeof(err)) != 0 &&
        has(err, "terms=accept"));
  CHECK(parse_str("user=u\npassword=pass\nterms=yes\n", &cfg, err,
                  sizeof(err)) != 0 && has(err, "terms"));
  CHECK(parse_str("user=a/b\npassword=pass\nterms=accept\n", &cfg, err,
                  sizeof(err)) != 0 && has(err, "user"));
  CHECK(parse_str("user=u\npassword=abc\nterms=accept\n", &cfg, err,
                  sizeof(err)) != 0 && has(err, "password"));
  CHECK(parse_str("user=u\npassword=abcd\nterms=accept\n", &cfg, err,
                  sizeof(err)) == 0);
  {
    char longuser[220];
    char longpass[220];
    size_t i;
    snprintf(longuser, sizeof(longuser), "user=");
    for (i = 0; i < 31; i++) strcat(longuser, "a");
    strcat(longuser, "\npassword=pass\nterms=accept\n");
    CHECK(parse_str(longuser, &cfg, err, sizeof(err)) == 0);
    snprintf(longuser, sizeof(longuser), "user=");
    for (i = 0; i < 32; i++) strcat(longuser, "a");
    strcat(longuser, "\npassword=pass\nterms=accept\n");
    CHECK(parse_str(longuser, &cfg, err, sizeof(err)) != 0 && has(err, "user"));

    snprintf(longpass, sizeof(longpass), "user=u\npassword=");
    for (i = 0; i < 63; i++) strcat(longpass, "p");
    strcat(longpass, "\nterms=accept\n");
    CHECK(parse_str(longpass, &cfg, err, sizeof(err)) == 0);
    snprintf(longpass, sizeof(longpass), "user=u\npassword=");
    for (i = 0; i < 64; i++) strcat(longpass, "p");
    strcat(longpass, "\nterms=accept\n");
    CHECK(parse_str(longpass, &cfg, err, sizeof(err)) != 0 &&
          has(err, "password"));
  }
}

static void test_network_validation(void) {
  autoinst_cfg_t cfg;
  char err[AUTOINST_ERR_MAX];
  const char *base = "user=u\npassword=pass\nterms=accept\n";
  char buf[512];
  UINT32 v = 0;

  CHECK(autoinst_parse_ipv4("0.0.0.0", &v) == 1 && v == 0u);
  CHECK(autoinst_parse_ipv4("192.168.1.1", &v) == 1);
  CHECK(autoinst_parse_ipv4("255.255.255.255", &v) == 1 && v == 0xFFFFFFFFu);
  CHECK(autoinst_parse_ipv4("1.2.3", &v) == 0);
  CHECK(autoinst_parse_ipv4("1.2.3.4.5", &v) == 0);
  CHECK(autoinst_parse_ipv4("01.2.3.4", &v) == 0);
  CHECK(autoinst_parse_ipv4("1.2.3.256", &v) == 0);
  CHECK(autoinst_parse_ipv4("a.b.c.d", &v) == 0);
  CHECK(autoinst_parse_ipv4("", &v) == 0);

  snprintf(buf, sizeof(buf),
           "%snetwork=dhcp\nip=10.0.0.2\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "network=static"));

  snprintf(buf, sizeof(buf),
           "%snetwork=static\nip=10.0.0.2\nnetmask=255.255.255.0\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "gateway"));

  snprintf(buf, sizeof(buf),
           "%snetwork=static\nnetmask=255.255.255.0\ngateway=10.0.0.1\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "ip"));

  snprintf(buf, sizeof(buf),
           "%snetwork=static\nip=10.0.0.2\ngateway=10.0.0.1\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "netmask"));

  snprintf(buf, sizeof(buf),
           "%snetwork=static\nip=10.0.0.2\nnetmask=255.0.255.0\ngateway=10.0.0.1\n",
           base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "contiguous"));

  snprintf(buf, sizeof(buf),
           "%snetwork=static\nip=10.0.0.2\nnetmask=255.255.255.0\ngateway=10.0.1.1\n",
           base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "same subnet"));

  snprintf(buf, sizeof(buf),
           "%snetwork=static\nip=0.0.0.0\nnetmask=255.255.255.0\ngateway=10.0.0.1\n",
           base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "0.0.0.0"));

  snprintf(buf, sizeof(buf),
           "%snetwork=static\nip=10.0.0.2\nnetmask=255.255.255.0\ngateway=10.0.0.1\naction=none\n",
           base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) == 0);
  CHECK(cfg.net_mode == NVUS_NET_MODE_STATIC && strcmp(cfg.action, "none") == 0);

  snprintf(buf, sizeof(buf), "%saction=halt\n", base);
  CHECK(parse_str(buf, &cfg, err, sizeof(err)) != 0 && has(err, "action"));
}

int main(void) {
  test_valid_full();
  test_defaults_and_minimal();
  test_timezone_and_lang();
  test_syntax_errors();
  test_disk_and_account_validation();
  test_network_validation();
  printf("autoinst-selftest: %d checks, %d failures\n", checks, fails);
  return fails == 0 ? 0 : 1;
}
