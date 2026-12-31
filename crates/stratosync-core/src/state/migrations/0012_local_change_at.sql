-- Migration 0012: when did we last change this row ourselves, or confirm it
-- by listing its folder?
--
-- A full listing takes a while. A file uploaded, created or renamed after
-- the listing started is missing from it, and the poller took that for a
-- deletion in the cloud: it dropped the row and the local copy.
ALTER TABLE file_index ADD COLUMN local_change_at INTEGER NOT NULL DEFAULT 0;

-- Looked up whenever a file gets a place in the cache.
CREATE INDEX idx_file_index_cache_path ON file_index(cache_path) WHERE cache_path IS NOT NULL;

-- Was an upload ever tried? Its confirmation can get lost, so from then on
-- the cloud may have the file even though we never recorded an etag.
ALTER TABLE file_index ADD COLUMN upload_tried INTEGER NOT NULL DEFAULT 0;
UPDATE file_index SET upload_tried=1 WHERE status IN ('dirty','uploading');

-- The full-listing generation used to share a row with the change token, so
-- a failure between a full listing and fetching a new token left the
-- generation number behind to be sent to the cloud as if it were a token.
ALTER TABLE mounts ADD COLUMN poll_generation INTEGER NOT NULL DEFAULT 0;
UPDATE mounts SET poll_generation = COALESCE(
    (SELECT MAX(poll_generation) FROM file_index WHERE mount_id = mounts.id), 0);
