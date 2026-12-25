# armada-discord-bridge

Bridges a Discord channel and an [Armada](https://armada.buzz) (Concord
protocol) community channel in both directions, with per-user attribution on
both sides. Built to lower the barrier to entry into Armada: a Discord
community can talk with its Armada counterpart before anyone migrates.

Messages from Discord arrive in Armada signed by a puppet key derived
deterministically per Discord user, so each person keeps one stable identity
across every channel bridged between the same server and community. A puppet
is named by its own community Nickname, its Discord avatar riding it as an
encrypted picture (CORD-04 §10), so nothing about the person is published
outside the community. Messages from Armada arrive in Discord through a
webhook wearing the member's Nickname, else their kind 0 name, and their kind
0 avatar.

**Bridged messages leave end-to-end encryption.** Anything mirrored into
Discord is plaintext to Discord. The Armada side gates a link behind an
in-channel confirmation from someone holding Manage Channels, so a channel is
never bridged without its community's consent.

## What works

- **Text both ways**, including long-message splitting, replies, deletes,
  reactions, and typing indicators. Edits cross only where they're turned on
  (`BRIDGE_EDITS=1`, or `"edits": true` in a portal bridge's options).
- **Custom emoji and shared times**, as each side has them. A Discord emoji
  shows on Armada; an emoji from Armada is Discord's own when Discord hosts it,
  else the server's of that name, else `:name:`. A shared time is a `<t:…>` on
  Discord and a `time` tag on Armada, so everyone reads it in their own zone.
- **Spoilers**: what one side hides, the other does too, in every part of a
  message too long for one. A covered file stays covered.
- **Attachments**, re-hosted to a Blossom server when one is configured, with
  a CDN-link fallback. One from Armada that can't be posted is named in its
  message instead.
- **Loop prevention** on three layers: proxy tags, puppet identity, and
  mapping rows.
- **Live control-plane folds** — role and ban changes on the Armada side take
  effect without a restart, and stream-key rotation re-subscribes.
- **Both Rosters** — legacy communities and ones on Roles v2 (ranked roles,
  `@everyone`, channel permission overwrites, Categories, sealed private
  channels). The bridge mirrors only what Armada itself shows: a timed-out
  member's posts, posts during a pause, posts from a member denied Send
  Messages, and anything a read-only channel's Writers ledger doesn't stand
  behind stay on Armada. Read-only channels, and private channels on Roles
  v2 (no overwrite lets Discord members in), bridge Armada → Discord only, and
  the bridge says so once in the Discord channel. Checked against Vector's own
  fixtures as well as Armada's code.
- **Approval to post** — in a community that requires it, each Discord member
  is a member like any other: their puppet joins under their Discord name, so
  Armada's moderators find it under Awaiting approval, and once approved it
  takes the writer key Armada's writer duty delivers and posts, reacts and
  deletes at the writer address, Locked channels included. Until then their
  messages stay on Discord, which the channel is told once.
- **One bot per community** — every channel linked between a Discord server and
  a community shares one bridge npub, which leaves when the last of them is
  unlinked. `/bridge unlink` in a bridged Armada channel, from someone holding
  Manage Channels, unlinks that channel alone; a Kick of the bot pauses all of
  them, and resuming any brings back all. Channels linked before 2026-12-22
  keep the npub each was given.
- **A Role for Discord members** — as a verification bot does on Discord, the
  bridge can give each Discord member a Role on Armada when their post needs
  one: a Community that approves members before they post, or a Channel open
  only to a Role, can then let in a "Discord" (or "Bridged") Role like anyone
  else. `/bridge role <name>` in a bridged Armada channel picks it per
  (community, Discord server); `off` gives none; unset, a plain Role named
  "Discord", else "Bridged", is used. The bridge's bot needs
  a Role with Manage roles ranked above it, and it only hands out plain Roles.
  Where approval to post is on, a member's writer key still comes from a
  moderator's Armada app, as for everyone.
- **Refoundings** followed with the bridge's own key, at start and live,
  converging down on a lower sibling root when two race (CORD-06 §3).
- **The Guestbook**, read whole and followed live: restricted channels judge
  posts by departures and Kicks from any time, a held post is mirrored once it
  stands, an Armada member is named by their community Nickname, and a puppet
  or the bridge joins only when no state of theirs stands. A moderator's Kick
  of a puppet stops its posts; one of the bridge pauses it until its operator
  resumes it, which joins it again.
- **Private channel keys** from Direct Invites, access-plane deliveries and
  channel rotations, read at every start and followed while running; a
  converted channel's public-era history stays readable.
- **Catch-up backfill** after downtime, from a per-channel cursor.
- **The portal** (`crates/portal`): Discord OAuth, one "bridge a server" flow
  built around a channel map (pair channels, create missing ones on either
  side, copy history either way), approval by an Armada admin's signature or an
  in-channel confirmation, and a dashboard to pause, resume, and unlink.
- **Server import**: mint a whole Armada community from a Discord server on
  Roles v2 — roles in Discord's order, `@everyone`, categories, channel
  overwrites and syncs, private channels (sealed, keyed to the owner),
  read-only channels with their Writers ledger, forum and voice rooms — with
  genesis (metadata included, which Vector's join checks) signed by the owner's
  own key in their browser, then backfill history. A private channel that is
  bridged takes its category's permissions as its own rather than following it:
  the bridge's bot is let into that channel alone, by an overwrite a channel
  that follows its category would ignore. An import from before the owner signed
  its genesis metadata is anchored the same way: the dashboard asks its owner to
  sign the community's details, unchanged, so joining clients can authenticate
  its invites (CORD-05 §1).

Not yet: severance detection is partial (a Refounding that leaves the bridge
out, or a Kick, pauses it; a ban without one, or a dissolution, doesn't yet);
a post mirrored to Discord isn't taken back when a ledger stop or a departure
means it no longer stands on Armada; an Armada member's Nickname picture isn't
shown on Discord, whose webhooks take only a public avatar URL; Discord-side
commands are parsed from message text rather than registered as slash commands. The owner of an imported community gets its
staff write key by signing a Grant to themselves in the browser, since on Roles
v2 nobody else may sign one naming them; CORD-04 §3 assumes an owner already
holds the key, so the `control_wrap` that Grant carries is adopted by Armada and
Vector alike but not yet blessed by the spec.

## Layout

| Crate | What it is |
| --- | --- |
| `crates/concord` | Sans-IO Concord protocol (CORD-01..08), checked against vectors generated by Armada's own code (`tools/vectors`). Shared with armada-matrix. |
| `crates/relay-pool` | Nostr relay pool that answers NIP-42 as many stream keys at once. Shared with armada-matrix. |
| `crates/bridge` | The bridge itself: Discord adapter (twilight), router, puppets, transforms, Postgres mapping store. Its `bridge` binary is the env-provisioned single-link daemon. |
| `crates/portal` | Web setup flow and multi-tenant host, running bridges in-process. Its `portal` binary is the deployment. |
| `web` | The portal's React SPA, a standalone Vite app. |

Postgres is the only runtime dependency. The migrations live in
`crates/bridge/db` and are embedded into the binaries at build time.
`tools/vectors` is the one piece of TypeScript left: it runs Armada's own
Concord code to generate the vectors `crates/concord` is tested against.

## Local development

```sh
docker compose up -d postgres
(cd web && npm install)
```

Then the portal, which is the interesting path — it runs bridges in-process
and replaces the env-provisioned service below:

```sh
# API (terminal 1)
DATABASE_URL=postgres://bridge:bridge@localhost:5432/bridge \
PORTAL_SEAL_KEY=$(openssl rand -hex 32) \
PORTAL_DEV_LOGIN=1 \
cargo run -p portal

# SPA with hot reload (terminal 2), proxying /api to :8787
npm run --prefix web dev
# open http://localhost:5173
```

`PORTAL_DEV_LOGIN=1` gives you a login button that fabricates a session, so
you can click through the UI without Discord credentials. Going live needs a
real Discord application: a client id and secret for OAuth, and a bot token
with the MESSAGE_CONTENT intent enabled.

For production, `npm run --prefix web build` once — the API
then serves `web/dist` itself (or `PORTAL_WEB_DIR`). It expects a
TLS-terminating proxy in front and binds loopback by default. The Docker image
builds both and serves from `/app/web`. `RUST_LOG` sets log verbosity (default
`info`).

### Tests

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```

Suites that need Postgres skip themselves when `DATABASE_URL` is unreachable,
so a bare `cargo test` is still meaningful. To run them for real, point
`DATABASE_URL` at a throwaway database; migrations bring it up from empty.

### Configuration

Portal:

| Variable | |
| --- | --- |
| `DATABASE_URL` | **Required.** Postgres connection string. |
| `PORTAL_SEAL_KEY` | **Required.** 64 lowercase hex chars. Seals secrets at rest — see below. |
| `PORTAL_PORT` | Default `8787`. |
| `PORTAL_HOST` | Interface to bind. Default `127.0.0.1`; the compose file sets `0.0.0.0`, where the container is the boundary. |
| `PORTAL_BASE_URL` | Public origin, used for OAuth redirects and to decide whether cookies are `Secure`. |
| `DISCORD_CLIENT_ID`, `DISCORD_CLIENT_SECRET` | OAuth application credentials. |
| `DISCORD_TOKEN` | Bot token. Without it, bridges cannot go live. |
| `PORTAL_DEV_LOGIN` | `1` enables the fake-session login, which hands any anonymous caller a session. The portal refuses to boot with it set when `PORTAL_BASE_URL` is `https:` or `NODE_ENV=production`. |
| `BLOSSOM_SERVER` | Attachment re-hosting targets, comma-separated in preference order (e.g. `https://blossom.ditto.pub,https://blossom.primal.net`); each upload falls through to the next on failure. Empty leaves CDN links. |
| `KLIPY_API_KEY` | Resolves Klipy GIF-picker sends to their real GIF via the Items API. Without it they are transcoded from the embed's mp4 (needs ffmpeg). |
| `INVITE_BASE_URL` | Cosmetic base for minted invite URLs. |
| `IMPORT_DEFAULT_RELAYS` | Comma-separated relays for imported communities. |
| `PORTAL_ALLOWED_ORIGINS` | Comma-separated origins allowed to drive the API cross-origin with a bearer token. Empty means same-origin only. |

The standalone single-link bridge (the `bridge` binary) is provisioned entirely
from env instead — `BRIDGE_MASTER_SECRET`, `BRIDGE_PRIMARY_KEY`,
`BRIDGE_INVITE_URL`, `DISCORD_TOKEN`, `DISCORD_GUILD_ID`,
`DISCORD_CHANNEL_ID`, `CONCORD_CHANNEL_ID` — and runs with
`docker compose --profile bridge up`.

## What the database holds

Everything sensitive in Postgres is either sealed under `PORTAL_SEAL_KEY`
(AES-256-GCM) or stored as a one-way digest, so a database-only leak — a
backup, a replica, a dump, a console someone over-shared — yields nothing
spendable.

- **Sealed:** per-bridge key material (invite, primary nsec, puppet master
  secret), an imported community's owner key, and the Discord OAuth bearer
  inside a session.
- **Digested:** session ids (SHA-256), a bearer credential that exists in full
  only in the browser holding it.
- **Never stored:** the Discord bot token, which comes from the environment,
  and webhook credentials, which are created at runtime and cached in memory.

This is defense in depth, not a boundary: the key lives in the same
environment as the process, so anything that executes code there gets both.
It bounds database exposure specifically. Rotating the key invalidates sealed
material — every bridge included — so treat it as permanent.

## Diagnostics

`crates/portal/examples/load_probe.rs` rehearses a portal boot read-only:
every bridge that would start is started on the relay side, on the same
community runtimes and shared connections the portal uses, and nothing is
published, written, or sent to Discord. It reports sockets, descriptors,
memory and each relay's REQs and refusals, then listens and checks that every
rumor the running portal recorded meanwhile reached its bridge.

The running portal logs the same relay counters every ten minutes, and on
`SIGUSR2`, beside its memory line.

```sh
cargo build --release -p portal --example load_probe
PORTAL_SEAL_KEY=… DATABASE_URL=… target/release/examples/load_probe <listen-minutes>
```

## References

- Concord protocol specs: https://github.com/concord-protocol/concord
- Armada client: nostr://soapbox.pub/relay.ngit.dev/armada

## License

[AGPL-3.0](LICENSE)
