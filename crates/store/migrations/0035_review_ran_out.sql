-- A review whose run reached its time or turns, with the budget it ran on: a review of a later
-- head with the same budget fails the same way, so it is not run again.
ALTER TABLE agent_reviews ADD COLUMN ran_out JSONB;
