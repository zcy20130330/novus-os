/**
 * Novus OS - unattended installation answer file parser.
 * See autoinst_cfg.h for the file contract.
 */
#include "autoinst_cfg.h"

static int ai_len(const char *s, UINT32 max) {
  UINT32 n = 0;

  if (s == 0) {
    return 0;
  }
  while (n < max && s[n] != '\0') {
    n++;
  }
  return (int)n;
}

static int ai_eq(const char *a, UINT32 alen, const char *b, UINT32 blen) {
  UINT32 i;

  if (alen != blen) {
    return 0;
  }
  for (i = 0; i < alen; i++) {
    if (a[i] != b[i]) {
      return 0;
    }
  }
  return 1;
}

static void ai_copy(char *dst, UINT32 cap, const char *src, UINT32 len) {
  UINT32 i;

  if (cap == 0u) {
    return;
  }
  for (i = 0; i + 1u < cap && i < len; i++) {
    dst[i] = src[i];
  }
  dst[i] = '\0';
}

/* ---- error string builder --------------------------------------------- */

typedef struct {
  char  *buf;
  UINT32 cap;
  UINT32 pos;
} ai_err_t;

static void err_reset(ai_err_t *e, char *buf, UINT32 cap) {
  e->buf = buf;
  e->cap = cap;
  e->pos = 0;
  if (buf != 0 && cap != 0u) {
    buf[0] = '\0';
  }
}

static void err_putn(ai_err_t *e, const char *s, UINT32 n) {
  UINT32 i;

  if (e->buf == 0 || e->cap == 0u) {
    return;
  }
  for (i = 0; i < n && e->pos + 1u < e->cap; i++) {
    e->buf[e->pos++] = s[i];
  }
  e->buf[e->pos] = '\0';
}

static void err_puts(ai_err_t *e, const char *s) {
  err_putn(e, s, (UINT32)ai_len(s, 4096u));
}

static void err_dec(ai_err_t *e, UINT32 v) {
  char tmp[12];
  UINT32 n = 0;

  if (v == 0u) {
    err_putn(e, "0", 1u);
    return;
  }
  while (v != 0u && n < sizeof(tmp)) {
    tmp[n++] = (char)('0' + (v % 10u));
    v /= 10u;
  }
  while (n != 0u) {
    err_putn(e, &tmp[--n], 1u);
  }
}

static int err_line(ai_err_t *e, UINT32 line, const char *msg,
                    const char *key, UINT32 klen) {
  err_reset(e, e->buf, e->cap);
  err_puts(e, "line ");
  err_dec(e, line);
  err_puts(e, ": ");
  err_puts(e, msg);
  if (key != 0) {
    err_puts(e, " '");
    err_putn(e, key, klen);
    err_puts(e, "'");
  }
  return -1;
}

static int err_plain(ai_err_t *e, const char *msg, const char *key) {
  err_reset(e, e->buf, e->cap);
  err_puts(e, msg);
  if (key != 0) {
    err_puts(e, " '");
    err_puts(e, key);
    err_puts(e, "'");
  }
  return -1;
}

/* ---- value parsers ---------------------------------------------------- */

static int ai_is_space(char c) { return c == ' ' || c == '\t'; }

static int ai_prefix_ci(const char *s, UINT32 len, const char *prefix) {
  UINT32 i = 0;

  while (prefix[i] != '\0') {
    char a;
    char b;
    if (i >= len) {
      return 0;
    }
    a = s[i];
    b = prefix[i];
    if (a >= 'A' && a <= 'Z') {
      a = (char)(a - 'A' + 'a');
    }
    if (a != b) {
      return 0;
    }
    i++;
  }
  return 1;
}

