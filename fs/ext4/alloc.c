/**
 * Novus OS - ext4 allocation (M12).
 *
 * The free space of a block group is described by two bitmaps: one bit
 * per block and one bit per inode. The driver keeps the free counters in
 * the group descriptors and the superblock in step with them.
 *
 * FLEX_BG only changes where a flex group's bitmaps and inode tables may
 * live; each block group still owns its own block bitmap and its own inode
 * bitmap (a 4 KiB bitmap has exactly blocks_per_group bits, enough for one
 * group, not eight). The allocator therefore always indexes fs->groups[g]
 * and treats bit i of that group's bitmap as block/inode i of group g.
 */

#include "kernel.h"
#include "blkdev.h"
#include "ext4.h"
#include "ext4_int.h"
#include "ext4_le.h"

int ext4_sb_store(ext4_fs_t *fs);
UINT8 *ext4_bitmap_buffer(void);

/* First physical block and number of bitmap bits that belong to group g.
 * The last group may be short; the bitmap also cannot describe more than
 * block_size * 8 bits. */
static UINT64 group_first_block(const ext4_fs_t *fs, UINT32 g) {
  return (UINT64)fs->first_data_block +
         (UINT64)g * (UINT64)fs->blocks_per_group;
}

static UINT32 group_block_bits(const ext4_fs_t *fs, UINT32 g) {
  UINT64 base = group_first_block(fs, g);
  UINT64 left;
  UINT64 max_bits = (UINT64)fs->block_size * 8u;

  if (base >= fs->blocks_count) {
    return 0;
  }
  left = fs->blocks_count - base;
  if (left > (UINT64)fs->blocks_per_group) {
    left = (UINT64)fs->blocks_per_group;
  }
  if (left > max_bits) {
    left = max_bits;
  }
  return (UINT32)left;
}

/* One line naming the bitmap the caller refused, so a serial log says which
 * half of which group disagreed with its descriptor. */
static void bitmap_refused(UINT32 group, int inode_bitmap, const char *verb) {
  kputs("[EXT4] ");
  kputs((inode_bitmap != 0) ? "inode" : "block");
  kputs(" bitmap checksum mismatch in group ");
  kputs_dec(group);
  kputs("; ");
  kputs(verb);
  kputs("\n");
}

/* Undo a bitmap edit whose descriptor or superblock write failed.
 *
 * The bitmap block is written first so the bit exists before the descriptor
 * names it, and the descriptor follows carrying the bitmap's new checksum and
 * the free count. A failure on that second write leaves the on-disk bitmap
 * carrying a bit its descriptor never checksummed: on a metadata_csum volume
 * every later alloc or free in the group refuses it as a torn bitmap, so one
 * lost descriptor write turned the whole group unusable. The old counters and
 * the old descriptor checksum only exist in memory, so put the bit back to
 * `old_bit`, restore the copied group descriptor and write the old version of
 * both back. If one of these writes fails too the medium is beyond saving, but
 * the first fault is answered with the state the volume had before it. */
static void undo_bitmap_edit(ext4_fs_t *fs, int inode, UINT32 g,
                             const ext4_group_t *old_group, UINT32 old_free,
                             UINT64 bitmap_blk, UINT8 *bitmap, UINT32 i,
                             int old_bit) {
  if (old_bit != 0) {
    bitmap[i / 8u] |= (UINT8)(1u << (i % 8u));
  } else {
    bitmap[i / 8u] &= (UINT8)~(1u << (i % 8u));
  }
  if (inode != 0) {
    fs->free_inodes = old_free;
  } else {
    fs->free_blocks = old_free;
  }
  fs->groups[g] = *old_group;
  (void)ext4_blk_write(fs, bitmap_blk, bitmap);
  (void)ext4_group_update(fs, g);
}

