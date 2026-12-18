import { useEffect, useRef, useState } from "react";
import * as nip19 from "nostr-tools/nip19";
import * as nip44 from "nostr-tools/nip44";
import { BunkerSigner, createNostrConnectURI, parseBunkerInput } from "nostr-tools/nip46";
import { SimplePool } from "nostr-tools/pool";
import { finalizeEvent, generateSecretKey, getPublicKey } from "nostr-tools/pure";
import type { EventTemplate, NostrEvent } from "nostr-tools/pure";

import { RENDEZVOUS_RELAYS, reachableSignerRelays } from "@/lib/signerRelays";

import { fetchNostrProfile } from "./nostrProfile";
import type { NostrProfile } from "./nostrProfile";

/** NIP-07 browser extension surface, if one is installed. */
interface Nip07 {
  getPublicKey(): Promise<string>;
  signEvent(template: EventTemplate): Promise<NostrEvent>;
  nip44?: {
    encrypt(pubkey: string, plaintext: string): Promise<string>;
    decrypt(pubkey: string, ciphertext: string): Promise<string>;
  };
}
declare global {
  interface Window { nostr?: Nip07 }
}

const LOGIN_STORE = "portal:nostr-login";

/**
 * What the portal asks a remote signer for up front (NIP-46 `perms`), so it can
 * be granted once: re-wrapping the staff key (lib/staffKey.ts) and encrypting
 * the server's private emoji packs, the seals of an import and of the
 * community's details, those packs, and the NIP-98 bridge approval.
 */
const SIGNER_PERMS = ["nip44_encrypt", "nip44_decrypt", "sign_event:20013", "sign_event:20014", "sign_event:30030", "sign_event:27235"];

/** How long a bunker:// signer gets to answer the connect before the login gives up. */
const BUNKER_CONNECT_MS = 60_000;

export type LoginMethod = "extension" | "nsec" | "signer";

/** A pairing link for a signer app to open or scan (NIP-46 nostrconnect://). */
export interface ConnectSession {
  uri: string;
  clientSecret: Uint8Array;
}

export type ConnectStatus = "waiting" | "getting-public-key";

function randomHex(bytes: number): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(bytes)), (b) => b.toString(16).padStart(2, "0")).join("");
}

/** A signer that needs the user to approve somewhere first (NIP-46 auth_url). */
function openAuth(url: string) {
  window.open(url, "_blank", "noopener,noreferrer");
}

function withTimeout<T>(promise: Promise<T>, ms: number, message: string): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(message)), ms);
    promise.then(
      (v) => {
        clearTimeout(timer);
        resolve(v);
      },
      (e: unknown) => {
        clearTimeout(timer);
        reject(e);
      },
    );
  });
}

/**
 * Armada-style login for the owner's key: a NIP-07 extension, a remote signer
 * (NIP-46, by a login QR or a bunker:// link), or a pasted nsec. The first two
 * never put the key in this page.
 *
 * A pasted key lives in memory for as long as the tab does and is never
 * written to storage. It used to be persisted so the login survived reloads,
 * which sounds like the ordinary Nostr-client trade until you follow what this
 * particular key is and how long it is needed: it is the community OWNER's
 * identity — the position-0 authority that `community_id` commits to, and that
 * no rotation can revoke — and the wizard signs with it exactly once, in the
 * burst between `/prepare` and `/confirm`. Nothing after `confirm` signs.
 *
 * The persistence did not even buy a resumable wizard: `step`, `importId` and
 * `plan` are component state, so a reload restarts the import from the top
 * regardless. What it bought was an owner key sitting on disk indefinitely,
 * readable by any script on an origin that also serves the Discord session.
 * A remote signer's session key is kept in memory for the same reason.
 *
 * The extension path stores only which method was used and re-asks the
 * signer, which is what persistence is supposed to look like.
 */
