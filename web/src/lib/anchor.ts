import { api } from "@/api";
import type { EventTemplate } from "nostr-tools/pure";
import type { useNostrLogin } from "@/useNostrLogin";

/**
 * Sign an imported community's details as its owner, so apps that verify an
 * invite against its owner let people join through it.
 *
 * A joining client authenticates an invite by a metadata edition the owner
 * signed on the community's Control Plane (CORD-05 §1). Imports from before
 * the wizard asked for one hold only the portal's, so Vector, the Matrix
 * bridge and Armada refuse their invites. The portal builds the owner's next
 * version of the details, unchanged, and publishes it once signed here.
 */
export async function anchorCommunity(importId: string, login: ReturnType<typeof useNostrLogin>): Promise<void> {
  const base = `/api/imports/${importId}/anchor`;
  const offer = await api<{ template?: EventTemplate; anchored?: boolean }>(base, { method: "POST", body: JSON.stringify({}) });
  if (!offer.template) return;
  const author = (JSON.parse(offer.template.content) as { pubkey?: string }).pubkey;
  if (author !== login.pk) throw new Error("Log in with the key that owns this community.");
  const signed = await login.signTemplate(offer.template);
  await api(base, { method: "POST", body: JSON.stringify({ signed }) });
}
