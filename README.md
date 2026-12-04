# Twine

Twine is a non-custodial peer-to-peer desk for Nervos CKB. Traders pay each other in fiat outside the protocol. CKB stays in each trader's own Fiber wallet. The coordinator never holds fiat and never holds a key that can spend locked CKB.

This repository is the coordinator:

| Piece | What it is |
| --- | --- |
| `twine-daemon` | Rust trade engine. Talks to traders over Nostr and to one Fiber node over JSON-RPC. |
| `docker/` | Fiber (`fnn` 0.10.1) image used by the operator hub. |
| `DEPLOY.md` | VPS install for Fiber and the daemon. |

Related repos: [twine-push](https://github.com/chukwuma619/twine-push) (content-free FCM doorbell), the [Flutter client](https://github.com/chukwuma619/twine_app), and the early [twine-web](https://github.com/chukwuma619/twine-web) download site.

Licensed under the [MIT License](LICENSE). Contributions follow [CONTRIBUTING.md](CONTRIBUTING.md).

## How a trade works

1. The seller posts CKB for sale: a price, a local currency, min and max, and one payment-method label. The label is public. The account number is sent in the trade chat once fiat opens, and the daemon does not store it. One trade can be open on a post.
2. The buyer mints secret `S_b` on their own Fiber node and takes a slice with a payout invoice under `H(S_b)`.
3. The daemon creates a hold invoice under the same hash. It stores no preimage. The coordinator (`TWINE_COORDINATOR_FEE`, a percent from 0 to 10, default 0) is split in half and frozen on the trade. The buyer's invoice is the trade minus their half. The seller locks the trade, plus their half, plus Fiber's routing budget on that invoice (`0.5%`, or `2%` for a trampoline invoice). The payout's fee cap is that routing budget, so Fiber cannot spend the coordinator as routing. The hub keeps both halves only after the buyer is paid and the hold is settled. A cancel, an expiry, or a refund returns them with the rest of the hold. A trade under 100 CKB is refused.
4. The seller pays that hold from their own node. The daemon then asks Fiber whether the buyer invoice has a route, with `send_payment` and `dry_run: true`. That call builds a path. It does not send the payment.
5. Fiat moves bank-to-bank outside Twine. The buyer marks it sent. The seller releases. The hub pays the buyer's invoice, learns `S_b`, arms the watchtower, and settles the hold.
6. If nobody settles, Fiber's timelock returns the CKB to the seller.

Fiat opens only when a route comes back. Otherwise the trade stays `awaiting-route` until the buyer sends the same invoice again. A `fiat-sent` report is kept even if the route disappears afterward; recovery then waits in `awaiting-invoice`. Either party can cancel while the hold is still unpaid. After it locks, cancel is refused.

A plain hold lasts 48 hours. A trampoline hold lasts 68 hours. An unpaid hold expires after 1 hour. The buyer can mark fiat sent only while a 2-hour release grace, a 4-hour solver window, and Fiber's routing time are still left. That routing time follows the inbound channel claim margin and the buyer invoice's lock, and is at least 30 minutes. An invoice with an expiry has to stay payable through the hold. An expired one cannot be replaced, so the hold refunds.

### Phases

```
waiting-hold → awaiting-route ⇄ waiting-fiat → fiat-sent → releasing → settled
                     ↑                │              │            │
                     └────────────────┘              │            └→ awaiting-invoice → releasing
                                                     ↓
                                              refunding → expired
```

`canceled` is an unpaid hold that a party cancelled. Fiber reports `Expired` only for an unpaid `Open` invoice past its wall-clock expiry. A locked hold stays `Received` until it is settled or the inbound TLC leaves the channel. Once the trade window has ended and that TLC is gone, the trade moves `refunding` → `expired` and the slice returns to the book.

## Disputes

A dispute sits beside the trade phase. It does not change the phase. An instance with no solver refuses one.

`TWINE_ADMIN` appoints solvers. Kind `31421` publishes the list and the 4-hour window. The daemon key cannot be a solver. A read solver can take a case and cannot `resolve`. A read-write solver can take the case from a read solver, which drops the old seal and issues a new challenge. `resolve` is accepted only from the read-write solver who holds the case.

Opening a dispute asks each party one question, inside the gift wrap they already receive. The daemon does not keep a key that can read the answer, and it does not assign itself. One solver sends `take-dispute`, the status becomes `in-progress`, and only the buyer's copy carries a one-time challenge. The app seals this trade's chat key to that solver. The daemon stores the ciphertext so it can resend it. Kind `4243` is the trade chat. Kind `4244` is the private thread with that solver. The daemon can read neither.

The solver can award the buyer, refund the seller when the buyer did not pay (`buyer-unpaid`), or record `fiat-owed` when the fiat arrived and the CKB still cannot be delivered. A buyer award or `fiat-owed` needs the sealed chat on file and the challenge returned. The award closes only after the payout has been accepted. If the payout cannot start, the dispute stays open.

`fiat-owed` is written when the seller releases into a path that still cannot deliver after fiat arrived, when the solver records it, or when the solver window ends with fiat marked sent and no decision. A resolve that arrives after that window, before the record is written, is stored as `fiat-owed` whichever winner the solver names. A later decision does not replace it, and release is refused. The Fiber refund still happens.

The solver cannot post, take, or replace the payout invoice. A replacement invoice has to name the same payee and trampoline as the hold. A dispute opened before fiat is marked sent still ends at the fiat deadline. A fiat-sent report during a dispute starts the release clock and leaves the dispute open. The seller can still release while it is open, once fiat instructions were offered and a payout invoice is on file.

## Nostr

| Kind | Purpose |
| --- | --- |
| `1059` | NIP-59 gift wrap. Signed by a one-time key. |
| `4242` | The rumor inside that wrap. The content is the action or the reply. |
| `31420` | Public addressable sell order. `d` tag is the order id. |
| `31421` | Public Fiber node announcement: pubkey, listen addresses, solver list, solver window, `coordinator` (a percent from 0 to 10), and optional `capacity` (open CKB channels and max/total outbound and inbound shannons). `d` tag is `fiber-node`. |
| `31422` | Public trade outcome (`settled`, `fiat-owed`, `buyer-unpaid`, `unresolved`). `d` tag is the trade id. `resolution` says whether a settled trade was a seller release or a solver award. |
| `31423` | Public CKB/fiat rates. `d` tag is `ckb-rates`. |
| `4243` | Trade chat. Signed by the sender. NIP-44 under a key derived for that trade. The `t` tag is the trade id. The daemon is not a party to it. |
| `4244` | Private thread between one party and the human solver. The daemon does not subscribe to it. |

## Architecture

```
twine-app ──NIP-44──► Nostr relays ◄──NIP-44── twine-daemon ──JSON-RPC──► fnn (Fiber)
     ▲                    │                         │
     │                    │                         └── SQLite
     └──── FCM wake ── twine-push (watches #p tags)

twine-web server ──bearer token──► 127.0.0.1:8231 /donate ──JSON-RPC──► fnn
```

Traders pay holds and receive payouts on their own Fiber nodes, often via [Fiber Studio](https://getfiberstudio.com). The hub node is where hold invoices are locked. Wallets open channels to it. The daemon pays the buyer's invoice. It does not open, fund, or rebalance a channel. Routing budget that a direct channel does not spend stays in the hub channel. Both halves of the coordinator, when one is set, stay there only after that payout settles the hold.

SQLite stores orders, trades, and processed events. The preimage is removed from the daemon database after settle. The watchtower copy remains for channel safety. A trampoline payout passes the invoice string, so Fiber copies the payment secret, plus `trampoline_hops` when the invoice has a hint. The local decoder is the fallback when Fiber refuses an unknown attribute. The dry-run route check uses the same payment.

## Configuration

Export these before `cargo run`. On a VPS, systemd loads the same variables. See [DEPLOY.md](DEPLOY.md).

| Variable | Required | Meaning |
| --- | --- | --- |
| `TWINE_NOSTR_SECRET` | yes | Daemon Nostr key. Hex or `nsec`. Startup logs the matching `npub`. |
| `TWINE_RELAYS` | yes | Comma-separated websocket URLs. At least one. |
| `TWINE_RPC` | yes | Fiber JSON-RPC URL, for example `http://127.0.0.1:8229`. |
| `TWINE_RPC_TOKEN` | yes | Biscuit for that RPC, sent as `Authorization: Bearer`. |
| `FIBER_NETWORK` | no | `testnet` (default), `mainnet`, or `dev` (local e2e). Selects invoice currency `Fibt`, `Fibb`, or `Fibd`. |
| `TWINE_ADMIN` | no | Nostr pubkey allowed to add, remove, and change solvers. Hex or `npub`. Empty means nobody can appoint a solver, so disputes are refused. |
| `TWINE_COORDINATOR_FEE` | no | Percent of the trade the hub collects. `10` is 10%. Default `0`. The maximum is `10`. Published on kind `31421` as `coordinator`. The app shows that percentage. Split in half: the buyer invoices less, the seller locks more. The percent is saved on the trade when it opens. The hub keeps both halves only after the buyer is paid. |
| `TWINE_DB` | no | SQLite path. Default `./twine.db`. |
| `TWINE_DONATE_TOKEN` | no | Bearer secret for the website server. Unset leaves donations off. At least 32 characters, no whitespace. Generate with `openssl rand -hex 32`. This is not `TWINE_RPC_TOKEN`. |
| `TWINE_DONATE_BIND` | no | Loopback address for donation invoices. Default `127.0.0.1:8231`. Any other address is refused. |

The website server sets `TWINE_DONATE_URL` to that address, for example `http://127.0.0.1:8231`, and the same `TWINE_DONATE_TOKEN`. Neither name is `NEXT_PUBLIC_`, so the browser does not receive them.
| `TWINE_COINGECKO_API_KEY` | no | Demo key sent as `x-cg-demo-api-key`. Empty uses the keyless API, which shares an IP rate limit. |
| `RUST_LOG` | no | Tracing filter. Default `info`. |

## Develop

```bash
cargo test
cargo run --release
```

`cargo run` reads the variables above from the environment. `cargo test` uses an in-process Fiber stand-in and recorded `fnn` 0.10.1 JSON-RPC replies. It does not need a node or a secret.

Live Fiber coverage is a separate multi-node harness: local CKB and three `fnn` processes (hub, seller, buyer). See [tests/e2e/README.md](tests/e2e/README.md).

```bash
make e2e        # start nodes, then cargo test -- --ignored
make e2e-down   # stop nodes
```

## Layout

| Path | What it is |
| --- | --- |
| `src/app/` | One file per action a client sends. |
| `src/engine/` | The trade. `hold.rs`, `route.rs`, and `payout.rs` split the work. `rules.rs` is the shared answers. |
| `src/state.rs` | Which actor may act in which phase. |
| `src/donate.rs` | Loopback listener. The website creates a Fiber receive invoice here. |
| `src/db/` | SQLite. Schema in `mod.rs`, one file per table. |
| `src/fiber/` | Fiber JSON-RPC and invoice parsing. |
| `src/nostr.rs` | Gift wrap, relays, and the public events this daemon signs. |
| `src/price.rs` | CKB/fiat rates. |
| `tests/e2e/` | Multi-`fnn` harness wrapping a Fiber v0.10.1 checkout. |
| `docker/` | Fiber node image. |
| `config/` | Fiber config templates used with the image. |
| `DEPLOY.md` | VPS install for the daemon and Fiber. |

## Not in this repo yet

There is no rating aggregate, no bond, no UDT market, and no `twine-cli`. A coordinator image is in `docker/Dockerfile.daemon` alongside the Fiber node image in `docker/Dockerfile`.

Next, in order:

1. Let the Flutter client read hub `capacity` on kind `31421` before a take. The dry-run after the hold locks stays the check that opens fiat.
2. Per-method fiat windows that still leave the release grace, the solver window, and the Fiber routing buffer.
3. Client trust from kind `31422` (settled count, completion, time to pay, time to release), and a separate solver app. The trading app does not appoint solvers or send `resolve`.
4. A protocol version, hub health on kind `31421`, ad expiry, and maintenance mode.
5. `twine-cli`, then an optional MCP server in front of it. The CLI holds no Fiber key. No tool pays an invoice.
6. A public book and hub directory on twine-web. UDT markets wait until mainnet public nodes actually hold those assets.
7. `hop_hints`, Fiber websocket updates, relay failover, encrypted receipts, and external signers.

Later, once people are trading: a third-party audit before serious mainnet money, buy-side ads, a dispute assistant that never moves funds and never awards, and reputation across hubs a client already trusts. The hold stays one buyer-minted hash, and one hub keeps one published solver.
