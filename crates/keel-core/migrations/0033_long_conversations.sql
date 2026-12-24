-- Pages show a part of a long conversation, and count the rest: comments
-- and events, without replies in threads. (With reply_to in it, SQLite
-- doesn't have to look at the comments themselves.)
CREATE INDEX comments_entries ON comments (issue_id, id, reply_to) WHERE reply_to IS NULL;

-- The activity feed has the first lines of pushed commits, which could be
-- of any length.
UPDATE events SET data = json_object('count', data -> '$.count', 'commits', json((
    SELECT json_group_array(json_object('sha', c.value ->> '$.sha', 'summary', substr(c.value ->> '$.summary', 1, 300)))
    FROM json_each(events.data, '$.commits') AS c
)))
WHERE kind IN ('push', 'create_ref') AND length(data) > 2000 AND json_valid(data);
