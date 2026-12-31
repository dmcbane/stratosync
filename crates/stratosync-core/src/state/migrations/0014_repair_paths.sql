-- Migration 0014: make every remote_path fit the folder the row is in.
--
-- Older versions could rename a folder without changing the paths of what is
-- in it. Such a row can't be downloaded, and it blocks the correct one: a
-- full listing finds the new path unknown and the name in that folder taken.
--
-- The tree (parent_inode, name) is what the user sees and is unique, so the
-- paths built from it are too. Conflict files have another path on purpose.
BEGIN IMMEDIATE;

CREATE TEMP TABLE right_path AS
WITH RECURSIVE tree(inode, path) AS (
    SELECT f.inode, f.name FROM file_index f
      JOIN file_index root ON root.inode = f.parent_inode
     WHERE root.parent_inode IS NULL AND root.remote_path = '/'
    UNION ALL
    SELECT f.inode, tree.path || '/' || f.name
      FROM file_index f JOIN tree ON f.parent_inode = tree.inode
)
SELECT f.inode, tree.path FROM tree JOIN file_index f USING (inode)
 WHERE f.remote_path != tree.path
   AND f.status != 'conflict'
   AND substr(f.remote_path, 1, 22) != '.stratosync-conflicts/';

-- Out of the way first: one row may hold the path another one needs.
UPDATE file_index SET remote_path = char(0) || inode
 WHERE inode IN (SELECT inode FROM right_path);
UPDATE file_index SET remote_path = (SELECT path FROM right_path r WHERE r.inode = file_index.inode)
 WHERE inode IN (SELECT inode FROM right_path);

DROP TABLE right_path;
COMMIT;
