-- The PR head the queue judged when it ejected the PR, so a reader can tell an ejection of an
-- older head from one of the PR as it is now. NULL for other exits, and for ejections that judged
-- no head, such as one of a fork.
ALTER TABLE exits ADD COLUMN head TEXT;
