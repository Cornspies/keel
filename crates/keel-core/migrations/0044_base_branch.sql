-- The base branch of an open pull request can be changed, which leaves an
-- entry in the conversation (`base_changed`, whose `body` has both names).
-- See 0039 for the others.
ALTER TABLE comments DROP CONSTRAINT known_kind;
ALTER TABLE comments ADD CONSTRAINT known_kind CHECK (kind IN (
    'comment', 'inline', 'approved', 'changes_requested',
    'closed', 'reopened', 'merged', 'renamed', 'base_changed',
    'pushed', 'force_pushed',
    'labeled', 'unlabeled', 'assigned', 'unassigned',
    'review_requested', 'review_request_removed', 'review_dismissed',
    'milestoned', 'demilestoned',
    'ready_for_review', 'converted_to_draft',
    'auto_merge_enabled', 'auto_merge_disabled',
    'comment_deleted',
    'added_to_project', 'moved_columns_in_project', 'removed_from_project'));
