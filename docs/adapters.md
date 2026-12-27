# Writing a network adapter

For a person or an agent adding a network, or a large part of one. The outline and the pull
request rules are in [CONTRIBUTING.md](../CONTRIBUTING.md); what an adapter owes the rest of the
app is in [architecture.md](architecture.md), "What an adapter must do". This page says where to
look, what to do first, and what goes wrong.

## Which adapter to read

Read the one closest to your network before you write anything.

| Your network has | Read | Why |
| --- | --- | --- |
| Servers people run themselves | `mattermost.rs`, `fluxer/api.rs`, `fluxer/signin.rs` | The address is part of the session and of the account id. Two servers are two accounts. |
| Discord's ideas (servers, roles, channel overwrites) | `fluxer.rs`, `fluxer/model.rs` | Shows which of Discord's types can be reused, and where a likeness ends. |
| REST and one websocket | `mattermost/`, `fluxer/gateway.rs` | One thread waits in the kernel for the socket, a queued frame or the next heartbeat. |
| A library with its own transport | `telegram/wire.rs`, `signal/wire.rs` | The library sits behind a `Wire` trait, so a test scripts it (`fake.rs`). |
| A web sign-in with cookies | `slack`, `teams`, `crates/login` | The page runs in the `login` program, never in the shell. |
| A sign-in in the system browser | `tiny/signin.rs` (a redirect to `127.0.0.1`), `fluxer/signin.rs` (a code the server is asked about) | No embedded page, so passkeys and single sign-on work. |
| A QR or phone code | `signal`, `telegram`, `messages` | A `signin.rs` step function over `SignInStep`. |

| Calls over | Engine in `mediad` | Used by |
| --- | --- | --- |
| Discord voice (UDP, DAVE) | `gateway.rs`, `session.rs` | Discord |
| WebRTC, one offer from us | `tiny.rs` | Tiny |
| A LiveKit room | `livekit.rs` | Fluxer |

If your network hands out LiveKit tokens, you need `Context::livekit_voice` and no new engine.

## Before the first line

Answer these from the network's own source or documents, and write the answers at the top of the
module:

1. **What can the token do?** An OAuth2 token is often allowed to read a profile and nothing more.
   Fluxer's cannot read a message, open the gateway or join a call, so OAuth2 looks right and
   leads nowhere. Find the route that sends a message and read what it accepts.
2. **What does the session give at once, and what must be asked for?** Members, presence and
   history are asked for only when they are on screen. Nothing is crawled.
3. **What stops a wrong server from getting the session?** Decide which origins may see it, in one
   function, and test lookalikes (`https://host.evil.net`, `https://host@evil.net`, `..`).
4. **What is the license of what you read?** Facts about a protocol may be used. Code under a
   license that does not fit MIT may not be copied.
5. **Does an SDK fit?** chatd takes no new async runtime and no second TLS stack. A models crate
   often fits when the client crate does not: Fluxer uses `neptunium-model` for what it sends.

## An order that works

Each step can be seen working before the next.

1. `protocol::Network` and every `match` the compiler then names. An adapter that only answers
   `unsupported` builds and shows in the demo.
2. `accounts`, `without`, `combine` and the session's shape, with tests. A session is a credential:
   its `Debug` prints none of it, and its pattern is in `protocol::redact`.
3. Sign-in, against a fake server in `crates/chatd/tests/<network>.rs`. Build the fake now: every
   later step uses it.
4. The connection, then the tree (`Context::spaces`, `Context::tree`, `Context::conversation`).
5. History (`Command::Backfill`, `History`, `HistoryAfter`, `HistoryAround`) and live messages.
6. Sending (`Send`, `SendWith`, `Context::sent`), then edit, delete, reactions, read marks.
7. `Context::capabilities`, last for each feature: the shell draws a button for what is said there,
   so say it when it works. Then the column in `parity.rs`.
8. Calls. Signalling stays in the adapter and media in `mediad`.
9. An `e2e/scenarios/<id>` that drives the real app against a loopback server.

## What costs time

- **A lock taken twice.** `*lock(&a) = f(lock(&a).x)` waits for itself forever: a guard made inside
  a statement lives to the statement's end. So does one made in the head of an `if let` or a
  `match`, and one behind a `let x = &mut lock(&a).b`, which lives as long as `x`. Take what you
  need out of it, then go on. Never hold a lock across a request.
- **A new session is not a resumed one.** After a resume the network keeps what you told it. After
  a new session it has forgotten the subscriptions and the call. Ask for both again.
- **Events before their cause.** A server may tell you of a message before it answers the request
  that sent it, and of a voice seat before the voice state. Accept either order.
- **A seat that comes after you left.** Give it back, or the network shows you in a call you are
  not in.
- **Ids are strings.** A 64-bit id does not fit a JavaScript number, and some servers send both.
  Check an id before it goes into a path.
- **Names arrive late.** Many networks send a message with an id only. Use `ctx.people` as names
  come, and ask for the missing ones together.
- **One field of an unknown shape** must not lose the message. Decode part by part.
- **A whole list where you expect a change.** Fluxer takes all of a server's mute rules in place of
  the ones it has. Send one and the others are gone.
- **An empty body.** A `PUT` with no body and no length is sent in chunks, and some proxies refuse
  it. Send an empty one.
- **A test that reaches the real thing.** With `TINYCLIENT_DIR` set the credential store is not
  touched. A browser is: put a script named `xdg-open` and `open` first in `PATH`
  (`tests/fluxer.rs`).

## Checks

```sh
cargo test -p chatd --lib <network>
cargo test -p chatd --test <network>
cargo test -p chatd --lib parity
```

`TINYCLIENT_TEST_LOG=1` shows chatd's log in a test that starts it. Look for a credential in that
log, and have a test that does.

Say in the pull request what was not tried against the real network. A fake proves that the
adapter does what you think the network wants, not that the network wants it.
