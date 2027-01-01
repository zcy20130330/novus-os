/**
 * Novus OS - persistent network configuration.
 *
 * The installer writes /Novus/kernel/core/network.cfg when an unattended
 * answer file selects a static address. This module reads it once after the
 * driver probes have run and applies it instead of DHCP. A missing or
 * unreadable file keeps the default DHCP path untouched.
 */
#ifndef NOVUS_NETCFG_H
#define NOVUS_NETCFG_H

#include "uefi.h"

/* Apply the persisted configuration from the root volume when present.
 * Safe to call after every net_init(); does nothing when no file exists. */
void netcfg_apply_file(void);

/* Program a static IPv4 address and stop DHCP. Returns 0 on success, -1 when
 * the parameters are unusable (caller keeps DHCP). */
int net_apply_static(UINT32 ip, UINT32 mask, UINT32 gw);

#endif /* NOVUS_NETCFG_H */
