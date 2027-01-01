/**
 * Novus OS - persistent network configuration reader.
 */
#include "kernel.h"
#include "netcfg.h"
#include "net.h"
#include "nvus_paths.h"
#include "autoinst_cfg.h"
#include "../fs/vfs.h"

void netcfg_apply_file(void) {
  vfs_fs_t        *fs = vfs_root();
  novus_net_cfg_t cfg;

  if (fs == NULL || !vfs_root_persistent()) {
    return;
  }
  if (vfs_read_file(fs, NVUS_NET_CFG_FILE, &cfg, sizeof(cfg)) != 0) {
    return;
  }
  if (cfg.magic != NVUS_NET_CFG_MAGIC || cfg.mode != NVUS_NET_MODE_STATIC) {
    return;
  }
  if (net_apply_static(cfg.ip, cfg.mask, cfg.gw) != 0) {
    kputs("[NET] invalid static network configuration ignored\n");
    return;
  }
  kputs("[NET] static configuration loaded\n");
}

int net_apply_static(UINT32 ip, UINT32 mask, UINT32 gw) {
#if CONFIG_NOVUS_NET
  if (ip == 0u || mask == 0u || gw == 0u) {
    return -1;
  }
  if ((mask & (mask + 1u)) != 0u || mask == 0xFFFFFFFFu) {
    return -1;
  }
  if ((ip & mask) != (gw & mask)) {
    return -1;
  }
  net_dhcp_stop();
  net_dhcp_apply(ip, mask, gw);
  return 0;
#else
  (void)ip;
  (void)mask;
  (void)gw;
  return -1;
#endif
}
