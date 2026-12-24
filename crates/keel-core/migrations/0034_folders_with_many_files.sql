-- The commits shown next to files that were brought up to date after a push
-- could be wrong where history had been merged. They are found again when
-- somebody looks at the folder.
DELETE FROM last_commit_cache;

-- How much text the search index was given of a repository, up to the commit
-- it holds: there's a limit, and counting all files for every push would take
-- too long.
ALTER TABLE search_index_state ADD COLUMN text_bytes INTEGER NOT NULL DEFAULT 0;
