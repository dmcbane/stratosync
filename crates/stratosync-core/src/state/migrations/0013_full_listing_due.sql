-- Migration 0013: does the whole mount have to be listed again?
--
-- Until now no change made elsewhere on Google Drive was ever applied, while
-- the change token moved on, so existing indexes are out of date and only a
-- full listing can put that right. It stays due until one succeeds.
ALTER TABLE mounts ADD COLUMN full_listing_due INTEGER NOT NULL DEFAULT 1;
