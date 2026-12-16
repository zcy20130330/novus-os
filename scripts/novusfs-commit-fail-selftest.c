/* Host-side check: a transaction that fails must not leave its bitmap edits
 * behind in the cache.
 *
 * The allocation bitmap is staged: a transaction's frees and allocations only
 * touch a cached image, which is folded into the log and written home as part
 * of the commit. That is what makes "inode stops naming the blocks" and "the
 * bitmap offers them again" one step.
 *
 * The failure paths were the hole. When the commit could not append its marker
 * (or could not publish the ring), the transaction was dropped - but the cache
 * kept the staged image and, worse, the bookkeeping had already marked it
 * clean. The next direct bitmap write (the very next allocation outside a
 * transaction) then carried those edits to the medium: a block freed by a
 * transaction that never committed became free on disk while the inode that
 * still names it stayed exactly as it was. Two owners, one block.
 *
 * This check fails the device at every write of a truncate, one at a time, and
 * requires each failure to leave one of two consistent states:
 *   - the call reported success: size 0, and exactly the file's blocks back in
 *     the bitmap;
 *   - the call reported failure: the file still has its bytes, every block it
 *     names is still marked used, nothing was released, and a following
 *     allocation does not hand out any of those blocks.
 *
 * Build/run: scripts/novusfs-commit-fail-selftest.sh */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "novusfs.h"

#define BLOCKS 1024u /* 4 MiB */
#define SEC (NOVUSFS_BLOCK_SIZE / 512)
#define NFILE_BLOCKS 3u
#define FILE_LEN (NFILE_BLOCKS * NOVUSFS_BLOCK_SIZE)
#define SHORT_BLOCKS 9u
#define SHORT_NEW_BLOCKS 8u
#define SHORT_LEN (SHORT_BLOCKS * NOVUSFS_BLOCK_SIZE)
#define SHORT_NEW_LEN (SHORT_NEW_BLOCKS * NOVUSFS_BLOCK_SIZE)

static UINT8 medium[BLOCKS][NOVUSFS_BLOCK_SIZE];
static UINT8 base[BLOCKS][NOVUSFS_BLOCK_SIZE];
static UINT8 scenario[BLOCKS][NOVUSFS_BLOCK_SIZE];
static UINT8 data[FILE_LEN];
static UINT8 back[FILE_LEN];
static novusfs_fs_t fs;
static UINT32 checks, failures;

static UINT64 write_no;      /* writes since the failpoint was armed */
static UINT64 fail_at;       /* which of them fails, 0 = none */
static UINT32 fail_fired;
static UINT64 flush_no;      /* flushes since the flush failpoint was armed */
static UINT64 fail_flush_at; /* which of them fails, 0 = none */
static UINT32 flush_fired;
static UINT32 fail_backup_once; /* reject one backup superblock write */
static UINT32 backup_fired;

#define CHECK(c) do { \
  checks++; \
  if (!(c)) { \
    fprintf(stderr, "FAIL line %d: %s\n", __LINE__, #c); \
    failures++; \
  } \
} while (0)

void kputs(const char *s) { (void)s; }
void kputs_hex(UINT64 v) { (void)v; }
void *kmalloc(UINT64 size) { return malloc((size_t)size); }
void kfree(void *p) { free(p); }

static int flush_stub(void *ctx) {
  (void)ctx;
  flush_no++;
  if (fail_flush_at != 0u && flush_no == fail_flush_at) {
    fail_flush_at = 0u;
    flush_fired++;
    return -1;
  }
  return 0;
}

static int stub_range_ok(UINT64 sector, UINTN count) {
  UINT64 first, span;

  if (count == 0u || sector % SEC != 0) {
    return 0;
  }
  first = sector / SEC;
  span = ((UINT64)count + SEC - 1u) / SEC;
  return first + span <= BLOCKS;
}

int blkdev_read(blkdev_t *d, UINT64 sector, UINTN count, void *bufout) {
  UINT64 block = sector / SEC;

  (void)d;
  if (!stub_range_ok(sector, count)) {
    return -1;
  }
  memcpy(bufout, medium[block], NOVUSFS_BLOCK_SIZE);
  return 0;
}

int blkdev_write(blkdev_t *d, UINT64 sector, UINTN count, const void *bufin) {
  UINT64 block = sector / SEC;

  (void)d;
  if (!stub_range_ok(sector, count)) {
    return -1;
  }
  write_no++;
  if (fail_at != 0u && write_no == fail_at) {
    fail_at = 0u;      /* exactly one write fails, the disk answers after */
    fail_fired++;
    return -1;
  }
  if (fail_backup_once != 0u && block == NOVUSFS_SB_BACKUP) {
    fail_backup_once = 0u;
    backup_fired++;
    return -1;
  }
  memcpy(medium[block], bufin, NOVUSFS_BLOCK_SIZE);
  return 0;
}

UINT32 novus_rs_crc32(UINT32 seed, const UINT8 *d, UINT64 len) {
  UINT32 crc = ~seed;

  while (len-- != 0u) {
    UINT32 bit;

    crc ^= *d++;
    for (bit = 0; bit < 8u; bit++) {
      crc = (crc >> 1u) ^ (0xEDB88320u & (0u - (crc & 1u)));
    }
  }
  return ~crc;
}

VOID novus_rs_bitmap_set(UINT8 *bitmap, UINT64 idx) {
  bitmap[idx / 8u] |= (UINT8)(1u << (idx % 8u));
}

