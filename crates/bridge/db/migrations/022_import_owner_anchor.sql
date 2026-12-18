-- When the owner of an imported community signed a metadata edition onto its
-- genesis Control Plane, and the portal saw it land: the anchor by which a
-- joining client authenticates an invite's root (CORD-05 §1). Imports confirmed
-- before the owner signed genesis metadata (9164043) hold only the op key's,
-- so Vector, the Matrix bridge and Armada refuse to join them through a link.
--
-- A column of its own, not a plan checkpoint, for the reason 020 gives.

ALTER TABLE imports ADD COLUMN IF NOT EXISTS owner_anchored_at timestamptz;