int ext4_alloc_block(ext4_fs_t *fs, UINT64 *out) {
  UINT8 *bitmap = ext4_bitmap_buffer();
  UINT32 g;

  if (fs == NULL || out == NULL || fs->read_only != 0u) {
    return -1;
  }
  for (g = 0; g < fs->group_count; g++) {
    UINT32 bits = group_block_bits(fs, g);
    UINT64 base;
    UINT64 bitmap_blk;
    UINT32 i;

    if (bits == 0u) {
      continue;
    }
    base = group_first_block(fs, g);
    bitmap_blk = fs->groups[g].block_bitmap;
    if (ext4_blk_read(fs, bitmap_blk, bitmap) != 0) {
      continue;
    }
    /* The bits are about to be trusted: a torn bitmap reads as an ordinary
     * one and the first clear bit it shows may already belong to a file. Skip
     * this group instead of refusing the volume - the next group's bitmap is a
     * different block with its own checksum. */
    if (ext4_csum_bitmap_ok(fs, g, 0, bitmap) == 0) {
      bitmap_refused(g, 0, "refusing to allocate");
      continue;
    }
    for (i = 0; i < bits; i++) {
      UINT64 blk;
      ext4_group_t old_group;
      UINT32 old_free;

      if ((bitmap[i / 8u] & (UINT8)(1u << (i % 8u))) != 0u) {
        continue; /* already used */
      }
      if (fs->groups[g].free_blocks == 0u) {
        break; /* that group is full even though its bitmap has a clear bit */
      }
      blk = base + i;
      old_group = fs->groups[g];
      old_free = fs->free_blocks;
      bitmap[i / 8u] |= (UINT8)(1u << (i % 8u));
      if (ext4_blk_write(fs, bitmap_blk, bitmap) != 0) {
        bitmap[i / 8u] &= (UINT8)~(1u << (i % 8u));
        return -1;
      }
      ext4_csum_bitmap_store(fs, g, 0, bitmap);
      fs->groups[g].free_blocks--;
      if (fs->free_blocks > 0u) {
        fs->free_blocks--;
      }
      if (ext4_group_update(fs, g) != 0 || ext4_sb_store(fs) != 0) {
        undo_bitmap_edit(fs, 0, g, &old_group, old_free, bitmap_blk, bitmap,
                         i, 0);
        return -1;
      }
      *out = blk;
      return 0;
    }
  }
  return -1;
}

int ext4_free_block(ext4_fs_t *fs, UINT64 blk) {
  UINT8 *bitmap = ext4_bitmap_buffer();
  UINT32 g;
  UINT64 base;
  UINT64 bitmap_blk;
  UINT32 i;

  if (fs == NULL) {
    return -1;
  }
  if (blk < fs->first_data_block || blk >= fs->blocks_count) {
    return -1;
  }
  if (fs->read_only != 0u) {
    return -1; /* journal needs replay: see ext4_mount() */
  }
  g = (UINT32)((blk - fs->first_data_block) / fs->blocks_per_group);
  if (g >= fs->group_count) {
    return -1;
  }
  base = group_first_block(fs, g);
  if (blk < base) {
    return -1;
  }
  i = (UINT32)(blk - base);
  if (i >= fs->blocks_per_group || i >= fs->block_size * 8u) {
    return -1;
  }
  bitmap_blk = fs->groups[g].block_bitmap;
  if (ext4_blk_read(fs, bitmap_blk, bitmap) != 0) {
    return -1;
  }
  /* Clearing a bit in a rectangle of two versions, and then stamping a
   * checksum over the result, makes the mixture permanent: the "freed" block
   * is still referenced by whatever held the newer version of that byte. */
  if (ext4_csum_bitmap_ok(fs, g, 0, bitmap) == 0) {
    bitmap_refused(g, 0, "freeing refused");
    return -1;
  }
  /* A block that is already free is not this caller's to release: paying the
   * free counters a second time lets the allocator hand the same block to two
   * owners, which is the cross-linked shape e2fsck reports as multiply-claimed
   * blocks. The bit is the authority, so refuse and leave the counters alone. */
  if ((bitmap[i / 8u] & (UINT8)(1u << (i % 8u))) == 0u) {
    return -1;
  }
  {
    ext4_group_t old_group = fs->groups[g];
    UINT32       old_free = fs->free_blocks;

    bitmap[i / 8u] &= (UINT8)~(1u << (i % 8u));
    if (ext4_blk_write(fs, bitmap_blk, bitmap) != 0) {
      bitmap[i / 8u] |= (UINT8)(1u << (i % 8u));
      return -1;
    }
    ext4_csum_bitmap_store(fs, g, 0, bitmap);
    fs->groups[g].free_blocks++;
    fs->free_blocks++;
    if (ext4_group_update(fs, g) != 0 || ext4_sb_store(fs) != 0) {
      undo_bitmap_edit(fs, 0, g, &old_group, old_free, bitmap_blk, bitmap, i,
                       1);
      return -1;
    }
  }
  return 0;
}