INT64 novus_rs_bitmap_find_first_clear_run(const UINT8 *bitmap, UINT64 bits,
                                           UINT64 run_len) {
  UINT64 i;

  for (i = 0; i + run_len <= bits; i++) {
    UINT64 j = 0;

    while (j < run_len &&
           ((bitmap[(i + j) / 8u] >> ((i + j) % 8u)) & 1u) == 0u) {
      j++;
    }
    if (j == run_len) {
      return (INT64)i;
    }
  }
  return -1;
}

VOID novus_rs_sha256(const UINT8 *d, UINT64 len, UINT8 *out) {
  (void)d;
  (void)len;
  memset(out, 0, NOVUS_SHA256_LEN);
}

blkdev_t *blkdev_ramdisk_init(UINT64 bytes) {
  (void)bytes;
  return NULL;
}

/* ------------------------------------------------------------------ */

static void pattern(UINT8 *dst, UINT64 len, UINT32 salt) {
  UINT64 i;

  for (i = 0; i < len; i++) {
    dst[i] = (UINT8)((i * 17u + (i >> 7) + salt) & 0xFFu);
  }
}

/* Every block the inode names has to be one the bitmap says is used. */
static int pointers_all_allocated(const novusfs_inode_t *in) {
  UINT32 i;

  for (i = 0; i < NOVUSFS_NDIR; i++) {
    if (in->dblock[i] != 0u &&
        novusfs_balloc_is_used(&fs, in->dblock[i]) != 1) {
      return 0;
    }
  }
  if (in->iblk != 0u && novusfs_balloc_is_used(&fs, in->iblk) != 1) {
    return 0;
  }
  if (in->diblk != 0u && novusfs_balloc_is_used(&fs, in->diblk) != 1) {
    return 0;
  }
  return 1;
}

static int file_matches(UINT32 ino) {
  UINT8 want[FILE_LEN];

  pattern(want, FILE_LEN, 5u);
  memset(back, 0, sizeof(back));
  if (novusfs_read(&fs, ino, 0, back, FILE_LEN) != (INT64)FILE_LEN) {
    return 0;
  }
  return memcmp(back, want, (size_t)FILE_LEN) == 0;
}

static int content_matches(UINT32 ino, UINT32 salt) {
  UINT8 want[FILE_LEN];
  UINT8 got[FILE_LEN];

  pattern(want, FILE_LEN, salt);
  memset(got, 0, sizeof(got));
  if (novusfs_read(&fs, ino, 0, got, FILE_LEN) != (INT64)FILE_LEN) {
    return 0;
  }
  return memcmp(got, want, (size_t)FILE_LEN) == 0;
}

static void restore_base(void) {
  memcpy(medium, base, sizeof(medium));
}

static UINT32 medium_used_inodes(void) {
  UINT64 b;
  UINTN  i;
  UINT32 used = 0;

  for (b = 0; b < fs.sb.inode_tbl_blocks; b++) {
    for (i = 0; i < NOVUSFS_INODES_PER_BLOCK; i++) {
      UINT32 ino = (UINT32)(b * NOVUSFS_INODES_PER_BLOCK + i + 1u);
      novusfs_inode_t in;

      if (ino >= fs.sb.inode_count) {
        break;
      }
      memcpy(&in, medium[fs.sb.inode_tbl_start + b] + i * NOVUSFS_INODE_SIZE,
             sizeof(in));
      if (in.mode != NOVUSFS_IFREE) {
        used++;
      }
    }
  }
  return used;
}

