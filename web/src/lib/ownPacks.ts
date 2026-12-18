import { SimplePool } from "nostr-tools/pool";
import type { NostrEvent } from "nostr-tools/pure";

import { SIGNER_RELAYS } from "@/lib/signerRelays";

/**
 * Where the owner's own browser saves the server's emoji as their private packs:
 * general relays Armada reads a user's packs from, and within connect-src by
 * construction (security.rs). Never the community's relays, where an owner-signed
 * event beside the import would tie the owner to it; relay.nsec.app is a signer
 * relay only.
 */
export const PACK_RELAYS = SIGNER_RELAYS.filter((r) => r !== "wss://relay.nsec.app");

/** Publish the owner's signed packs; resolves to how many at least one relay took. */
export async function publishOwnPacks(packs: NostrEvent[]): Promise<number> {
  if (packs.length === 0) return 0;
  const pool = new SimplePool();
  try {
    let taken = 0;
    for (const pack of packs) {
      const results = await Promise.allSettled(pool.publish(PACK_RELAYS, pack));
      if (results.some((r) => r.status === "fulfilled")) taken++;
    }
    return taken;
  } finally {
    pool.close(PACK_RELAYS);
  }
}
