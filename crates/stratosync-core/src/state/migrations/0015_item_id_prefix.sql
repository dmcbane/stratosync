-- Migration 0015: remove the drive from OneDrive item ids.
--
-- The full listing in beta.28 stored them as rclone writes them, `drive#item`.
-- The change feed says just `item`, so renames and deletions elsewhere no
-- longer matched any row. List those mounts again for what was missed.
BEGIN IMMEDIATE;

UPDATE mounts SET full_listing_due = 1
 WHERE id IN (SELECT mount_id FROM file_index WHERE instr(remote_item_id, '#') > 0);

-- If another row has the short id already, that one is newer.
UPDATE OR IGNORE file_index
   SET remote_item_id = substr(remote_item_id, instr(remote_item_id, '#') + 1)
 WHERE instr(remote_item_id, '#') > 0;
UPDATE file_index SET remote_item_id = NULL WHERE instr(remote_item_id, '#') > 0;

COMMIT;