int main(void) {
  blkdev_t dev = {
    .name = "commitfail", .sector_count = BLOCKS * SEC,
    .block_size = BLKDEV_SECTOR_SIZE, .flush = flush_stub,
  };
  UINT64 writes_for_truncate = 0;
  UINT32 ino;
  UINT64 free_before;
  novusfs_inode_t in;
  UINT64 blocks_saved[NOVUSFS_NDIR];
  UINT32 i;
  UINT32 failed_calls = 0;
  UINT32 success_calls = 0;

  /* A clean, completely durable volume to replay every failpoint from. */
  memset(medium, 0, sizeof(medium));
  if (novusfs_format(&fs, &dev) != 0) {
    printf("[COMMIT-FAIL-TEST] format failed\n");
    return 1;
  }
  novusfs_unmount(&fs);
  memcpy(base, medium, sizeof(base));

  pattern(data, FILE_LEN, 5u);

  /* Pass 1: count the writes a successful truncate performs, so pass 2 can
   * fail every one of them in turn. */
  restore_base();
  memset(&fs, 0, sizeof(fs));
  if (novusfs_mount(&fs, &dev) != 0) {
    printf("[COMMIT-FAIL-TEST] mount failed\n");
    return 1;
  }
  ino = novusfs_creat(&fs, fs.sb.root_inode, "f");
  CHECK(ino != 0u);
  CHECK(novusfs_write(&fs, ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
  write_no = 0;
  fail_at = 0;
  CHECK(novusfs_truncate(&fs, ino) == 0);
  writes_for_truncate = write_no;
  novusfs_unmount(&fs);
  CHECK(writes_for_truncate >= 4u);
  printf("[COMMIT-FAIL] a clean truncate issues %d writes\n",
         (int)writes_for_truncate);

  /* Pass 2: fail each of those writes, one per run. */
  for (UINT64 k = 1u; k <= writes_for_truncate; k++) {
    UINT32 rc;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    if (novusfs_mount(&fs, &dev) != 0) {
      CHECK(0 && "mount");
      continue;
    }
    ino = novusfs_creat(&fs, fs.sb.root_inode, "f");
    CHECK(ino != 0u);
    CHECK(novusfs_write(&fs, ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
    CHECK(novusfs_inode_read(&fs, ino, &in) == 0);
    for (i = 0; i < NOVUSFS_NDIR; i++) {
      blocks_saved[i] = in.dblock[i];
    }
    CHECK(in.dblock[NFILE_BLOCKS - 1u] != 0u);
    free_before = novusfs_balloc_free_count(&fs);

    write_no = 0;
    fail_fired = 0u;
    fail_at = k;
    rc = novusfs_truncate(&fs, ino);
    fail_at = 0u;
    CHECK(fail_fired == 1u);
    fprintf(stderr, "[k=%d] rc=%d free=%llu before=%llu\n", (int)k, rc,
            (unsigned long long)novusfs_balloc_free_count(&fs),
            (unsigned long long)free_before);

    if (rc == 0) {
      UINT64 size = 1;

      success_calls++;
      CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
      CHECK(size == 0u);
      CHECK(novusfs_balloc_free_count(&fs) == free_before + NFILE_BLOCKS);
    } else {
      UINT64 size = 0;

      failed_calls++;
      /* The caller was told the truncate did not happen, so it must not have
       * happened: bytes, size and the block bookkeeping all still belong to
       * the file. */
      CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
      CHECK(size == FILE_LEN);
      CHECK(file_matches(ino));
      CHECK(novusfs_inode_read(&fs, ino, &in) == 0);
      CHECK(pointers_all_allocated(&in));
      CHECK(novusfs_balloc_free_count(&fs) == free_before);
      /* And nothing that is still named may be handed out again. */
      for (i = 0; i < NFILE_BLOCKS; i++) {
        UINT64 b = novusfs_balloc_alloc(&fs);

        CHECK(b != 0u);
        CHECK(b != blocks_saved[i]);
        if (b != 0u) {
          novusfs_balloc_free(&fs, b);
        }
      }
    }
    novusfs_unmount(&fs);
  }

  /* Pass 3: the first write barrier of the transaction fails. The volume
   * must keep the file, and a later successful mount must not replay the
   * failed truncate now that another superblock has advanced the ring. */
  restore_base();
  memset(&fs, 0, sizeof(fs));
  CHECK(novusfs_mount(&fs, &dev) == 0);
  ino = novusfs_creat(&fs, fs.sb.root_inode, "f");
  CHECK(ino != 0u);
  CHECK(novusfs_write(&fs, ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
  flush_no = 0u;
  flush_fired = 0u;
  fail_flush_at = 1u;
  CHECK(novusfs_truncate(&fs, ino) != 0);
  fail_flush_at = 0u;
  CHECK(flush_fired == 1u);
  {
    UINT64 size = 0;

    CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
    CHECK(size == FILE_LEN);
    CHECK(file_matches(ino));
    CHECK(novusfs_creat(&fs, fs.sb.root_inode, "g") != 0u);
  }
  novusfs_unmount(&fs);
  memset(&fs, 0, sizeof(fs));
  CHECK(novusfs_mount(&fs, &dev) == 0);
  {
    UINT64 size = 0;

    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "f") == ino);
    CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
    CHECK(size == FILE_LEN);
    CHECK(file_matches(ino));
    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "g") != 0u);
  }
  novusfs_unmount(&fs);

  /* Pass 4: the backup superblock copy is rejected after the primary was
   * already written with the new version/pointers. The failed call must not
   * leave that primary copy selectable by the next mount. */
  restore_base();
  memset(&fs, 0, sizeof(fs));
  CHECK(novusfs_mount(&fs, &dev) == 0);
  ino = novusfs_creat(&fs, fs.sb.root_inode, "f");
  CHECK(ino != 0u);
  CHECK(novusfs_write(&fs, ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
  backup_fired = 0u;
  fail_backup_once = 1u;
  CHECK(novusfs_truncate(&fs, ino) != 0);
  fail_backup_once = 0u;
  CHECK(backup_fired == 1u);
  {
    UINT64 size = 0;

    CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
    CHECK(size == FILE_LEN);
    CHECK(file_matches(ino));
  }
  novusfs_unmount(&fs);
  memset(&fs, 0, sizeof(fs));
  CHECK(novusfs_mount(&fs, &dev) == 0);
  {
    UINT64 size = 0;

    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "f") == ino);
    CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
    CHECK(size == FILE_LEN);
    CHECK(file_matches(ino));
  }
  novusfs_unmount(&fs);

  /* Pass 5: a failed shorter replace_tail must put the old inode back, not
   * persist the trimmed mapping at the old size. Passing a copy of the inode
   * to rollback after trimming it drops dblock[1..] while committed still
   * says 12288, so the file keeps its size but its tail reads as zeroes. */
  restore_base();
  memset(&fs, 0, sizeof(fs));
  CHECK(novusfs_mount(&fs, &dev) == 0);
  ino = novusfs_creat(&fs, fs.sb.root_inode, "f");
  CHECK(ino != 0u);
  CHECK(novusfs_write(&fs, ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
  backup_fired = 0u;
  fail_backup_once = 1u;
  CHECK(novusfs_replace_tail(&fs, ino, 0, data, 4096u) != 0);
  fail_backup_once = 0u;
  CHECK(backup_fired == 1u);
  {
    UINT64 size = 0;

    CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
    CHECK(size == FILE_LEN);
    CHECK(file_matches(ino));
  }
  novusfs_unmount(&fs);
  memset(&fs, 0, sizeof(fs));
  CHECK(novusfs_mount(&fs, &dev) == 0);
  {
    UINT64 size = 0;

    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "f") == ino);
    CHECK(novusfs_stat(&fs, ino, &size, NULL) == 0);
    CHECK(size == FILE_LEN);
    CHECK(file_matches(ino));
  }
  novusfs_unmount(&fs);

  /* Pass 6: rename() over an existing file, failing each device write in
   * turn. The old implementation removed the destination entry, committed,
   * and freed the victim before inserting the new name: a failure while
   * inserting the new name returned -1 after the destination file had
   * already vanished. After every failed write the destination name must
   * still resolve to either its original inode (nothing committed) or the
   * source inode (commit outlived the error report); it must never be gone. */
  {
    UINT32 src_ino, dst_ino;
    UINT64 writes_for_rename = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    src_ino = novusfs_creat(&fs, fs.sb.root_inode, "src");
    CHECK(src_ino != 0u);
    CHECK(novusfs_write(&fs, src_ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
    dst_ino = novusfs_creat(&fs, fs.sb.root_inode, "dst");
    CHECK(dst_ino != 0u);
    {
      UINT8 other[FILE_LEN];

      pattern(other, FILE_LEN, 9u);
      CHECK(novusfs_write(&fs, dst_ino, 0, other, FILE_LEN) ==
            (INT64)FILE_LEN);
    }
    novusfs_unmount(&fs);
    memcpy(scenario, medium, sizeof(scenario));

    /* Clean run first: count the writes a successful replacement issues. */
    memcpy(medium, scenario, sizeof(medium));
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_rename(&fs, fs.sb.root_inode, "src", fs.sb.root_inode,
                         "dst") == 0);
    writes_for_rename = write_no;
    novusfs_unmount(&fs);
    CHECK(writes_for_rename >= 4u);
    fprintf(stderr, "[rename] a clean same-dir replacement issues %d writes\n",
            (int)writes_for_rename);

    for (UINT64 k = 1u; k <= writes_for_rename; k++) {
      int rc;
      UINT32 s, d;
      int ok = 1;

      memcpy(medium, scenario, sizeof(medium));
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = novusfs_rename(&fs, fs.sb.root_inode, "src", fs.sb.root_inode,
                          "dst");
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      s = novusfs_dir_lookup(&fs, fs.sb.root_inode, "src");
      d = novusfs_dir_lookup(&fs, fs.sb.root_inode, "dst");
      if (rc == 0) {
        ok = (s == 0u && d == src_ino && content_matches(src_ino, 5u));
      } else if (s == 0u && d == src_ino && content_matches(src_ino, 5u)) {
        /* A post-publish write failed: the rename is committed even though
         * the call reported an error. Nothing may be lost. */
        committed_fail++;
      } else {
        ok = (s == src_ino && d == dst_ino &&
              content_matches(src_ino, 5u) &&
              content_matches(dst_ino, 9u));
      }
      if (!ok) {
        violations++;
        fprintf(stderr,
                "[rename-k=%d] rc=%d src_name=%u dst_name=%u (src=%u dst=%u)\n",
                (int)k, rc, s, d, src_ino, dst_ino);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[RENAME-FAIL] same-dir trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_rename, violations, committed_fail);
  }

  /* Pass 7: the same replacement across two directories. Old and new
   * directory blocks both change in one transaction, and a failure in the
   * second directory must not delete the destination either. */
  {
    UINT32 d1_ino, d2_ino, src_ino, dst_ino;
    UINT64 writes_for_rename = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    d1_ino = novusfs_mkdir(&fs, fs.sb.root_inode, "d1");
    d2_ino = novusfs_mkdir(&fs, fs.sb.root_inode, "d2");
    CHECK(d1_ino != 0u && d2_ino != 0u);
    src_ino = novusfs_creat(&fs, d1_ino, "src");
    dst_ino = novusfs_creat(&fs, d2_ino, "dst");
    CHECK(src_ino != 0u && dst_ino != 0u);
    CHECK(novusfs_write(&fs, src_ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
    {
      UINT8 other[FILE_LEN];

      pattern(other, FILE_LEN, 9u);
      CHECK(novusfs_write(&fs, dst_ino, 0, other, FILE_LEN) ==
            (INT64)FILE_LEN);
    }
    novusfs_unmount(&fs);
    memcpy(scenario, medium, sizeof(scenario));

    memcpy(medium, scenario, sizeof(medium));
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_rename(&fs, d1_ino, "src", d2_ino, "dst") == 0);
    writes_for_rename = write_no;
    novusfs_unmount(&fs);
    CHECK(writes_for_rename >= 4u);
    fprintf(stderr, "[rename] a clean cross-dir replacement issues %d writes\n",
            (int)writes_for_rename);

    for (UINT64 k = 1u; k <= writes_for_rename; k++) {
      int rc;
      UINT32 s, d;
      int ok = 1;

      memcpy(medium, scenario, sizeof(medium));
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = novusfs_rename(&fs, d1_ino, "src", d2_ino, "dst");
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      s = novusfs_dir_lookup(&fs, d1_ino, "src");
      d = novusfs_dir_lookup(&fs, d2_ino, "dst");
      if (rc == 0) {
        ok = (s == 0u && d == src_ino && content_matches(src_ino, 5u));
      } else if (s == 0u && d == src_ino && content_matches(src_ino, 5u)) {
        committed_fail++;
      } else {
        ok = (s == src_ino && d == dst_ino &&
              content_matches(src_ino, 5u) &&
              content_matches(dst_ino, 9u));
      }
      if (!ok) {
        violations++;
        fprintf(stderr,
                "[rename-x-k=%d] rc=%d old_name=%u new_name=%u (src=%u dst=%u)\n",
                (int)k, rc, s, d, src_ino, dst_ino);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[RENAME-FAIL] cross-dir trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_rename, violations, committed_fail);
  }

  /* Pass 8: mkdir() over the existing root, failing each device write.
   * A rejected mkdir must burn neither the inode nor the directory block it
   * allocated, and a committed one must leave one complete directory with
   * its parent's link count raised by exactly one. */
  {
    UINT64 writes_for_mkdir = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;
    UINT32 base_used;
    UINT64 base_free;
    UINT32 base_parent_links;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    base_used = medium_used_inodes();
    base_free = novusfs_balloc_free_count(&fs);
    {
      novusfs_inode_t root;

      CHECK(novusfs_inode_read(&fs, fs.sb.root_inode, &root) == 0);
      base_parent_links = root.nlinks;
    }
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_mkdir(&fs, fs.sb.root_inode, "d") != 0u);
    writes_for_mkdir = write_no;
    novusfs_unmount(&fs);
    CHECK(writes_for_mkdir >= 4u);
    fprintf(stderr, "[mkdir] a clean mkdir issues %d writes\n",
            (int)writes_for_mkdir);

    for (UINT64 k = 1u; k <= writes_for_mkdir; k++) {
      UINT32 rc, d_ino;
      int ok = 1;

      restore_base();
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = novusfs_mkdir(&fs, fs.sb.root_inode, "d");
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      d_ino = novusfs_dir_lookup(&fs, fs.sb.root_inode, "d");
      if (d_ino != 0u) {
        novusfs_inode_t in, root;

        if (rc == 0u) {
          committed_fail++;
        }
        ok = (novusfs_inode_read(&fs, d_ino, &in) == 0 &&
              in.mode == NOVUSFS_IDIR && in.nlinks == 2u &&
              in.blocks == 1u &&
              novusfs_inode_read(&fs, fs.sb.root_inode, &root) == 0 &&
              root.nlinks == base_parent_links + 1u &&
              medium_used_inodes() == base_used + 1u &&
              novusfs_balloc_free_count(&fs) == base_free - in.blocks);
      } else {
        novusfs_inode_t root;

        ok = (rc == 0u &&
              medium_used_inodes() == base_used &&
              novusfs_balloc_free_count(&fs) == base_free &&
              novusfs_inode_read(&fs, fs.sb.root_inode, &root) == 0 &&
              root.nlinks == base_parent_links);
      }
      if (!ok) {
        violations++;
        fprintf(stderr,
                "[mkdir-k=%d] rc=%u name=%u used=%u/%u free=%llu/%llu\n",
                (int)k, rc, d_ino, medium_used_inodes(), base_used,
                (unsigned long long)novusfs_balloc_free_count(&fs),
                (unsigned long long)base_free);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[MKDIR-FAIL] trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_mkdir, violations, committed_fail);
  }

  /* Pass 9: creat() over the same failpoints. The inode is written in-use
   * before its name is committed, so every rejected create must hand that
   * slot back instead of leaking one per failed create. */
  {
    UINT64 writes_for_creat = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;
    UINT32 base_used;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    base_used = medium_used_inodes();
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_creat(&fs, fs.sb.root_inode, "f") != 0u);
    writes_for_creat = write_no;
    novusfs_unmount(&fs);
    CHECK(writes_for_creat >= 3u);
    fprintf(stderr, "[creat] a clean creat issues %d writes\n",
            (int)writes_for_creat);

    for (UINT64 k = 1u; k <= writes_for_creat; k++) {
      UINT32 rc, f_ino;
      int ok = 1;

      restore_base();
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = novusfs_creat(&fs, fs.sb.root_inode, "f");
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      f_ino = novusfs_dir_lookup(&fs, fs.sb.root_inode, "f");
      if (f_ino != 0u) {
        novusfs_inode_t in;

        if (rc == 0u) {
          committed_fail++;
        }
        ok = (novusfs_inode_read(&fs, f_ino, &in) == 0 &&
              in.mode == NOVUSFS_IFILE && in.nlinks == 1u &&
              in.size == 0u && in.blocks == 0u &&
              medium_used_inodes() == base_used + 1u);
      } else {
        ok = (rc == 0u && medium_used_inodes() == base_used);
      }
      if (!ok) {
        violations++;
        fprintf(stderr, "[creat-k=%d] rc=%u name=%u used=%u/%u\n",
                (int)k, rc, f_ino, medium_used_inodes(), base_used);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[CREAT-FAIL] trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_creat, violations, committed_fail);
  }

  /* Pass 10: moving a directory across two parents is one rename, but it
   * touches four pieces of state: the old parent's entry, the new parent's
   * entry, the moved directory's ".." record and both parents' link counts.
   * Failing any device write in the middle must leave either the whole
   * original tree or the whole moved tree - never a directory reachable from
   * both parents, or one whose ".." and parent nlinks still name the old
   * parent after its entry moved. */
  {
    UINT32 d1_ino, d2_ino, sub_ino, file_ino;
    UINT64 writes_for_move = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;
    UINT32 base_d1_links, base_d2_links;
    UINT64 base_free;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    d1_ino = novusfs_mkdir(&fs, fs.sb.root_inode, "d1");
    d2_ino = novusfs_mkdir(&fs, fs.sb.root_inode, "d2");
    CHECK(d1_ino != 0u && d2_ino != 0u);
    sub_ino = novusfs_mkdir(&fs, d1_ino, "sub");
    CHECK(sub_ino != 0u);
    file_ino = novusfs_creat(&fs, sub_ino, "f");
    CHECK(file_ino != 0u);
    CHECK(novusfs_write(&fs, file_ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
    {
      novusfs_inode_t in;

      CHECK(novusfs_inode_read(&fs, d1_ino, &in) == 0);
      base_d1_links = in.nlinks;
      CHECK(novusfs_inode_read(&fs, d2_ino, &in) == 0);
      base_d2_links = in.nlinks;
    }
    base_free = novusfs_balloc_free_count(&fs);
    novusfs_unmount(&fs);
    memcpy(scenario, medium, sizeof(scenario));

    memcpy(medium, scenario, sizeof(medium));
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_rename(&fs, d1_ino, "sub", d2_ino, "moved") == 0);
    writes_for_move = write_no;
    CHECK(novusfs_dir_lookup(&fs, d1_ino, "sub") == 0u);
    CHECK(novusfs_dir_lookup(&fs, d2_ino, "moved") == sub_ino);
    CHECK(novusfs_dir_lookup(&fs, sub_ino, "..") == d2_ino);
    novusfs_unmount(&fs);
    CHECK(writes_for_move >= 4u);
    fprintf(stderr,
            "[rename-dir] a clean cross-dir directory move issues %d writes\n",
            (int)writes_for_move);

    for (UINT64 k = 1u; k <= writes_for_move; k++) {
      int rc;
      UINT32 old_name, new_name, dotdot;
      novusfs_inode_t in1, in2;
      UINT32 s1 = 0u, s2 = 0u;
      int ok = 1;

      memcpy(medium, scenario, sizeof(medium));
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = novusfs_rename(&fs, d1_ino, "sub", d2_ino, "moved");
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      old_name = novusfs_dir_lookup(&fs, d1_ino, "sub");
      new_name = novusfs_dir_lookup(&fs, d2_ino, "moved");
      dotdot = novusfs_dir_lookup(&fs, sub_ino, "..");
      CHECK(novusfs_inode_read(&fs, d1_ino, &in1) == 0);
      CHECK(novusfs_inode_read(&fs, d2_ino, &in2) == 0);
      s1 = in1.nlinks;
      s2 = in2.nlinks;
      if (old_name == 0u && new_name == sub_ino) {
        /* Fully moved: the rename may report failure after its commit. */
        if (rc == 0) {
          committed_fail++;
        }
        ok = (dotdot == d2_ino && s1 + 1u == base_d1_links &&
              s2 == base_d2_links + 1u &&
              novusfs_dir_lookup(&fs, sub_ino, "f") == file_ino &&
              content_matches(file_ino, 5u) &&
              novusfs_balloc_free_count(&fs) == base_free);
      } else {
        ok = (rc != 0 && old_name == sub_ino && new_name == 0u &&
              dotdot == d1_ino && s1 == base_d1_links &&
              s2 == base_d2_links &&
              novusfs_dir_lookup(&fs, sub_ino, "f") == file_ino &&
              content_matches(file_ino, 5u) &&
              novusfs_balloc_free_count(&fs) == base_free);
      }
      if (!ok) {
        violations++;
        fprintf(stderr,
                "[rename-dir-k=%d] rc=%d old=%u new=%u ..=%u links=%u/%u "
                "(want old %u or new %u; base %u/%u) free=%llu/%llu\n",
                (int)k, rc, old_name, new_name, dotdot, s1, s2,
                base_d1_links - 1u, base_d2_links + 1u,
                base_d1_links, base_d2_links,
                (unsigned long long)novusfs_balloc_free_count(&fs),
                (unsigned long long)base_free);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[RENAME-DIR-FAIL] trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_move, violations, committed_fail);
  }

  /* Pass 11: replacing an existing destination also has to retire the old
   * inode and give its blocks back in the same commit. The old code freed
   * them after the directory swap committed; a device failure in that tail
   * left the victim inode in-use (or pointing at blocks already handed to
   * the allocator), a leak that a remount cannot repair. */
  {
    UINT32 src_ino, dst_ino;
    UINT64 writes_for_swap = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;
    UINT32 base_used;
    UINT64 base_free;
    UINT64 victim_blocks;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    src_ino = novusfs_creat(&fs, fs.sb.root_inode, "src");
    dst_ino = novusfs_creat(&fs, fs.sb.root_inode, "dst");
    CHECK(src_ino != 0u && dst_ino != 0u);
    CHECK(novusfs_write(&fs, src_ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
    {
      UINT8 other[FILE_LEN];

      pattern(other, FILE_LEN, 9u);
      CHECK(novusfs_write(&fs, dst_ino, 0, other, FILE_LEN) ==
            (INT64)FILE_LEN);
    }
    {
      novusfs_inode_t vin;

      CHECK(novusfs_inode_read(&fs, dst_ino, &vin) == 0);
      victim_blocks = (UINT64)vin.blocks;
    }
    base_used = medium_used_inodes();
    base_free = novusfs_balloc_free_count(&fs);
    novusfs_unmount(&fs);
    memcpy(scenario, medium, sizeof(scenario));

    memcpy(medium, scenario, sizeof(medium));
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_rename(&fs, fs.sb.root_inode, "src", fs.sb.root_inode,
                         "dst") == 0);
    writes_for_swap = write_no;
    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "src") == 0u);
    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "dst") == src_ino);
    CHECK(medium_used_inodes() == base_used - 1u);
    CHECK(novusfs_balloc_free_count(&fs) == base_free + victim_blocks);
    novusfs_unmount(&fs);
    CHECK(writes_for_swap >= 4u);
    fprintf(stderr,
            "[rename-swap] a clean replacing rename issues %d writes "
            "(victim blocks %llu)\n", (int)writes_for_swap,
            (unsigned long long)victim_blocks);

    for (UINT64 k = 1u; k <= writes_for_swap; k++) {
      int rc;
      UINT32 src_name, dst_name;
      UINT32 used;
      UINT64 free_left;
      novusfs_inode_t vin;
      int victim_free;
      int ok = 1;

      memcpy(medium, scenario, sizeof(medium));
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = novusfs_rename(&fs, fs.sb.root_inode, "src", fs.sb.root_inode,
                          "dst");
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      src_name = novusfs_dir_lookup(&fs, fs.sb.root_inode, "src");
      dst_name = novusfs_dir_lookup(&fs, fs.sb.root_inode, "dst");
      used = medium_used_inodes();
      free_left = novusfs_balloc_free_count(&fs);
      victim_free = (novusfs_inode_read(&fs, dst_ino, &vin) == 0 &&
                     vin.mode == NOVUSFS_IFREE);
      if (src_name == 0u && dst_name == src_ino) {
        if (rc == 0) {
          committed_fail++;
        }
        ok = (content_matches(src_ino, 5u) && victim_free &&
              used == base_used - 1u &&
              free_left == base_free + victim_blocks &&
              pointers_all_allocated(&vin) == 1);
      } else {
        ok = (rc != 0 && src_name == src_ino && dst_name == dst_ino &&
              content_matches(src_ino, 5u) && content_matches(dst_ino, 9u) &&
              !victim_free && used == base_used && free_left == base_free);
      }
      if (!ok) {
        violations++;
        fprintf(stderr,
                "[rename-swap-k=%d] rc=%d old=%u new=%u used=%u/%u free=%llu/%llu victim_free=%d\n",
                (int)k, rc, src_name, dst_name, used, base_used - 1u,
                (unsigned long long)free_left,
                (unsigned long long)(base_free + victim_blocks), victim_free);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[RENAME-SWAP-FAIL] trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_swap, violations, committed_fail);
  }

  /* Pass 12: a same-directory rename onto a free name is one name swap, but
   * it used to be two commits: add the new name first, then remove the old
   * one. Failing the second commit left one inode reachable under both names
   * with rename returning failure. Every failpoint must leave either the
   * single old name or the single new name, never both and never neither. */
  {
    UINT32 src_ino;
    UINT64 writes_for_move = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;
    UINT32 base_used;
    UINT64 base_free;

    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    src_ino = novusfs_creat(&fs, fs.sb.root_inode, "src");
    CHECK(src_ino != 0u);
    CHECK(novusfs_write(&fs, src_ino, 0, data, FILE_LEN) == (INT64)FILE_LEN);
    base_used = medium_used_inodes();
    base_free = novusfs_balloc_free_count(&fs);
    novusfs_unmount(&fs);
    memcpy(scenario, medium, sizeof(scenario));

    memcpy(medium, scenario, sizeof(medium));
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_rename(&fs, fs.sb.root_inode, "src", fs.sb.root_inode,
                         "moved") == 0);
    writes_for_move = write_no;
    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "src") == 0u);
    CHECK(novusfs_dir_lookup(&fs, fs.sb.root_inode, "moved") == src_ino);
    CHECK(content_matches(src_ino, 5u));
    novusfs_unmount(&fs);
    CHECK(writes_for_move >= 4u);
    fprintf(stderr,
            "[rename-same] a clean same-dir free-name move issues %d writes\n",
            (int)writes_for_move);

    for (UINT64 k = 1u; k <= writes_for_move; k++) {
      int rc;
      UINT32 old_name, new_name;
      int ok = 1;

      memcpy(medium, scenario, sizeof(medium));
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = novusfs_rename(&fs, fs.sb.root_inode, "src", fs.sb.root_inode,
                          "moved");
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      old_name = novusfs_dir_lookup(&fs, fs.sb.root_inode, "src");
      new_name = novusfs_dir_lookup(&fs, fs.sb.root_inode, "moved");
      if (old_name == 0u && new_name == src_ino) {
        if (rc == 0) {
          committed_fail++;
        }
        ok = (content_matches(src_ino, 5u) &&
              medium_used_inodes() == base_used &&
              novusfs_balloc_free_count(&fs) == base_free);
      } else {
        ok = (rc != 0 && old_name == src_ino && new_name == 0u &&
              content_matches(src_ino, 5u) &&
              medium_used_inodes() == base_used &&
              novusfs_balloc_free_count(&fs) == base_free);
      }
      if (!ok) {
        violations++;
        fprintf(stderr,
                "[rename-same-k=%d] rc=%d old=%u new=%u used=%u/%u free=%llu/%llu\n",
                (int)k, rc, old_name, new_name, medium_used_inodes(), base_used,
                (unsigned long long)novusfs_balloc_free_count(&fs),
                (unsigned long long)base_free);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[RENAME-SAME-FAIL] trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_move, violations, committed_fail);
  }

  /* Pass 13: a shorter replace_tail on a file that has spilled into the
   * single-indirect block trims the tail of that level block through
   * novusfs_inode_trim(), which wrote the block straight to the medium while
   * the surrounding transaction was still open. If any later write of the
   * transaction fails (or the inode write itself does), the old inode and
   * old size survive but the indirect block on disk has already lost its
   * tail pointers: the tail reads as zeros and its blocks stay marked used
   * with nothing naming them. Every failpoint must leave either the full
   * 9-block file intact or a clean 8-block file whose freed block is no
   * longer mapped and is back in the bitmap. */
  {
    const UINT32 NEW_BLOCKS = SHORT_NEW_BLOCKS;
    const UINT32 BIG_LEN = SHORT_LEN;
    const UINT32 NEW_LEN = SHORT_NEW_LEN;
    static UINT8 big[SHORT_LEN];
    static UINT8 big_back[SHORT_LEN];
    static UINT8 big_scenario[BLOCKS][NOVUSFS_BLOCK_SIZE];
    UINT32 shrink_ino;
    UINT64 writes_for_shrink = 0;
    UINT32 violations = 0;
    UINT32 committed_fail = 0;
    UINT64 base_free;

    for (UINT32 i = 0; i < BIG_LEN; i++) {
      big[i] = (UINT8)((i * 29u + (i >> 5) + 9u) & 0xFFu);
    }
    restore_base();
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    shrink_ino = novusfs_creat(&fs, fs.sb.root_inode, "shrink");
    CHECK(shrink_ino != 0u);
    CHECK(novusfs_write(&fs, shrink_ino, 0, big, BIG_LEN) == (INT64)BIG_LEN);
    CHECK(novusfs_inode_read(&fs, shrink_ino, &in) == 0);
    CHECK(in.iblk != 0u);
    base_free = novusfs_balloc_free_count(&fs);
    novusfs_unmount(&fs);
    memcpy(big_scenario, medium, sizeof(big_scenario));

    memcpy(medium, big_scenario, sizeof(medium));
    memset(&fs, 0, sizeof(fs));
    CHECK(novusfs_mount(&fs, &dev) == 0);
    write_no = 0;
    fail_at = 0;
    CHECK(novusfs_replace_tail(&fs, shrink_ino, 0, big, NEW_LEN) == (INT64)NEW_LEN);
    writes_for_shrink = write_no;
    {
      UINT64 size = 0;
      CHECK(novusfs_stat(&fs, shrink_ino, &size, NULL) == 0);
      CHECK(size == NEW_LEN);
      CHECK(novusfs_inode_read(&fs, shrink_ino, &in) == 0);
      CHECK(novusfs_inode_bmap(&fs, &in, NEW_BLOCKS, 0) == 0u);
      CHECK(novusfs_balloc_free_count(&fs) == base_free + 1u);
    }
    memset(big_back, 0, sizeof(big_back));
    CHECK(novusfs_read(&fs, shrink_ino, 0, big_back, NEW_LEN) == (INT64)NEW_LEN);
    CHECK(memcmp(big_back, big, NEW_LEN) == 0);
    novusfs_unmount(&fs);
    fprintf(stderr,
            "[shorten-ind] a clean 9->8 block replace_tail issues %d writes\n",
            (int)writes_for_shrink);

    for (UINT64 k = 1u; k <= writes_for_shrink; k++) {
      int rc;
      int ok = 1;
      UINT64 size = 0;

      memcpy(medium, big_scenario, sizeof(medium));
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      write_no = 0;
      fail_fired = 0u;
      fail_at = k;
      rc = (int)novusfs_replace_tail(&fs, shrink_ino, 0, big, NEW_LEN);
      fail_at = 0u;
      CHECK(fail_fired == 1u);
      novusfs_unmount(&fs);
      memset(&fs, 0, sizeof(fs));
      CHECK(novusfs_mount(&fs, &dev) == 0);
      CHECK(novusfs_stat(&fs, shrink_ino, &size, NULL) == 0);
      CHECK(novusfs_inode_read(&fs, shrink_ino, &in) == 0);
      memset(big_back, 0, sizeof(big_back));
      if (size == NEW_LEN) {
        if (rc >= 0 && rc != (int)NEW_LEN) {
          /* Partial success is not allowed for one transaction. */
          ok = 0;
        } else {
          if (rc < 0) {
            committed_fail++;
          }
          ok = (novusfs_read(&fs, shrink_ino, 0, big_back, NEW_LEN) ==
                    (INT64)NEW_LEN &&
                memcmp(big_back, big, NEW_LEN) == 0 &&
                novusfs_inode_bmap(&fs, &in, NEW_BLOCKS, 0) == 0u &&
                novusfs_balloc_free_count(&fs) == base_free + 1u);
        }
      } else {
        ok = (rc < 0 && size == BIG_LEN &&
              novusfs_read(&fs, shrink_ino, 0, big_back, BIG_LEN) ==
                  (INT64)BIG_LEN &&
              memcmp(big_back, big, BIG_LEN) == 0 &&
              novusfs_balloc_free_count(&fs) == base_free);
      }
      if (!ok) {
        violations++;
        fprintf(stderr,
                "[shorten-ind-k=%d] rc=%d size=%llu map8=%llu free=%llu/%llu\n",
                (int)k, rc, (unsigned long long)size,
                (unsigned long long)novusfs_inode_bmap(&fs, &in, NEW_BLOCKS, 0),
                (unsigned long long)novusfs_balloc_free_count(&fs),
                (unsigned long long)base_free);
      }
      CHECK(ok);
      novusfs_unmount(&fs);
    }
    fprintf(stderr,
            "[SHORTEN-IND-FAIL] trials=%d violations=%u committed_fail=%u\n",
            (int)writes_for_shrink, violations, committed_fail);
  }

  printf("[COMMIT-FAIL] barrier flush failure: truncate rc=-1, remount size=12288\n");
  printf("[COMMIT-FAIL] backup superblock failure: truncate rc=-1, remount size=12288\n");
  printf("[COMMIT-FAIL] failed replace_tail keeps 12288 bytes intact\n");
  printf("[COMMIT-FAIL] %d failpoints: %u reported success, %u reported "
         "failure\n", (int)writes_for_truncate, success_calls, failed_calls);
  printf("[COMMIT-FAIL-TEST] %u checks, %u failures\n", checks, failures);
  return failures == 0 ? 0 : 1;
}
