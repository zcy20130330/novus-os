/**
 * Novus OS - unattended installation answer file (AUTOINST.CFG).
 *
 * This parser is shared by the boot-stage text installer and host tests: it
 * depends on nothing but fixed-width integers, so it can run before the kernel
 * heap exists. The on-disk configuration structures written into the new
 * system partition live here as well, so the installer and the kernel readers
 * cannot drift apart.
 *
 * File format: line-oriented ASCII `key=value`, '#' or ';' comments, blank
 * lines ignored. The file is read from the root of the ESP under the 8.3 name
 * AUTOINST.CFG (the boot stage's FAT reader does not walk subdirectories).
 */
#ifndef NOVUS_AUTOINST_CFG_H
#define NOVUS_AUTOINST_CFG_H

#include "uefi.h"

#define AUTOINST_CFG_MAX_BYTES 4096u
#define AUTOINST_ERR_MAX       160u
#define AUTOINST_DISK_MAX      16u
#define AUTOINST_USER_MAX      32u
#define AUTOINST_PASS_MAX      64u

/* Persistent configuration blocks written by the installer. Every block is
 * byte-oriented and packed: the boot stage writes it before the Merkle tree
 * is built and the kernel reads the same bytes as a raw file. */
#define NVUS_TZ_MAGIC     0x425A5456u /* "VTZB" */
#define NVUS_LANG_MAGIC   0x474E4C56u /* "VLNG" */
#define NVUS_TERMS_MAGIC  0x52544E56u /* "VNTR" */
#define NVUS_USER_MAGIC   0x5553564Eu /* "NVSU" */
#define NVUS_USER_VERSION 1u
#define NVUS_USER_HASH_ROUNDS 1024u
#define NVUS_NET_CFG_MAGIC 0x4746434Eu /* "NCFG" */

#define NVUS_NET_MODE_DHCP   1u
#define NVUS_NET_MODE_STATIC 2u

typedef struct __attribute__((packed)) {
  UINT32 magic;
  INT32  hours;
} novus_tz_cfg_t;

typedef struct __attribute__((packed)) {
  UINT32 magic;
  UINT32 lang;
} novus_lang_cfg_t;

typedef struct __attribute__((packed)) {
  UINT32 magic;
  UINT8  accepted;
  UINT8  pad[3];
  char   version[16];
} novus_terms_cfg_t;

typedef struct __attribute__((packed)) {
  UINT32 magic;
  UINT32 version;
  char   username[32];
  UINT8  salt[16];
  UINT8  digest[32];
} novus_user_record_t;

typedef struct __attribute__((packed)) {
  UINT32 magic;
  UINT8  mode;
  UINT8  pad[3];
  UINT32 ip;
  UINT32 mask;
  UINT32 gw;
} novus_net_cfg_t;

_Static_assert(sizeof(novus_tz_cfg_t) == 8u, "timezone config size");
_Static_assert(sizeof(novus_lang_cfg_t) == 8u, "language config size");
_Static_assert(sizeof(novus_terms_cfg_t) == 24u, "terms config size");
_Static_assert(sizeof(novus_user_record_t) == 88u, "user record size");
_Static_assert(sizeof(novus_net_cfg_t) == 20u, "network config size");

/* Parsed answer file. Defaults are filled in before any line is read:
 * disk=auto, network=dhcp, action=reboot. */
typedef struct {
  char   disk[AUTOINST_DISK_MAX];
  char   lang[4];       /* "" (leave default), "zh" or "en" */
  UINT8  lang_set;
  UINT8  tz_set;
  INT32  tz_hours;      /* -14 .. +14, east of UTC */
  UINT8  user_set;
  UINT8  pass_set;
  char   username[AUTOINST_USER_MAX];
  char   password[AUTOINST_PASS_MAX];
  UINT8  net_ip_set;
  UINT8  net_mask_set;
  UINT8  net_gw_set;
  UINT8  net_mode;      /* NVUS_NET_MODE_* */
  UINT32 net_ip;        /* host order in NET_IP() byte layout */
  UINT32 net_mask;
  UINT32 net_gw;
  UINT8  terms_accepted;
  char   action[10];    /* "reboot", "poweroff" or "none" */
} autoinst_cfg_t;

/**
 * Parse an answer file. Returns 0 on success, -1 on any error with a
 * human-readable message (including the line number where applicable) in
 * `err`. On error the caller must not touch any disk.
 */
int autoinst_parse(const char *data, UINT32 len, autoinst_cfg_t *out,
                   char *err, UINT32 err_cap);

/** True when `s` is a dot-separated IPv4 literal in canonical decimal form.
 * Writes the NET_IP()-layout value to `*out` and returns 1 on success. */
int autoinst_parse_ipv4(const char *s, UINT32 *out);

#endif /* NOVUS_AUTOINST_CFG_H */
