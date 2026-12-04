-- A review the agent refused, for a fork or a PR too large to read: it fails the same way
-- whenever it runs, so its author is not offered a retry.
ALTER TABLE agent_reviews ADD COLUMN refused BOOLEAN NOT NULL DEFAULT false;
