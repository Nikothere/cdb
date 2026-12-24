# CDB (admin build)

A copy of CDB with administrator functions added.

Everything the ordinary client does, this does. On top of that, an
administrator can right-click any message in the chat and reach an **Admin
panel**:

| Entry | What it does |
| --- | --- |
| Delete message | Takes that one line out of the chat for everybody in the group. |
| Change nickname… | Renames the message's author. The new name is applied on their own client and announced from there, so everyone picks it up the ordinary way. |
| Nickname colour | Re-colours that user's nickname, the same way. |
| Role ▸ | Puts a coloured pill before that person's nickname — OWNR, CWNR, DEV, TECH, SPRV, GM, MOD, CM — or **No role** to take it off again. |
| Timeout ▸ | 1 minute, 5 minutes, 30 minutes, 1 hour, 5 hours, 24 hours, or until lifted. Asks for a reason (optional) before it goes out. |
| Remove timeout… | Lifts a timeout, also with an optional reason. |
| **Make administrator ▸** | *Root only.* 1 day, 7 days, 30 days, or until revoked. |
| **Remove administrator…** | *Root only.* Ends an appointment early, with an optional reason. |

Everything above the two bold entries is any administrator's to give,
appointed ones included; the two bold ones are the root's alone.

A timeout stops the person from sending: their own client refuses and says
why, **and** every other client in the group drops anything that arrives from
them while it lasts. The second half is what still holds if someone patches
the first half out of their own build. Timeouts are written to the config, so
closing the app is not a way out of one.

## Roles

A role is a label, and only a label: nothing in the protocol is decided by
one, and no permission comes with it. The set is fixed and compiled in
(`ROLES` in `src/admin.rs`), so a tag means the same thing in everybody's
client and nobody can write themselves a pill reading whatever they like. A
tag a client does not know — one from a newer build, say — is drawn as no
role rather than as a blank badge.

The order travels like a nickname change: it is applied on the client it
names, and that client announces the result, so everyone picks the pill up
the ordinary way and it survives a restart. Which also means, exactly as with
a nickname, that somebody who patches their own build can announce a role
they were never given. A role is worth no more than the nickname it sits
next to — if it mattered, it would be a certificate.

## The Logs tab

Every administrator — the root and the people it appointed — gets a fourth
tab, next to Chat, Groups and Settings. It lists what this client has done
and been told, newest first: every system line the chat showed, the network
coming up and going down, and every administrative order given or carried
out, each with a time and a tag (`INFO`, `WARN`, `NET`, `ADMIN`). It lives in
memory only, holds the last 400 entries, and goes when the app does — it is
a window on the run, not a file anybody has to clean up. The tab goes away
with the panel: an appointment that runs out takes both.

**↗** on a line (or *Send to chat* in its right-click menu) puts that one
entry in front of the whole group. It travels as an ordinary chat message
wrapped in `[log]…[/log]`, the way a reply travels wrapped in `[re]…[/re]`,
so a peer on an older build sees the text rather than nothing at all. Every
client that knows the markers draws it in the monospace code font behind a
green tick, and the row it came from is ticked too. Anyone can type those
markers by hand, so the tick says *this was sent as a log line* — not *this
is a log line nobody touched*.

## Who is an administrator

Two levels, and they are different in kind.

**The root — you.** One ed25519 key pair. Its public half is compiled into
every build (`ROOT_PUBLIC_KEY_HEX` in `src/admin.rs`); its private half into
one binary only, from `admin_key.hex` (see `build.rs`, and note the file is
kept out of git). That binary signs orders directly and they are obeyed with
no further question.

Root authority **never expires and cannot be revoked** — it is not a record
anyone keeps, it is knowledge of a key, and an order claiming to remove it
changes nothing about what the root can still sign. Keep this binary and
`admin_key.hex` to yourself: anyone who gets either one becomes you.

**Appointed administrators.** Anyone else, appointed from the Admin panel.
There is no key to generate or send: the certificate is made out to the
person's existing Peer ID, so their own node key — the one already signing
every message they write — is what signs their orders.

## Appointing and removing

Right-click one of their messages → **Admin panel → Make administrator** →
pick how long. Their client receives the certificate, keeps it, and the panel
appears for them immediately; everyone sees a line saying who was appointed
and for how long. Nobody rebuilds or installs anything.

