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

## Ping sounds

A sound is played when a message names somebody in the group with `@` — see
**Settings → Ping sounds** for the switch, the volume, a **Test** button and
*Only when it is me*, which is on by default. The user's own messages make no sound, and a new ping
cuts off the one before it rather than queueing behind it. A reply counts as a
mention of whoever it answers, "@" or not: the line is highlighted and the sound
plays.

Three sounds come with the app (`sounds/`, compiled in). **Add a sound…**
takes WAV, MP3, OGG or FLAC up to 20 MB, of which the first ten seconds are
played; the file is copied into `sounds/` beside the config, so the original
can go. On Linux the sound is handed to `pw-play`, `paplay` or `aplay`,
whichever works first, instead of linking an audio library: a copy that
updates itself must not start needing a library the machine does not have.

## Colours

The nickname, the background and an author's mark take one of the ready-made
colours or any other: **Custom colour…** opens a palette with the colour's HEX code
under it, which can be typed in as well.

## Photos

A photo is pasted into the message box with Ctrl+V or picked with the button
beside it, and is shown before it goes out. It is sent as a JPEG of our own, at
most 1600 pixels a side, so nothing of the original file goes with it - where it
was taken included.

**Photos are off until the root allows them**, group by group, with a switch in
CSAP. The permission is signed by the root (`admin::Policy`); every client keeps
it and repeats it to whoever arrives later, and drops a photo sent without one.

The chat carries only a line naming the photo, by its hash and size. The photo
itself is fetched over a direct connection from its author, or from anybody else
in the group who has it (`src/photos.rs`), and is kept in memory only. A client
before 2.0 shows that line as text.

## Threads

Right-click a message and **Create thread** to talk about it apart from the
chat. A line under the message says how much was said there and how long the
thread has left; a click opens it in place of the chat, and **‹ Chat** or Escape
goes back. Replies, mentions and photos work there as they do in the chat.

A thread is deleted five hours after its first message. Nobody keeps it for the
others: each client gathers what it hears, in memory only, and deletes it by its
own clock, so somebody who joins later sees only what is said from then on. A
message an administrator deletes takes its thread with it.

What is said in a thread travels as a chat line with a tag in front,
`[th]<message id> <start> <title>[/th]` (`src/threads.rs`), so the protocol is
the same. A client before 2.2 shows those lines in the chat, tag and all.

## Wallpaper

**Settings → Appearance → Wallpaper** puts a picture behind the window, with a
slider for how bright it is. A copy, at most 1920 pixels a side, is kept as
`wallpaper` beside the config, so the original can go. Nobody else sees it.

## Hidden nickname

The first thing in Settings. While somebody points at the nickname in the chat,
it turns into the hidden one, and back when the pointer leaves. An administrator
can change it, from the Admin panel or from CSAP.

## Language

English, Russian, Ukrainian or Serbian (in Latin script), switched near the top of
Settings while the app is running.
Text in the `.slint` files goes through `@tr` and
`lang/<code>/LC_MESSAGES/p2p-chat.po` (a test fails if a line is missing there);
text written by Rust goes through `tr!` in `src/i18n.rs`, every version side by
side. It is only what this client shows: nothing translated goes on the wire,
so the languages, and versions 1.6 to 2.2, talk to each other as before.

## What's new

The first time a release is run, a window lists what it brought. The text is in
`src/news.rs`; `Config::seen_news` remembers the release whose window was
closed. For a new release, change `VERSION` there and the list with it.

## Registering CSAP

CSAP, the administration site, asks for its owner's Peer ID the first time it is
opened, and calls that client directly (`src/link.rs`). The client puts up a
window with a code to compare; a yes is signed with the client's own key. The
window opens only in an administrator's client, or for a site the root has
appointed, so strangers cannot raise it.

## What an administrator can ask a client

CSAP, the administration site in `../cdb-csap`, joins a group as a participant
called `CSAP-<its owner's nickname>`. There is no server to tell it what happened before that, or how
fast people hear each other, so it asks the clients (`src/ledger.rs`), over a
direct connection rather than through the group. A client answers with:

- how long recent messages of each participant took to reach it;
- what it has heard in the current group since it joined: messages, arrivals
  and departures, nicknames, administrative orders - up to 2000 of them, kept in
  memory only and gone when the group is left or the app closed. A message an
  administrator deleted is dropped from there too.

Only the holder of a certificate the root signed for that very Peer ID is
answered, and not after it was revoked. The entries are the originals with their
authors' signatures, which CSAP checks again, so a client cannot invent any.

A build without this refuses the connection and is otherwise unaffected: the
gossip protocol, and its version, are the same.

## Updating everybody

The root can order every client in a group to update (`AdminAction::ForceUpdate`,
a button in the root build of CSAP). The chat counts down ten seconds; then each
client looks for a release where it always does, checks the root's signature on
it, installs it and restarts into the same group, without asking. The order says
only *when*: it names no file and no address. The root's own build ignores it,
since a release would take its key's place, and so do clients before 2.0.

## Updating itself

The Settings tab has an **Updates** section: which build this is, a **Check
now** button, and the three switches that decide how much it does on its own.
With *Check for updates at startup* on — which is the default — the app asks
GitHub for the newest release five seconds after launch and again every six
hours, and says in the chat what it found. With *Install them without
asking* on as well, it goes ahead and fetches it; either way the new build
runs from the next start, and the Settings line offers **Restart now**.