/* Recount every group's free blocks from its bitmap, bounded by the volume's
 * own block count. ext4_mount() calls this when it had to shrink the volume to
 * the size of the medium: the counters in the superblock and group descriptors
 * were written for the volume the formatter saw, and every bit past the end of
 * the medium is a block that cannot exist. Leaving those counted means the
 * volume reports free space - and a group keeps accepting allocations - for
 * blocks the device does not have. The bitmaps are the authority for what is
 * free, so counting them again under the real end is exact, not a guess.
 * Returns -1 when a bitmap the recount needs cannot be read, leaving the
 * recorded counters alone. */
int ext4_recount_free(ext4_fs_t *fs) {
  UINT8 *bitmap = ext4_bitmap_buffer();
  UINT64 total = 0;
  UINT32 g;

  if (fs == NULL) {
    return -1;
  }
  for (g = 0; g < fs->group_count; g++) {
    UINT32 bits = group_block_bits(fs, g);
    UINT32 j;
    UINT32 free_here = 0;

    if (bits == 0u) {
      fs->groups[g].free_blocks = 0;
      continue;
    }
    if (ext4_blk_read(fs, fs->groups[g].block_bitmap, bitmap) != 0) {
      return -1;
    }
    /* The recount answers "how many blocks are free" out of these bits, and
     * the mount path uses the answer to decide how much room the volume has.
     * A torn bitmap would produce a count that is neither version's. */
    if (ext4_csum_bitmap_ok(fs, g, 0, bitmap) == 0) {
      bitmap_refused(g, 0, "recount refused");
      return -1;
    }
    for (j = 0; j < bits; j++) {
      if ((bitmap[j / 8u] & (UINT8)(1u << (j % 8u))) == 0u) {
        free_here++;
      }
    }
    fs->groups[g].free_blocks = free_here;
    total += free_here;
  }
  /* s_free_blocks_count is a 32-bit field in the superblock; a recount that
   * does not fit is reported as "as many as the field can hold" rather than
   * truncated to a number no reader could make sense of. */
  if (total > 0xFFFFFFFFu) {
    total = 0xFFFFFFFFu;
  }
  fs->free_blocks = (UINT32)total;
  return 0;
}

