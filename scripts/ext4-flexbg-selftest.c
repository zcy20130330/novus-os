/**
 * Novus OS - ext4 FLEX_BG per-group bitmap test (host).
 *
 * FLEX_BG does not make eight groups share one pair of bitmaps: it only lets
 * the metadata of a flex group be placed in its first group. Every block
 * group still owns its own block bitmap (blocks_per_group bits, exactly one
 * 4 KiB bitmap for the usual 32768-block group) and its own inode bitmap.
 *
 * The old allocator treated the first group of every eight as the owner of a
 * shared bitmap and skipped the other seven. On a two-group volume it only
 * ever saw group 0: allocation stopped while group 1 still had 1980 free
 * blocks and 1024 free inodes, freeing a block in group 1 was rejected, and
 * ext4_recount_free() wiped group 1's descriptor counter to zero.
 *
 * The test builds a 136 MiB volume (two 32768-block groups) with the driver's
 * formatter, flips FLEX_BG on in the superblock (and metadata_csum through the
 * shared fixture), then checks both a checksummed and a plain volume:
 *
 *   1. recount_free counts each group from its own bitmap and the totals agree
 *   2. block allocation crosses into group 1; every free block is handed out,
 *      then freeing a group-1 block works, survives a remount, and the block is
 *      handed back on the next allocation
 *   3. inode allocation crosses into group 1; every free inode is handed out,
 *      freeing group-1 inodes works, their bits clear in group 1's bitmap (not
 *      group 0's), the group-1 bitmap checksum is stamped in group 1's
 *      descriptor, and the inodes are reused after a remount
 *   4. the two groups' block and inode bitmap blocks are distinct
 *
 * Usage: ext4-flexbg-selftest
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "kernel.h"
#include "blkdev.h"
#include "ext4.h"
#include "ext4_int.h"
#include "ext4_le.h"
#include "ext4-csum-fixture.h"

#define VOL_BYTES (136ull * 1024ull * 1024ull)
#define SB_OFF    1024u
#define SB_INCOMPAT_OFF 0x60u

static UINT8   *g_medium;
static UINT64   g_sectors;
static blkdev_t g_dev;
static UINT32   checks, failures;

#define CHECK(c) do { \
  checks++; \
  if (!(c)) { \
    fprintf(stderr, "FAIL line %d: %s\n", __LINE__, #c); \
    failures++; \
  } \
} while (0)

void kputs(const char *s) { (void)s; }
void kputs_hex(UINT64 v) { (void)v; }
void kputs_dec(UINT64 v) { (void)v; }
void panic(const char *s) { fprintf(stderr, "panic: %s\n", s); exit(2); }

void *kmalloc(UINT64 size) {
  void *p = calloc(1, (size_t)size);

  if (p == NULL) {
    fprintf(stderr, "oom\n");
    exit(2);
  }
  return p;
}
void kfree(void *p) { free(p); }
blkdev_t *blkdev_ramdisk_init(UINT64 bytes) { (void)bytes; return NULL; }

static int med_read(void *ctx, UINT64 sector, UINTN count, void *buf) {
  (void)ctx;
  if (count == 0u || sector + count > g_sectors) {
    return -1;
  }
  memcpy(buf, g_medium + sector * 512u, (size_t)count * 512u);
  return 0;
}

static int med_write(void *ctx, UINT64 sector, UINTN count, const void *buf) {
  (void)ctx;
  if (count == 0u || sector + count > g_sectors) {
    return -1;
  }
  memcpy(g_medium + sector * 512u, buf, (size_t)count * 512u);
  return 0;
}

int blkdev_read(blkdev_t *dev, UINT64 sector, UINTN count, void *buf) {
  return med_read(dev->ctx, sector, count, buf);
}

int blkdev_write(blkdev_t *dev, UINT64 sector, UINTN count, const void *buf) {
  return med_write(dev->ctx, sector, count, buf);
}

static UINT8 *group_bitmap(const ext4_fs_t *fs, UINT32 g, int inode) {
  UINT64 blk = (inode != 0) ? fs->groups[g].inode_bitmap
                            : fs->groups[g].block_bitmap;

  if (blk == 0u || blk >= fs->blocks_count) {
    return NULL;
  }
  return g_medium + blk * fs->block_size;
}

static UINT32 bit_count_for(const ext4_fs_t *fs, UINT32 g, int inode) {
  if (inode != 0) {
    UINT64 first = (UINT64)g * fs->inodes_per_group;
    UINT64 left;

    if (first >= fs->inodes_count) {
      return 0u;
    }
    left = fs->inodes_count - first;
    if (left > fs->inodes_per_group) {
      left = fs->inodes_per_group;
    }
    if (left > (UINT64)fs->block_size * 8u) {
      left = (UINT64)fs->block_size * 8u;
    }
    return (UINT32)left;
  } else {
    UINT64 base = (UINT64)fs->first_data_block +
                  (UINT64)g * fs->blocks_per_group;
    UINT64 left;

    if (base >= fs->blocks_count) {
      return 0u;
    }
    left = fs->blocks_count - base;
    if (left > fs->blocks_per_group) {
      left = fs->blocks_per_group;
    }
    if (left > (UINT64)fs->block_size * 8u) {
      left = (UINT64)fs->block_size * 8u;
    }
    return (UINT32)left;
  }
}

static UINT32 count_free_bits(const ext4_fs_t *fs, UINT32 g, int inode) {
  UINT8 *bm = group_bitmap(fs, g, inode);
  UINT32 bits = bit_count_for(fs, g, inode);
  UINT32 i;
  UINT32 free_bits = 0;

  if (bm == NULL) {
    return 0xFFFFFFFFu;
  }
  for (i = 0; i < bits; i++) {
    if ((bm[i / 8u] & (UINT8)(1u << (i % 8u))) == 0u) {
      free_bits++;
    }
  }
  return free_bits;
}

static int bit_is_set(const UINT8 *bm, UINT32 i) {
  return ((bm[i / 8u] & (UINT8)(1u << (i % 8u))) != 0u) ? 1 : 0;
}

static UINT32 bitmap_crc_of(const ext4_fs_t *fs, UINT32 g, int inode) {
  UINT8 *bm = group_bitmap(fs, g, inode);
  UINT32 len = (inode != 0) ? (fs->inodes_per_group / 8u)
                            : (fs->blocks_per_group / 8u);

  if (bm == NULL) {
    return 0u;
  }
  if (len > fs->block_size) {
    len = fs->block_size;
  }
  return ext4_crc32c(fs->csum_seed, bm, len);
}

/* Format a fresh 136 MiB volume, set FLEX_BG like a default mkfs.ext4 volume
 * and optionally turn on metadata_csum through the shared fixture, then mount
 * it. */
