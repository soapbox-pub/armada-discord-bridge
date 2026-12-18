/**
 * The relays the portal reaches a remote signer (NIP-46) on. connect-src pins
 * every socket the SPA opens, so crates/portal/src/security.rs lists these too
 * (SIGNER_RELAYS) and a test keeps the two in step. A login QR names the first
 * two, as armada's names its own first app relays; a bunker:// link is used on
 * whichever of these it names.
 */
export const SIGNER_RELAYS = [
  "wss://relay.ditto.pub",
  "wss://relay.damus.io",
  "wss://relay.nsec.app",
  "wss://relay.primal.net",
  "wss://nos.lol",
];

/** The relays a login QR names, for the signer that scans it to answer on. */
export const RENDEZVOUS_RELAYS = SIGNER_RELAYS.slice(0, 2);

const HOSTS = new Set(SIGNER_RELAYS.map((r) => new URL(r).host));

/** Of a signer's relays, the ones the CSP lets this page open a socket to. */
export function reachableSignerRelays(relays: string[]): string[] {
  return relays.filter((r) => {
    try {
      const url = new URL(r);
      return url.protocol === "wss:" && HOSTS.has(url.host);
    } catch {
      return false;
    }
  });
}