int ext4_alloc_inode(ext4_fs_t *fs, UINT32 *out) {
  UINT8 *bitmap = ext4_bitmap_buffer();
  UINT32 g;

  if (fs == NULL || out == NULL || fs->read_only != 0u) {
    return -1;
  }
  for (g = 0; g < fs->group_count; g++) {
    UINT64 bitmap_blk;
    UINT64 first_ino;
    UINT64 bits;
    UINT32 i;

    first_ino = (UINT64)g * (UINT64)fs->inodes_per_group + 1u;
    if (first_ino > fs->inodes_count) {
      continue;
    }
    bits = fs->inodes_count - (UINT64)g * (UINT64)fs->inodes_per_group;
    if (bits > (UINT64)fs->inodes_per_group) {
      bits = fs->inodes_per_group;
    }
    if (bits > (UINT64)fs->block_size * 8u) {
      bits = (UINT64)fs->block_size * 8u;
    }
    if (bits == 0u) {
      continue;
    }
    bitmap_blk = fs->groups[g].inode_bitmap;
    if (ext4_blk_read(fs, bitmap_blk, bitmap) != 0) {
      continue;
    }
    /* Same rule as the block bitmap: a mixture of two versions reads as an
     * ordinary bitmap and the first clear bit may name an inode that is in
     * use - handing it to a new file overwrites that file's record. */
    if (ext4_csum_bitmap_ok(fs, g, 1, bitmap) == 0) {
      bitmap_refused(g, 1, "refusing to allocate");
      continue;
    }
    for (i = 0; i < (UINT32)bits; i++) {
      UINT32 ino;
      ext4_group_t old_group;
      UINT32 old_free;

      if ((bitmap[i / 8u] & (UINT8)(1u << (i % 8u))) != 0u) {
        continue;
      }
      ino = (UINT32)(first_ino + i);
      if (ino == 0u || ino > fs->inodes_count) {
        break;
      }
      if (fs->groups[g].free_inodes == 0u) {
        break; /* descriptor says the group is full */
      }
      old_group = fs->groups[g];
      old_free = fs->free_inodes;
      bitmap[i / 8u] |= (UINT8)(1u << (i % 8u));
      if (ext4_blk_write(fs, bitmap_blk, bitmap) != 0) {
        bitmap[i / 8u] &= (UINT8)~(1u << (i % 8u));
        return -1;
      }
      ext4_csum_bitmap_store(fs, g, 1, bitmap);
      {
        UINT32 idx = i % fs->inodes_per_group;
        UINT32 unused = fs->inodes_per_group - 1u - idx;

        if (fs->groups[g].itable_unused > unused) {
          fs->groups[g].itable_unused = unused;
        }
      }
      fs->groups[g].free_inodes--;
      if (fs->free_inodes > 0u) {
        fs->free_inodes--;
      }
      if (ext4_group_update(fs, g) != 0 || ext4_sb_store(fs) != 0) {
        undo_bitmap_edit(fs, 1, g, &old_group, old_free, bitmap_blk, bitmap,
                         i, 0);
        return -1;
      }
      *out = ino;
      return 0;
    }
  }
  return -1;
}

int ext4_free_inode(ext4_fs_t *fs, UINT32 ino) {
  UINT8 *bitmap = ext4_bitmap_buffer();
  UINT32 g;
  UINT64 first_ino;
  UINT32 i;

  if (ino == 0u) {
    return -1;
  }
  if (fs == NULL) {
    return -1;
  }
  if (fs->read_only != 0u) {
    return -1; /* journal needs replay: see ext4_mount() */
  }
  if (ino > fs->inodes_count) {
    return -1;
  }
  g = (ino - 1u) / fs->inodes_per_group;
  if (g >= fs->group_count) {
    return -1;
  }
  first_ino = (UINT64)g * (UINT64)fs->inodes_per_group + 1u;
  if (ino < first_ino) {
    return -1;
  }
  i = (UINT32)(ino - first_ino);
  if (i >= fs->inodes_per_group || i >= fs->block_size * 8u) {
    return -1;
  }
  if (ext4_blk_read(fs, fs->groups[g].inode_bitmap, bitmap) != 0) {
    return -1;
  }
  if (ext4_csum_bitmap_ok(fs, g, 1, bitmap) == 0) {
    bitmap_refused(g, 1, "freeing refused");
    return -1;
  }
  /* Same rule as ext4_free_block(): an inode bit that is already clear is not
   * released a second time, or one inode number ends up owned by two names. */
  if ((bitmap[i / 8u] & (UINT8)(1u << (i % 8u))) == 0u) {
    return -1;
  }
  {
    ext4_group_t old_group = fs->groups[g];
    UINT32       old_free = fs->free_inodes;

    bitmap[i / 8u] &= (UINT8)~(1u << (i % 8u));
    if (ext4_blk_write(fs, fs->groups[g].inode_bitmap, bitmap) != 0) {
      bitmap[i / 8u] |= (UINT8)(1u << (i % 8u));
      return -1;
    }
    ext4_csum_bitmap_store(fs, g, 1, bitmap);
    fs->groups[g].free_inodes++;
    fs->free_inodes++;
    if (ext4_group_update(fs, g) != 0 || ext4_sb_store(fs) != 0) {
      undo_bitmap_edit(fs, 1, g, &old_group, old_free,
                       fs->groups[g].inode_bitmap, bitmap, i, 1);
      return -1;
    }
  }
  return 0;
}