export function useNostrLogin(defaultRelays: string[]) {
  const [pk, setPk] = useState("");
  const [method, setMethod] = useState<LoginMethod | null>(null);
  const [profile, setProfile] = useState<NostrProfile>({});
  const secret = useRef<Uint8Array | null>(null);
  const remote = useRef<{ signer: BunkerSigner; pool: SimplePool } | null>(null);

  // Restore a previous login on mount.
  useEffect(() => {
    const raw = localStorage.getItem(LOGIN_STORE);
    if (!raw) return;
    try {
      const stored = JSON.parse(raw) as { method: "extension" | "nsec"; nsec?: string };
      if (stored.method === "nsec") {
        // Written by an earlier build. Not restored — deleted: leaving it
        // would mean the fix only protects keys pasted from here on, while the
        // ones already on disk stay there until someone logs out.
        localStorage.removeItem(LOGIN_STORE);
      } else if (stored.method === "extension" && window.nostr) {
        void window.nostr.getPublicKey()
          .then((k) => {
            setPk(k);
            setMethod("extension");
          })
          .catch(() => localStorage.removeItem(LOGIN_STORE));
      }
    } catch {
      localStorage.removeItem(LOGIN_STORE);
    }
  }, []);

  // A remote signer's sockets close with the page that opened them.
  useEffect(() => () => dropRemote(), []);

  // Look up the owner's kind 0 (avatar + name) once they log in.
  useEffect(() => {
    if (!pk) {
      setProfile({});
      return;
    }
    let stale = false;
    void fetchNostrProfile(pk, defaultRelays).then((p) => {
      if (!stale) setProfile(p);
    });
    return () => {
      stale = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pk]);

  function dropRemote() {
    const r = remote.current;
    remote.current = null;
    if (!r) return;
    void r.signer.close().finally(() => r.pool.destroy());
  }

  function become(k: string, how: LoginMethod) {
    if (how !== "signer") dropRemote();
    if (how !== "nsec") secret.current = null;
    setPk(k);
    setMethod(how);
  }

  async function loginExtension() {
    if (!window.nostr) throw new Error("No Nostr extension found in this browser.");
    const k = await window.nostr.getPublicKey();
    become(k, "extension");
    localStorage.setItem(LOGIN_STORE, JSON.stringify({ method: "extension" }));
  }

  /** Throws when the text isn't a whole nsec. */
  function loginNsec(text: string) {
    let decoded: ReturnType<typeof nip19.decode>;
    try {
      decoded = nip19.decode(text.trim());
    } catch {
      throw new Error("That isn't a whole secret key. Check you copied all of the nsec.");
    }
    if (decoded.type !== "nsec") throw new Error("Enter a secret key starting with nsec1, or a bunker:// link.");
    secret.current = decoded.data;
    become(getPublicKey(decoded.data), "nsec");
  }

  /** A bunker:// link: the signer it names, on whichever of its relays this page can reach. */
  async function loginBunker(link: string) {
    // Only the link form: a name@domain one is looked up on a host connect-src refuses.
    if (!/^bunker:\/\//i.test(link.trim())) throw new Error("Enter a bunker:// link.");
    const pointer = await parseBunkerInput(link.trim());
    if (!pointer) throw new Error("That bunker:// link isn't complete.");
    const relays = reachableSignerRelays(pointer.relays);
    if (relays.length === 0) {
      throw new Error("The portal can't reach the relays this signer is on. Use Connect a remote signer instead.");
    }
    const pool = new SimplePool();
    const signer = BunkerSigner.fromBunker(generateSecretKey(), { ...pointer, relays }, { pool, onauth: openAuth });
    try {
      await withTimeout(signer.connect(), BUNKER_CONNECT_MS, "Your signer didn't answer. Check that it's online and try again.");
      const k = await withTimeout(signer.getPublicKey(), BUNKER_CONNECT_MS, "Your signer didn't send its key. Try again.");
      dropRemote();
      remote.current = { signer, pool };
      become(k, "signer");
    } catch (e) {
      void signer.close().finally(() => pool.destroy());
      throw e;
    }
  }

  /** A fresh pairing link, for the login QR and the signer-app handoff. */
  function createConnectSession(): ConnectSession {
    const clientSecret = generateSecretKey();
    const uri = createNostrConnectURI({
      clientPubkey: getPublicKey(clientSecret),
      relays: RENDEZVOUS_RELAYS,
      secret: randomHex(16),
      perms: SIGNER_PERMS,
      name: "Armada bridge portal",
      url: window.location.origin,
    });
    return { uri, clientSecret };
  }

  /**
   * Waits for a signer to answer the session's link, then logs in as its key.
   * The signer stays on the link's relays: one it moved to (switch_relays)
   * could be one connect-src refuses.
   */
  async function awaitConnect(session: ConnectSession, signal: AbortSignal, onStatus: (s: ConnectStatus) => void) {
    const pool = new SimplePool();
    let signer: BunkerSigner | null = null;
    try {
      onStatus("waiting");
      signer = await BunkerSigner.fromURI(session.clientSecret, session.uri, { pool, onauth: openAuth, skipSwitchRelays: true }, signal);
      signal.throwIfAborted();
      onStatus("getting-public-key");
      const k = await signer.getPublicKey();
      signal.throwIfAborted();
      dropRemote();
      remote.current = { signer, pool };
      become(k, "signer");
    } catch (e) {
      if (signer) void signer.close();
      pool.destroy();
      throw signal.aborted ? new DOMException("Cancelled", "AbortError") : e;
    }
  }

  function disconnect() {
    dropRemote();
    secret.current = null;
    setPk("");
    setMethod(null);
    localStorage.removeItem(LOGIN_STORE);
  }

  async function signTemplate(template: EventTemplate): Promise<NostrEvent> {
    if (method === "extension") return window.nostr!.signEvent(template);
    if (method === "signer") {
      if (!remote.current) throw new Error("Your signer disconnected. Log in again.");
      return remote.current.signer.signEvent(template);
    }
    if (!secret.current) throw new Error("Your key is no longer available. Log in again.");
    return finalizeEvent(template, secret.current);
  }

  /**
   * NIP-44 with the owner's key, for re-wrapping the staff write key to
   * themselves (lib/staffKey.ts). Only the signer can: the owner↔owner
   * conversation key needs the owner's secret.
   */
  function nip44Signer() {
    if (method === "extension") {
      const ext = window.nostr?.nip44;
      if (!ext) throw new Error("Your Nostr extension can't encrypt (NIP-44). Log in with a signer that can.");
      return ext;
    }
    if (method === "signer") {
      const r = remote.current;
      if (!r) throw new Error("Your signer disconnected. Log in again.");
      return {
        encrypt: (pubkey: string, text: string) => r.signer.nip44Encrypt(pubkey, text),
        decrypt: (pubkey: string, text: string) => r.signer.nip44Decrypt(pubkey, text),
      };
    }
    const sk = secret.current;
    if (!sk) throw new Error("Your key is no longer available. Log in again.");
    return {
      encrypt: async (pubkey: string, text: string) => nip44.encrypt(text, nip44.getConversationKey(sk, pubkey)),
      decrypt: async (pubkey: string, text: string) => nip44.decrypt(text, nip44.getConversationKey(sk, pubkey)),
    };
  }

  return {
    pk,
    npub: pk ? nip19.npubEncode(pk) : "",
    method,
    profile,
    loginExtension,
    loginNsec,
    loginBunker,
    createConnectSession,
    awaitConnect,
    disconnect,
    signTemplate,
    nip44Signer,
  };
}

export type NostrLoginState = ReturnType<typeof useNostrLogin>;
