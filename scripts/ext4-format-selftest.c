/**
 * Novus OS - ext4 formatter image test (host).
 *
 * Runs our own formatter (fs/ext4/format.c) over a blank image, then mounts
 * the result back through our mount path and lists the root. The caller
 * writes the image out and runs `e2fsck -fn` on it: a volume we formatted
 * ourselves has to be indistinguishable from a clean mkfs volume to the
 * reference checker, not merely readable by our own reader.
 *
 * Usage: ext4-format-selftest <out.img> <MiB>
 */

#include <stdio.h>
#include <stdlib.h>

#include "kernel.h"
#include "blkdev.h"
#include "ext4.h"
#include "ext4_int.h"

static UINT8 *g_img;
static UINT64 g_sectors;
static blkdev_t g_dev;

void kputs(const char *s) { fputs(s, stderr); }
void kputs_hex(UINT64 v) { fprintf(stderr, "%llx", (unsigned long long)v); }
void kputs_dec(UINT64 v) { fprintf(stderr, "%llu", (unsigned long long)v); }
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

static int img_read(void *ctx, UINT64 sector, UINTN count, void *buf) {
  (void)ctx;
  if (sector + count > g_sectors) {
    return -1;
  }
  memcpy(buf, g_img + sector * 512u, (size_t)count * 512u);
  return 0;
}

static int img_write(void *ctx, UINT64 sector, UINTN count, const void *buf) {
  (void)ctx;
  if (sector + count > g_sectors) {
    return -1;
  }
  memcpy(g_img + sector * 512u, buf, (size_t)count * 512u);
  return 0;
}

int blkdev_read(blkdev_t *dev, UINT64 sector, UINTN count, void *buf) {
  return img_read(dev->ctx, sector, count, buf);
}

int blkdev_write(blkdev_t *dev, UINT64 sector, UINTN count, const void *buf) {
  return img_write(dev->ctx, sector, count, buf);
}

static UINT16 rd16(const UINT8 *p) {
  return (UINT16)((UINT16)p[0] | ((UINT16)p[1] << 8));
}

static UINT32 rd32(const UINT8 *p) {
  return (UINT32)p[0] | ((UINT32)p[1] << 8) | ((UINT32)p[2] << 16) |
         ((UINT32)p[3] << 24);
}

static void wr16(UINT8 *p, UINT16 v) {
  p[0] = (UINT8)(v & 0xFFu);
  p[1] = (UINT8)(v >> 8);
}

static void wr32(UINT8 *p, UINT32 v) {
  p[0] = (UINT8)(v & 0xFFu);
  p[1] = (UINT8)((v >> 8) & 0xFFu);
  p[2] = (UINT8)((v >> 16) & 0xFFu);
  p[3] = (UINT8)(v >> 24);
}

static void wr64(UINT8 *p, UINT64 v) {
  wr32(p, (UINT32)v);
  wr32(p + 4, (UINT32)(v >> 32));
}

/* The superblock fields the 64-bit and extra-isize features use live at fixed
 * offsets in struct ext4_super_block. Feed ext4_sb_load() a superblock whose
 * canonical fields differ from the neighbouring raid/mmp fields, and check
 * which ones the mount parser actually reads. */