static int setup_volume(ext4_fs_t *mounted, int metadata_csum) {
  ext4_fs_t tmp;

  memset(g_medium, 0, (size_t)VOL_BYTES);
  memset(&tmp, 0, sizeof(tmp));
  if (ext4_format(&tmp, &g_dev, VOL_BYTES) != 0) {
    return -1;
  }
  ext4_wr32(g_medium + SB_OFF + SB_INCOMPAT_OFF,
            ext4_rd32(g_medium + SB_OFF + SB_INCOMPAT_OFF) |
                EXT4_INCOMPAT_FLEX_BG);
  if (metadata_csum != 0) {
    if (fixture_stamp_volume(g_medium) != 0) {
      return -1;
    }
  }
  memset(mounted, 0, sizeof(*mounted));
  return ext4_mount(mounted, &g_dev);
}

static void run_case(int metadata_csum) {
  ext4_fs_t fs;
  ext4_fs_t fs2;
  ext4_fs_t fs3;
  UINT64    blk = 0u;
  UINT64    g1_blk = 0u;
  UINT32    ino = 0u;
  UINT32    g1_ino_a = 0u;
  UINT32    g1_ino_b = 0u;
  UINT32    free_g0;
  UINT32    free_g1;
  UINT32    total_free;
  UINT32    bits_g0;
  UINT32    bits_g1;
  UINT32    expect_ino_g1;
  UINT32    allocated;
  UINT32    inodes_alloc;
  UINT32    max_inodes;
  UINT32    count_g1;
  UINT8    *bm1;
  UINT8    *bm0;

  fprintf(stderr, "[EXT4-FLEXBG] case metadata_csum=%d\n", metadata_csum);
  CHECK(setup_volume(&fs, metadata_csum) == 0);
  CHECK(fs.group_count == 2u);
  CHECK((fs.feature_incompat & EXT4_INCOMPAT_FLEX_BG) != 0u);
  CHECK(fs.groups[0].block_bitmap != fs.groups[1].block_bitmap);
  CHECK(fs.groups[0].inode_bitmap != fs.groups[1].inode_bitmap);
  if (fs.group_count != 2u) {
    return;
  }

  /* ---- 1. free-space recount sees both groups ------------------------- */
  free_g0 = count_free_bits(&fs, 0u, 0);
  free_g1 = count_free_bits(&fs, 1u, 0);
  CHECK(free_g0 == 32698u);
  CHECK(free_g1 == 1980u);
  CHECK(ext4_recount_free(&fs) == 0);
  CHECK(fs.groups[0].free_blocks == free_g0);
  CHECK(fs.groups[1].free_blocks == free_g1);
  CHECK(fs.free_blocks == free_g0 + free_g1);

  /* ---- 2. block allocation / free crosses into group 1 ---------------- */
  total_free = fs.free_blocks;
  allocated = 0u;
  for (;;) {
    UINT64 got = 0u;

    if (ext4_alloc_block(&fs, &got) != 0) {
      break;
    }
    allocated++;
    CHECK(got >= (UINT64)fs.first_data_block);
    CHECK(got < fs.blocks_count);
    if (got >= (UINT64)fs.first_data_block + fs.blocks_per_group) {
      if (g1_blk == 0u) {
        g1_blk = got;
      }
    }
    if (allocated > total_free + 4u) {
      break;
    }
  }
  CHECK(allocated == total_free);
  CHECK(g1_blk != 0u);
  CHECK(fs.groups[0].free_blocks == 0u);
  CHECK(fs.groups[1].free_blocks == 0u);
  CHECK(fs.free_blocks == 0u);
  CHECK(ext4_alloc_block(&fs, &blk) == -1);

  /* Free a group-1 block: with the old shared-bitmap view this was rejected
   * because the index ran past the one-block bitmap. */
  CHECK(ext4_free_block(&fs, g1_blk) == 0);
  CHECK(fs.groups[1].free_blocks == 1u);
  CHECK(fs.free_blocks == 1u);
  bm1 = group_bitmap(&fs, 1u, 0);
  CHECK(bm1 != NULL);
  if (bm1 != NULL) {
    UINT64 idx = g1_blk - ((UINT64)fs.first_data_block +
                           (UINT64)fs.blocks_per_group);
    CHECK(idx < fs.blocks_per_group);
    if (idx < fs.blocks_per_group) {
      CHECK(bit_is_set(bm1, (UINT32)idx) == 0);
    }
  }
  if (metadata_csum != 0) {
    CHECK(fs.groups[1].block_bitmap_csum == bitmap_crc_of(&fs, 1u, 0));
  }
  CHECK(ext4_sync(&fs) == 0);

  /* The freed group-1 block survives a remount and is handed back first. */
  ext4_unmount(&fs);
  memset(&fs2, 0, sizeof(fs2));
  CHECK(ext4_mount(&fs2, &g_dev) == 0);
  CHECK(fs2.groups[1].free_blocks == 1u);
  CHECK(fs2.free_blocks == 1u);
  blk = 0u;
  CHECK(ext4_alloc_block(&fs2, &blk) == 0);
  CHECK(blk == g1_blk);
  CHECK(fs2.free_blocks == 0u);
  CHECK(ext4_free_block(&fs2, g1_blk) == 0);

  /* ---- 3. inode allocation / free crosses into group 1 ---------------- */
  bits_g0 = bit_count_for(&fs2, 0u, 1);
  bits_g1 = bit_count_for(&fs2, 1u, 1);
  expect_ino_g1 = fs2.inodes_per_group + 1u;
  (void)bits_g0;
  (void)bits_g1;
  max_inodes = fs2.free_inodes;
  inodes_alloc = 0u;
  count_g1 = 0u;
  for (;;) {
    UINT32 got_ino = 0u;

    if (ext4_alloc_inode(&fs2, &got_ino) != 0) {
      break;
    }
    inodes_alloc++;
    CHECK(got_ino >= 1u);
    CHECK(got_ino <= fs2.inodes_count);
    if (got_ino >= expect_ino_g1) {
      count_g1++;
      if (g1_ino_a == 0u) {
        g1_ino_a = got_ino;
      } else if (g1_ino_b == 0u) {
        g1_ino_b = got_ino;
      }
    }
    if (inodes_alloc > max_inodes + 4u) {
      break;
    }
  }
  CHECK(inodes_alloc == 2037u);
  CHECK(count_g1 == 1024u);
  CHECK(g1_ino_a != 0u && g1_ino_b != 0u);
  CHECK(fs2.groups[0].free_inodes == 0u);
  CHECK(fs2.groups[1].free_inodes == 0u);
  CHECK(fs2.free_inodes == 0u);
  CHECK(ext4_alloc_inode(&fs2, &ino) == -1);

  /* Free two group-1 inodes; both bits must clear in group 1's bitmap, not
   * group 0's. */
  bm0 = group_bitmap(&fs2, 0u, 1);
  CHECK(bm0 != NULL);
  CHECK(ext4_free_inode(&fs2, g1_ino_a) == 0);
  CHECK(ext4_free_inode(&fs2, g1_ino_b) == 0);
  CHECK(fs2.groups[1].free_inodes == 2u);
  CHECK(fs2.free_inodes == 2u);
  bm1 = group_bitmap(&fs2, 1u, 1);
  CHECK(bm1 != NULL);
  if (bm1 != NULL) {
    if (g1_ino_a >= expect_ino_g1 && g1_ino_b >= expect_ino_g1) {
      UINT32 idx_a = g1_ino_a - expect_ino_g1;
      UINT32 idx_b = g1_ino_b - expect_ino_g1;

      if (idx_a < fs2.inodes_per_group && idx_b < fs2.inodes_per_group) {
        CHECK(bit_is_set(bm1, idx_a) == 0);
        CHECK(bit_is_set(bm1, idx_b) == 0);
      }
    }
  }
  if (metadata_csum != 0) {
    CHECK(fs2.groups[1].inode_bitmap_csum == bitmap_crc_of(&fs2, 1u, 1));
  }
  CHECK(ext4_sync(&fs2) == 0);

  /* After a remount the two freed inodes are still free and handed back. */
  ext4_unmount(&fs2);
  memset(&fs3, 0, sizeof(fs3));
  CHECK(ext4_mount(&fs3, &g_dev) == 0);
  CHECK(fs3.groups[1].free_inodes == 2u);
  ino = 0u;
  CHECK(ext4_alloc_inode(&fs3, &ino) == 0);
  CHECK(ino == g1_ino_a);
  CHECK(ext4_alloc_inode(&fs3, &ino) == 0);
  CHECK(ino == g1_ino_b);
  CHECK(fs3.groups[1].free_inodes == 0u);
  ext4_unmount(&fs3);
}

int main(void) {
  g_sectors = VOL_BYTES / 512u;
  g_medium = (UINT8 *)calloc(1, (size_t)VOL_BYTES);
  if (g_medium == NULL) {
    fprintf(stderr, "oom\n");
    return 2;
  }
  memset(&g_dev, 0, sizeof(g_dev));
  g_dev.name = "flexbg-med";
  g_dev.sector_count = g_sectors;
  g_dev.block_size = 512u;
  g_dev.read = med_read;
  g_dev.write = med_write;

  run_case(1);
  run_case(0);

  free(g_medium);
  fprintf(stderr, "[EXT4-FLEXBG] %u checks, %u failures\n", checks,
          failures);
  return (failures == 0u) ? 0 : 1;
}