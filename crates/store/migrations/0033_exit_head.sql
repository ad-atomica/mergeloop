-- The PR head the queue judged when it ejected the PR, so a reader can tell an ejection of an
-- older head from one of the PR as it is now. NULL for exits other than ejections.
ALTER TABLE exits ADD COLUMN head TEXT;