static int check_sb_offsets(void) {
  UINT8     *saved_img = g_img;
  UINT64     saved_sectors = g_sectors;
  UINT8     *img = (UINT8 *)calloc(1, 8192u);
  UINT8     *sb;
  ext4_fs_t  tfs;
  int        fail = 0;

  if (img == NULL) {
    return 1;
  }
  g_img = img;
  g_sectors = 16u;
  sb = img + 1024u;
  wr16(sb + 0x38, EXT4_SUPER_MAGIC);
  wr32(sb + 0x00, 1024u);
  wr32(sb + 0x04, 100u);
  wr32(sb + 0x0C, 10u);
  wr32(sb + 0x10, 900u);
  wr32(sb + 0x14, 0u);
  wr32(sb + 0x18, 2u);      /* 4096-byte blocks */
  wr32(sb + 0x20, 32768u);
  wr32(sb + 0x28, 1024u);
  wr16(sb + 0x58, 256u);
  wr32(sb + 0x60, EXT4_INCOMPAT_64BIT);
  wr32(sb + 0xE0, 8u);      /* s_journal_inum */
  wr32(sb + 0xF8, 0xDEADBEEFu); /* s_hash_seed[2], not the journal inode */
  wr32(sb + 0x150, 1u);     /* s_blocks_count_hi */
  wr32(sb + 0x154, 0u);     /* s_r_blocks_count_hi */
  wr32(sb + 0x158, 0u);     /* s_free_blocks_count_hi */
  wr16(sb + 0x15C, 32u);    /* s_min_extra_isize */
  wr16(sb + 0x15E, 32u);    /* s_want_extra_isize */
  wr32(sb + 0x164, 7u);     /* s_raid_stride / s_mmp_interval */
  wr64(sb + 0x168, 0x1122334455667788ULL); /* s_mmp_block */
  wr32(sb + 0x170, 32u);    /* s_raid_stripe_width */
  wr16(sb + 0xFE, 64u);     /* s_desc_size */

  memset(&tfs, 0, sizeof(tfs));
  tfs.dev = &g_dev;
  if (ext4_sb_load(&tfs) != 0) {
    fprintf(stderr, "SB LOAD FAILED\n");
    fail = 1;
  } else if (tfs.blocks_count != (((UINT64)1u << 32) | 100u)) {
    fprintf(stderr, "SB BLOCKS_HI WRONG OFFSET: got %llx\n",
            (unsigned long long)tfs.blocks_count);
    fail = 1;
  } else if (tfs.journal_ino != 8u) {
    fprintf(stderr, "SB JOURNAL_INO WRONG OFFSET: got %u\n",
            (unsigned)tfs.journal_ino);
    fail = 1;
  }
  g_img = saved_img;
  g_sectors = saved_sectors;
  free(img);
  return fail;
}

static int arg_is(const char *got, const char *want) {
  UINT32 i = 0u;

  while (got[i] != '\0' && got[i] == want[i]) {
    i++;
  }
  return got[i] == want[i];
}

static void list_cb(void *arg, UINT32 ino, const char *name) {
  (void)arg;
  fprintf(stderr, "  %u %s\n", (unsigned)ino, name);
}