static int ai_valid_disk(const char *s, UINT32 len) {
  UINT32 i;

  if (len == 0u || len >= AUTOINST_DISK_MAX) {
    return 0;
  }
  if (ai_eq(s, len, "auto", 4u)) {
    return 1;
  }
  for (i = 0; i < len; i++) {
    char c = s[i];
    if (!((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9'))) {
      return 0;
    }
  }
  return 1;
}

static int ai_parse_tz(const char *s, UINT32 len, INT32 *out) {
  UINT32 i = 0u;
  INT32 sign = 1;
  INT32 val = 0;
  UINT32 digits = 0u;

  if (len >= 3u && ai_prefix_ci(s, len, "utc")) {
    i = 3u;
  } else if (len >= 3u && ai_prefix_ci(s, len, "gmt")) {
    i = 3u;
  }
  if (i < len && (s[i] == '+' || s[i] == '-')) {
    if (s[i] == '-') {
      sign = -1;
    }
    i++;
  }
  while (i < len && s[i] >= '0' && s[i] <= '9') {
    if (digits >= 2u) {
      return 0;
    }
    val = val * 10 + (INT32)(s[i] - '0');
    digits++;
    i++;
  }
  if (i != len || digits == 0u || val > 14) {
    return 0;
  }
  *out = sign * val;
  return 1;
}

static int ai_valid_user(const char *s, UINT32 len) {
  UINT32 i;

  if (len == 0u || len >= AUTOINST_USER_MAX) {
    return 0;
  }
  for (i = 0; i < len; i++) {
    UINT8 c = (UINT8)s[i];
    if (c < 0x20u || c == 0x7Fu || c == '/') {
      return 0;
    }
  }
  return 1;
}

static int ai_valid_pass(const char *s, UINT32 len) {
  UINT32 i;

  if (len < 4u || len >= AUTOINST_PASS_MAX) {
    return 0;
  }
  for (i = 0; i < len; i++) {
    UINT8 c = (UINT8)s[i];
    if (c < 0x20u || c == 0x7Fu) {
      return 0;
    }
  }
  return 1;
}

int autoinst_parse_ipv4(const char *s, UINT32 *out) {
  UINT32 i = 0u;
  UINT32 part = 0u;
  UINT32 val = 0u;
  UINT32 digits = 0u;
  UINT32 total = 0u;
  UINT32 octets[4];

  if (s == 0 || out == 0) {
    return 0;
  }
  for (;;) {
    digits = 0u;
    val = 0u;
    while (s[i] >= '0' && s[i] <= '9') {
      if (digits >= 3u) {
        return 0;
      }
      if (digits == 1u && val == 0u) {
        return 0; /* no leading zero, canonical decimal only */
      }
      val = val * 10u + (UINT32)(s[i] - '0');
      digits++;
      i++;
    }
    if (digits == 0u || val > 255u || part >= 4u) {
      return 0;
    }
    octets[part++] = val;
    if (part == 4u) {
      if (s[i] != '\0') {
        return 0;
      }
      break;
    }
    if (s[i] != '.') {
      return 0;
    }
    i++;
  }
  total = octets[0] | (octets[1] << 8) | (octets[2] << 16) |
          (octets[3] << 24);
  *out = total;
  return 1;
}

static int ai_key_bit(const char *k, UINT32 len) {
  static const struct {
    const char *name;
    UINT32      len;
    int         bit;
  } keys[] = {
      {"disk", 4, 0},      {"lang", 4, 1},      {"timezone", 8, 2},
      {"user", 4, 3},      {"password", 8, 4},  {"terms", 5, 5},
      {"network", 7, 6},   {"ip", 2, 7},        {"netmask", 7, 8},
      {"gateway", 7, 9},   {"action", 6, 10},
  };
  UINT32 i;

  for (i = 0; i < sizeof(keys) / sizeof(keys[0]); i++) {
    if (ai_eq(k, len, keys[i].name, keys[i].len)) {
      return keys[i].bit;
    }
  }
  return -1;
}

int autoinst_parse(const char *data, UINT32 len, autoinst_cfg_t *out,
                   char *err, UINT32 err_cap) {
  ai_err_t e;
  UINT32 seen = 0u;
  UINT32 pos = 0u;
  UINT32 line_no = 1u;
  UINT32 i;

  if (out == 0) {
    return -1;
  }
  /* Local zeroing without libc: the boot stage may call this before any
   * runtime helper is linked in. */
  {
    UINT8 *p = (UINT8 *)out;
    for (i = 0; i < sizeof(*out); i++) {
      p[i] = 0u;
    }
  }
  err_reset(&e, err, err_cap);
  ai_copy(out->disk, sizeof(out->disk), "auto", 4u);
  ai_copy(out->action, sizeof(out->action), "reboot", 6u);
  out->net_mode = NVUS_NET_MODE_DHCP;

  if (data == 0 || len == 0u) {
    return err_plain(&e, "answer file is empty", 0);
  }
  if (len > AUTOINST_CFG_MAX_BYTES) {
    return err_plain(&e, "answer file is too large (max 4096 bytes)", 0);
  }

  while (pos < len) {
    UINT32 start = pos;
    UINT32 end;
    UINT32 ks;
    UINT32 ke;
    UINT32 vs;
    UINT32 ve;
    UINT32 eq;
    int    bit;

    while (pos < len && data[pos] != '\n') {
      pos++;
    }
    end = pos;
    if (pos < len) {
      pos++; /* consume newline */
    }
    if (end > start && data[end - 1u] == '\r') {
      end--;
    }
    while (start < end && ai_is_space(data[start])) {
      start++;
    }
    while (end > start && ai_is_space(data[end - 1u])) {
      end--;
    }
    if (start == end || data[start] == '#' || data[start] == ';') {
      line_no++;
      continue;
    }

    eq = start;
    while (eq < end && data[eq] != '=') {
      eq++;
    }
    if (eq == end) {
      return err_line(&e, line_no, "missing '='", 0, 0u);
    }
    ks = start;
    ke = eq;
    while (ke > ks && ai_is_space(data[ke - 1u])) {
      ke--;
    }
    vs = eq + 1u;
    ve = end;
    while (vs < ve && ai_is_space(data[vs])) {
      vs++;
    }
    while (ve > vs && ai_is_space(data[ve - 1u])) {
      ve--;
    }
    if (ke == ks) {
      return err_line(&e, line_no, "missing key name before '='", 0, 0u);
    }
    if (ve == vs) {
      return err_line(&e, line_no, "empty value for", &data[ks], ke - ks);
    }

    bit = ai_key_bit(&data[ks], ke - ks);
    if (bit < 0) {
      return err_line(&e, line_no, "unknown key", &data[ks], ke - ks);
    }
    if ((seen & (1u << bit)) != 0u) {
      return err_line(&e, line_no, "duplicate key", &data[ks], ke - ks);
    }
    seen |= (1u << bit);

    switch (bit) {
    case 0: /* disk */
      if (!ai_valid_disk(&data[vs], ve - vs)) {
        return err_line(&e, line_no, "invalid disk name for", &data[ks], ke - ks);
      }
      ai_copy(out->disk, sizeof(out->disk), &data[vs], ve - vs);
      break;
    case 1: /* lang */
      if (ai_eq(&data[vs], ve - vs, "zh", 2u) ||
          ai_eq(&data[vs], ve - vs, "en", 2u)) {
        ai_copy(out->lang, sizeof(out->lang), &data[vs], ve - vs);
        out->lang_set = 1u;
      } else {
        return err_line(&e, line_no, "invalid language for", &data[ks], ke - ks);
      }
      break;
    case 2: /* timezone */
      if (!ai_parse_tz(&data[vs], ve - vs, &out->tz_hours)) {
        return err_line(&e, line_no, "invalid timezone for", &data[ks], ke - ks);
      }
      out->tz_set = 1u;
      break;
    case 3: /* user */
      if (!ai_valid_user(&data[vs], ve - vs)) {
        return err_line(&e, line_no, "invalid user name for", &data[ks], ke - ks);
      }
      ai_copy(out->username, sizeof(out->username), &data[vs], ve - vs);
      out->user_set = 1u;
      break;
    case 4: /* password */
      if (!ai_valid_pass(&data[vs], ve - vs)) {
        return err_line(&e, line_no, "invalid password for", &data[ks], ke - ks);
      }
      ai_copy(out->password, sizeof(out->password), &data[vs], ve - vs);
      out->pass_set = 1u;
      break;
    case 5: /* terms */
      if (!ai_eq(&data[vs], ve - vs, "accept", 6u)) {
        return err_line(&e, line_no, "terms must be 'accept' for", &data[ks], ke - ks);
      }
      out->terms_accepted = 1u;
      break;
    case 6: /* network */
      if (ai_eq(&data[vs], ve - vs, "dhcp", 4u)) {
        out->net_mode = NVUS_NET_MODE_DHCP;
      } else if (ai_eq(&data[vs], ve - vs, "static", 6u)) {
        out->net_mode = NVUS_NET_MODE_STATIC;
      } else {
        return err_line(&e, line_no, "network must be 'dhcp' or 'static' for",
                        &data[ks], ke - ks);
      }
      break;
    case 7: /* ip */
    case 8: /* netmask */
    case 9: /* gateway */ {
      char tmp[20];
      UINT32 v;
      if (ve - vs >= sizeof(tmp)) {
        return err_line(&e, line_no, "invalid IPv4 address for", &data[ks], ke - ks);
      }
      ai_copy(tmp, sizeof(tmp), &data[vs], ve - vs);
      if (!autoinst_parse_ipv4(tmp, &v)) {
        return err_line(&e, line_no, "invalid IPv4 address for", &data[ks], ke - ks);
      }
      if (bit == 7) {
        out->net_ip = v;
        out->net_ip_set = 1u;
      } else if (bit == 8) {
        out->net_mask = v;
        out->net_mask_set = 1u;
      } else {
        out->net_gw = v;
        out->net_gw_set = 1u;
      }
      break;
    }
    case 10: /* action */
      if (ai_eq(&data[vs], ve - vs, "reboot", 6u) ||
          ai_eq(&data[vs], ve - vs, "poweroff", 8u) ||
          ai_eq(&data[vs], ve - vs, "none", 4u)) {
        ai_copy(out->action, sizeof(out->action), &data[vs], ve - vs);
      } else {
        return err_line(&e, line_no, "action must be reboot, poweroff or none for",
                        &data[ks], ke - ks);
      }
      break;
    default:
      return err_line(&e, line_no, "unknown key", &data[ks], ke - ks);
    }
    line_no++;
  }

  if (out->terms_accepted == 0u) {
    return err_plain(&e, "missing required key", "terms=accept");
  }
  if (out->user_set == 0u) {
    return err_plain(&e, "missing required key", "user");
  }
  if (out->pass_set == 0u) {
    return err_plain(&e, "missing required key", "password");
  }
  if (out->net_mode != NVUS_NET_MODE_STATIC &&
      (out->net_ip_set || out->net_mask_set || out->net_gw_set)) {
    return err_plain(&e,
                     "ip, netmask and gateway require network=static",
                     0);
  }
  if (out->net_mode == NVUS_NET_MODE_STATIC) {
    if (!out->net_ip_set) {
      return err_plain(&e, "network=static requires", "ip");
    }
    if (!out->net_mask_set) {
      return err_plain(&e, "network=static requires", "netmask");
    }
    if (!out->net_gw_set) {
      return err_plain(&e, "network=static requires", "gateway");
    }
    if (out->net_ip == 0u || out->net_mask == 0u || out->net_gw == 0u) {
      return err_plain(&e, "static network address cannot be 0.0.0.0", 0);
    }
    if ((out->net_mask & (out->net_mask + 1u)) != 0u ||
        out->net_mask == 0xFFFFFFFFu) {
      return err_plain(&e, "netmask is not contiguous", 0);
    }
    if ((out->net_ip & out->net_mask) != (out->net_gw & out->net_mask)) {
      return err_plain(&e, "gateway is not on the same subnet as ip", 0);
    }
  }
  return 0;
}
