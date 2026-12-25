-- Who changed the text of an issue or pull request last (an account's id,
-- also if it was deleted since), and when: `updated_at` moves with
-- everything that happens in it.
ALTER TABLE issues ADD COLUMN edited_by INTEGER;
ALTER TABLE issues ADD COLUMN edited_at INTEGER;