int main(int argc, char **argv) {
  FILE     *f;
  UINT64    bytes;
  ext4_fs_t fs;
  ext4_fs_t mfs;
  UINT32    mib;

  if (argc < 3) {
    fprintf(stderr, "usage: %s <out.img> <MiB>\n", argv[0]);
    return 2;
  }
  mib = (UINT32)strtoul(argv[2], NULL, 0);
  if (mib < 2u || mib > 4096u) {
    fprintf(stderr, "bad size %u MiB\n", mib);
    return 2;
  }
  bytes = (UINT64)mib * 1024u * 1024u;
  g_sectors = bytes / 512u;
  g_img = (UINT8 *)calloc(1, (size_t)bytes);
  if (g_img == NULL) {
    fprintf(stderr, "oom\n");
    return 2;
  }

  memset(&g_dev, 0, sizeof(g_dev));
  g_dev.name = "fmt";
  g_dev.sector_count = g_sectors;
  g_dev.block_size = 512u;
  g_dev.read = img_read;
  g_dev.write = img_write;

  if (ext4_format(&fs, &g_dev, bytes) != 0) {
    fprintf(stderr, "FORMAT FAILED\n");
    return 1;
  }
  /* s_volume_name is a 16 byte field. The formatter copied 16 bytes from a
   * 6 byte "novus" literal: it read ten bytes past the literal and stored
   * whatever followed it in .rodata instead of zero padding. */
  {
    static const UINT8 want[16] = {'n', 'o', 'v', 'u', 's'};
    if (memcmp(g_img + 1024u + 0x78, want, 16u) != 0) {
      fprintf(stderr, "VOLUME NAME NOT ZERO PADDED\n");
      return 1;
    }
  }
  if (check_sb_offsets() != 0) {
    return 1;
  }
  /* Superblock layout: 64-bit counters and extra-isize sizes have their own
   * fields at 0x150/0x158/0x15C/0x15E; 0x164..0x173 are raid/MMP fields and
   * have to stay zero when the formatter does not use them. */
  {
    const UINT8 *sb = g_img + 1024u;
    UINT32       off;

    if (rd32(sb + 0x150) != (UINT32)(fs.blocks_count >> 32) ||
        rd32(sb + 0x158) != 0u) {
      fprintf(stderr, "SB 64BIT BLOCK COUNTS AT WRONG OFFSET\n");
      return 1;
    }
    if (rd16(sb + 0x15C) != 32u || rd16(sb + 0x15E) != 32u) {
      fprintf(stderr, "SB EXTRA_ISIZE AT WRONG OFFSET\n");
      return 1;
    }
    for (off = 0x164u; off < 0x174u; off++) {
      if (sb[off] != 0u) {
        fprintf(stderr, "SB RAID/MMP FIELD 0x%x CLOBBERED\n", (unsigned)off);
        return 1;
      }
    }
    if (rd32(sb + 0xE0) != 0u) {
      fprintf(stderr, "SB JOURNAL_INUM NOT ZERO\n");
      return 1;
    }
  }
  fprintf(stderr,
          "formatted: %llu blocks, %u groups, free_blocks=%u, free_inodes=%u\n",
          (unsigned long long)fs.blocks_count, (unsigned)fs.group_count,
          (unsigned)fs.free_blocks, (unsigned)fs.free_inodes);

  /* Read the volume back through the normal mount path. */
  if (ext4_mount(&mfs, &g_dev) != 0) {
    fprintf(stderr, "REMOUNT FAILED\n");
    return 1;
  }
  fprintf(stderr, "remounted: %llu blocks, free_blocks=%u, root=%u\n",
          (unsigned long long)mfs.blocks_count, (unsigned)mfs.free_blocks,
          (unsigned)mfs.root_ino);
  if (ext4_readdir(&mfs, mfs.root_ino, list_cb, NULL) != 0) {
    fprintf(stderr, "READDIR FAILED\n");
    return 1;
  }

  /* A freshly formatted volume has to be writable by our own driver, and
   * still clean afterwards: the format path and the write path share every
   * counter that e2fsck recomputes. */
  if (!(argc > 3 && arg_is(argv[3], "nowrite"))) {
    UINT8 pattern[5000];
    UINT32 i;
    UINT32 a;
    UINT32 d;

    for (i = 0u; i < sizeof(pattern); i++) {
      pattern[i] = (UINT8)(i * 7u + 3u);
    }
    a = ext4_creat(&mfs, mfs.root_ino, "hello.txt");
    if (a == 0u || ext4_write(&mfs, a, 0u, pattern, sizeof(pattern)) !=
                       (int)sizeof(pattern)) {
      fprintf(stderr, "WRITE hello.txt FAILED\n");
      return 1;
    }
    d = ext4_mkdir(&mfs, mfs.root_ino, "dir1");
    if (d == 0u || ext4_creat(&mfs, d, "inner.txt") == 0u) {
      fprintf(stderr, "MKDIR dir1 FAILED\n");
      return 1;
    }
    if (ext4_sync(&mfs) != 0) {
      fprintf(stderr, "SYNC FAILED\n");
      return 1;
    }
    fprintf(stderr, "root after write:\n");
    (void)ext4_readdir(&mfs, mfs.root_ino, list_cb, NULL);
    ext4_unmount(&mfs);
  }

  f = fopen(argv[1], "wb");
  if (f == NULL || fwrite(g_img, 1, (size_t)bytes, f) != (size_t)bytes) {
    perror(argv[1]);
    return 2;
  }
  fclose(f);
  fprintf(stderr, "wrote %s\n", argv[1]);
  return 0;
}
