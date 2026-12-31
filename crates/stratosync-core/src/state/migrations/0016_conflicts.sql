-- Migration 0016: conflicts that wait for the user's decision.
--
-- A file in `file_index` with status `conflict` AND a cache_path is waiting:
-- the local copy is the user's version, the cloud has another one. (Without a
-- cache_path it is a conflict copy that only exists in the cloud.)
--
-- A conflict belongs to a name. When the waiting file is deleted or renamed
-- away, the row stays for a few seconds without an inode: programs that save
-- by delete-and-create or rename put a new file there, which takes it over.
CREATE TABLE conflicts (
    id           INTEGER PRIMARY KEY,
    mount_id     INTEGER NOT NULL REFERENCES mounts(id),
    inode        INTEGER UNIQUE REFERENCES file_index(inode) ON DELETE CASCADE,

    -- Only while there is no file at that name.
    parent_inode INTEGER REFERENCES file_index(inode) ON DELETE CASCADE,
    name         TEXT,
    detached_at  INTEGER,
    deleted      INTEGER NOT NULL DEFAULT 0,  -- 1: by a delete, 0: by a rename
    base_hash    TEXT,                        -- base version, handed on
    base_size    INTEGER,

    -- The cloud version the user was told about, as `stat` reports it.
    remote_etag  TEXT,
    remote_size  INTEGER NOT NULL DEFAULT 0,
    remote_mtime INTEGER NOT NULL DEFAULT 0,
    remote_gone  INTEGER NOT NULL DEFAULT 0,

    -- Safety copy in .stratosync-conflicts/. Up to date if copied = edits.
    copy_path    TEXT    NOT NULL,
    edits        INTEGER NOT NULL DEFAULT 1,
    copied       INTEGER,

    detected_at  INTEGER NOT NULL DEFAULT (unixepoch()),
    asked_at     INTEGER,                     -- NULL: the user must be told
    recheck      INTEGER NOT NULL DEFAULT 0,  -- 1: the cloud reported a change

    CHECK ((inode IS NULL) = (parent_inode IS NOT NULL AND name IS NOT NULL))
);
CREATE UNIQUE INDEX idx_conflicts_name ON conflicts(parent_inode, name) WHERE inode IS NULL;

-- Safety copies nobody needs any more, and when to delete them.
CREATE TABLE expiring_copies (
    mount_id  INTEGER NOT NULL REFERENCES mounts(id),
    path      TEXT    NOT NULL,
    delete_at INTEGER NOT NULL,
    PRIMARY KEY (mount_id, path)
);

-- However a conflict ends, its copy is not forgotten.
CREATE TRIGGER conflicts_copy_expires AFTER DELETE ON conflicts
BEGIN
    INSERT OR REPLACE INTO expiring_copies (mount_id, path, delete_at)
    VALUES (OLD.mount_id, OLD.copy_path, unixepoch() + 30 * 86400);
END;
