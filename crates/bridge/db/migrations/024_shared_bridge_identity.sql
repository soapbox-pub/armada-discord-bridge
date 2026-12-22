-- One bridge bot per (community, Discord server): the npub that joins, posts
-- the confirm request and answers commands in every channel linked between
-- them. A bot was minted per channel, so a server with 25 channels put 25
-- identically named members in its community, and 25 more when it was linked
-- again. Minted at the pairing's next link; bridges linked before keep theirs.
ALTER TABLE guild_community_secrets ADD COLUMN IF NOT EXISTS primary_sk_sealed bytea;
ALTER TABLE guild_community_secrets ADD COLUMN IF NOT EXISTS primary_pk text;
CREATE INDEX IF NOT EXISTS bridges_by_primary_pk ON bridges (primary_pk) WHERE primary_pk IS NOT NULL;
