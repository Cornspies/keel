-- What the server that a pull request was imported from said about where it
-- began, true or not: the commit it branched off from, and one that its base
-- branch was at then. Needed until `base_commit` is known.
ALTER TABLE pull_requests ADD COLUMN told_merge_base TEXT;
ALTER TABLE pull_requests ADD COLUMN told_base TEXT;
