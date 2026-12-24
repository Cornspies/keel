-- Whether it isn't known which Git LFS files a mirror's commits need, so
-- that the next sync has to look at all of them. That goes for the mirrors
-- there are, too: syncs only brought the newest version of each file.
ALTER TABLE mirrors ADD COLUMN lfs_unknown INTEGER NOT NULL DEFAULT 1;

-- Whether a push mirror may lack Git LFS files that its commits need, so
-- that the next push has to offer it all of them.
ALTER TABLE push_mirrors ADD COLUMN lfs_unknown INTEGER NOT NULL DEFAULT 1;
UPDATE push_mirrors SET pending = 1 WHERE repo_id IN (SELECT repo_id FROM lfs_objects);

-- Who wrote what was imported is somebody on the server it came from,
-- whatever address that one gave: it could be anybody's, also here.
UPDATE issues SET original_author = i.web || '/'
        || COALESCE(NULLIF(replace(original_author, rtrim(original_author, replace(original_author, '/', '')), ''), ''), 'ghost')
    FROM (SELECT repo_id, substr(url, 1, instr(substr(url, 9), '/') + 7) AS web FROM imports) i
    WHERE i.repo_id = issues.repo_id AND substr(original_author, 1, length(i.web) + 1) != i.web || '/';
UPDATE comments SET original_author = i.web || '/'
        || COALESCE(NULLIF(replace(original_author, rtrim(original_author, replace(original_author, '/', '')), ''), ''), 'ghost')
    FROM (SELECT s.id, substr(url, 1, instr(substr(url, 9), '/') + 7) AS web
          FROM imports JOIN issues s ON s.repo_id = imports.repo_id) i
    WHERE i.id = comments.issue_id AND substr(original_author, 1, length(i.web) + 1) != i.web || '/';
UPDATE releases SET original_author = i.web || '/'
        || COALESCE(NULLIF(replace(original_author, rtrim(original_author, replace(original_author, '/', '')), ''), ''), 'ghost')
    FROM (SELECT repo_id, substr(url, 1, instr(substr(url, 9), '/') + 7) AS web FROM imports) i
    WHERE i.repo_id = releases.repo_id AND substr(original_author, 1, length(i.web) + 1) != i.web || '/';

-- And the commits of imported pull requests were whatever it said, such as
-- nothing at all.
UPDATE pull_requests SET merge_commit = NULL WHERE length(merge_commit) != 40 OR merge_commit GLOB '*[^0-9a-fA-F]*';
UPDATE pull_requests SET head_commit = NULL WHERE length(head_commit) != 40 OR head_commit GLOB '*[^0-9a-fA-F]*';