**Only a build the root signed is ever installed.** Every release carries a
detached signature beside it (`<asset>.sig`), made with the root key over the
version and over every byte of the file, and the client checks it against the
public key compiled into itself (`ROOT_PUBLIC_KEY_HEX`) before anything is
replaced. So the download is not what is trusted: a file served by another
account, from another host, or swapped out on the way is either the root's or
it is thrown away unopened. A release published **without** a signature
cannot be installed by this path at all — the app says so and offers the
link, and the file has to be put in place by hand.

That is the whole reason the updater is built on that key rather than on
"GitHub said so": every build carries the public half, and a build somebody
else wrote carries whatever key *they* like, which would hand over the entire
admin story in one step.

The new binary is written beside the running one and renamed over it — on
Unix a running program keeps the inode it started from, so this is safe; on
Windows the running `.exe` is moved aside first and cleared up on a later
start. Nothing is replaced until the whole download is in memory and its
signature has been checked, so an interrupted update leaves the old build
exactly where it was.

Two things it will not do:

- **Replace a copy it cannot write to.** A build run from a `/nix/store`
  path, or installed into `/usr/bin`, cannot swap itself out; the app says
  so *before* downloading anything and the **Copy link** button puts the
  release page on the clipboard.
- **Go backwards.** Only a version higher than this one counts as an update,
  so a release that is re-tagged or re-uploaded as something older is passed
  over, and a signature cannot be lifted off one release and put on an older
  binary — the version it was made out to is part of what it covers.

What it cannot do is make a release *appear*. GitHub can serve an old
"latest", or nothing at all, and the client has no way to tell that apart
from "there is nothing newer" — the signature says a file is the root's, not
that it is the most recent thing the root signed. Everyone staying current
still rests on releases actually being published, which is the same
arrangement as before, only without the copying by hand.

From a terminal, without opening the window:

```sh
p2p-chat --version                 # what this build calls itself
p2p-chat --check-update            # the check the app runs at startup
p2p-chat --check-update --prerelease
```

### Publishing a release the updater will accept

`make-release.sh` does both halves: it builds the client (with the root key
explicitly out of the environment, and checks the bytes it produced), then
signs each artifact with the root build and verifies the signature the way a
client would.

```sh
nix-shell --run './make-release.sh'                            # this machine
nix-shell --run './make-release.sh x86_64-pc-windows-gnu'      # Windows
```

Signing needs the private key, so it needs the root build: the script uses
`./cdb-admin`, or whatever `CDB_SIGNER` points at, and says loudly if there
is none rather than quietly publishing something nobody can install.

Three things have to line up, and the script is built around them:

1. **The version in `Cargo.toml` is what a build calls itself**, and what the
   signature is made out to. Bump it for every release.
2. **The tag has to name that version.** `1.6`, `1.6.0` and `v1.6.0` are all
   read the same way; `nightly` is not a version and is passed over.
3. **The asset names have to be the ones a client looks for**:
   `p2p-chat-<target-triple>` (`.exe` on Windows), which is what the script
   produces, with the plain `p2p-chat` / `p2p-chat.exe` still accepted for
   the releases published before this. Upload the `.sig` files beside them.

Signing and checking by hand, if ever needed:

```sh
./cdb-admin --sign-release release/p2p-chat-x86_64-unknown-linux-gnu 1.6.0
./release/p2p-chat-x86_64-unknown-linux-gnu --verify-release \
    release/p2p-chat-x86_64-unknown-linux-gnu 1.6.0
```

The second line is worth running as itself: it is a client build, with no key
in it, agreeing that the root signed that file.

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

Use the script. It builds with the key explicitly out of the environment,
checks the bytes it produced (refusing to copy a binary that contains the
root secret), and signs each artifact so the updater will accept it — see
[Publishing a release the updater will accept](#publishing-a-release-the-updater-will-accept)
for what has to line up:

```sh
nix-shell --run './make-release.sh'                            # this machine
nix-shell --run './make-release.sh x86_64-pc-windows-gnu'      # Windows
```

Publish only what lands in `release/` — the binaries **and** the `.sig` file
beside each one, under the names the script gave them. Never upload anything
out of `target/`, and never upload `cdb-admin`.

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

Note what that does to the updater: releases signed with the new key are
refused by every client that still has the old one compiled in, and those
copies cannot update themselves out of the situation. A rotation is
therefore a redistribution by hand, exactly as it was before there was an
updater — the first release after one has to reach people some other way.

## Wire compatibility

The protocol version is 7 (`PROTOCOL_VERSION` in `src/net.rs`): v3 added the
message id a deletion names and administrative orders, v4 added the
certificate an order can carry, v5 adds nothing at all — it exists to cut
off builds that trust the root key which was published by accident, since
those clients would otherwise go on obeying whoever holds it, and that one
must never be made backwards compatible — v6 adds the role an author
carries to every message, and v7 again adds nothing, cutting off the builds
that trust the second root key to be published by accident.

A client on an older version is told the peer is running a different build
rather than quietly misreading it, so everyone in a group has to be on the
same version.