To end it: right-click → **Remove administrator…**. Their certificate is
dropped and the panel closes; everyone else remembers the revocation and
refuses that key's orders from then on. Letting the certificate simply lapse
works too, and needs no action at all — which is why appointments default to
days rather than forever.

Two honest limitations:

- A revocation is an ordinary message in the group, so a client that is
  offline when it goes out will keep obeying the removed administrator until
  it hears about it, or until the certificate expires. **The expiry date is
  the real guarantee; the revocation only makes the usual case immediate.**
  Short appointments are therefore safer than long ones.
- An appointment is made out to a Peer ID. If that person re-seeds their
  identity in Settings, the appointment lapses and has to be given again.

## How an order is checked

Every client, on every administrative message:

```
compiled-in root key --verifies--> certificate --names--> the key that signed the order
```

With no certificate, the root signed the order itself. With one: the root
signed the certificate, the certificate was in force at the moment the order
declares, its key is not on the revocation list, and that key signed the
order — which is additionally bound to the group and that moment, so a
captured order cannot be replayed elsewhere or later. Anything that fails is
dropped in silence, exactly like a forged chat message.

An appointed administrator may not appoint or remove administrators; that is
the root's alone, and it is enforced at verification, not only in the UI.

## The two binaries in this directory

| File | Built with the key? | For |
| --- | --- | --- |
| `cdb-admin` | yes (`CDB_ROOT_BUILD=1`) | You. Root authority, permanent. Says so in the chat on startup. |
| `cdb-client` | no | Everyone else. Can be appointed an administrator; cannot appoint. |

Note that the Admin panel's code is in both — in `cdb-client` it stays shut
until a certificate arrives. Someone could patch their own copy to draw the
menu anyway, and it would do them no good: without a certificate the root
signed, every order they gave would be ignored by everyone, themselves
included.

## Building

The GUI needs the libraries in `shell.nix`. **A plain build is always the
ordinary client**, whether or not `admin_key.hex` is sitting in the
directory:

```sh
nix-shell --run 'cargo build --release'          # client
```

The root binary needs the key asked for by name:

```sh
nix-shell --run 'CDB_ROOT_BUILD=1 cargo build --release'
cp target/release/p2p-chat cdb-admin             # keep; never upload
```

This default is the safe way round, and it is that way round because the
other way cost a root key: an ordinary
`cargo build --release --target x86_64-pc-windows-gnu` embedded the key, the
resulting .exe went into a public release, and since root authority cannot be
revoked the only remedy was a new root key plus a protocol bump that cut off
every older build.

### Anything you are going to publish

Use the script. It builds with the key explicitly out of the environment and
then checks the bytes it produced, refusing to copy a binary that contains
the root secret:

```sh
nix-shell --run './make-release.sh'                            # this machine
nix-shell --run './make-release.sh x86_64-pc-windows-gnu'      # Windows
```

Publish only what lands in `release/`. Never upload anything out of
`target/`, and never upload `cdb-admin`.

These binaries link against `/nix/store` paths, so they run on this machine
and other NixOS machines with the same libraries — not on a plain
Ubuntu/Fedora box, and not on Windows. For those, build on (or for) the
target system; `shell.nix` already carries the mingw setup for
`--target x86_64-pc-windows-gnu`.

To build a root binary without the key touching the working tree:

```sh
CDB_ROOT_BUILD=1 CDB_ADMIN_SECRET_KEY=<64 hex chars> nix-shell --run 'cargo build --release'
```

## Rotating the root key

Only needed if the root key leaks — appointing and removing administrators
does not require it.

1. Generate a new ed25519 key pair (32 random bytes as the secret; the public
   key is the standard RFC 8032 derivation).
2. Put the secret in `admin_key.hex` and the public key in
   `ROOT_PUBLIC_KEY_HEX` in `src/admin.rs`.
3. Rebuild and redistribute to everyone. Clients still on the old build will
   not obey the new key, and will still obey the old one — the public key is
   part of the binary, on purpose.

## Wire compatibility

The protocol version is 6 (`PROTOCOL_VERSION` in `src/net.rs`): v3 added the
message id a deletion names and administrative orders, v4 added the
certificate an order can carry, v5 adds nothing at all — it exists to cut
off builds that trust the root key which was published by accident, since
those clients would otherwise go on obeying whoever holds it, and that one
must never be made backwards compatible — and v6 adds the role an author
carries to every message.

A client on an older version is told the peer is running a different build
rather than quietly misreading it, so everyone in a group has to be on the
same version.
