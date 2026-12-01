# Contributing

This repository is the Twine coordinator: the Rust daemon that talks to traders over Nostr and to one Fiber node over JSON-RPC. The Flutter client, the download site, and the push doorbell are separate repositories. A change here should not require a commit in those repos unless the Nostr wire format changed, and that change should say so.

By contributing, you agree that your changes are licensed under the [MIT License](LICENSE) that covers this repository.

## Ways to help

- Report a bug or a confusing part of the trade flow.
- Fix a bug, with a test that fails before the fix.
- Take a small item from the Planned section of [README.md](README.md).
- Improve `DEPLOY.md` or the comments that explain a Fiber timing constant.

Open an issue before a large change: a new kind, a new trade phase, a fee, or a different hold design. A pull request that rewrites the engine without that discussion will be closed.

## Reporting a bug

Search the open issues first. A useful report includes:

- What you did, and what you expected.
- The trade phase when it stopped (`waiting-hold`, `awaiting-route`, `fiat-sent`, and the rest listed in the README).
- `FIBER_NETWORK` (`testnet`, `mainnet`, or `dev`) and the daemon version or commit.
- The relevant log lines. Set `RUST_LOG=debug` if the info log is not enough.

Do not paste secrets. That includes `TWINE_NOSTR_SECRET`, an `nsec`, a Fiber biscuit, a preimage, a payment method account number, or a chat key. A payment hash and a trade id are fine. If you already posted a secret, rotate the key and treat the old one as public.

## Suggesting a change

Read the Planned section before proposing something new. Items there are ordered. A pull request for a later item, while an earlier one is what lets a stranger finish a trade, needs a reason.

Protocol changes need extra care. These are protocol changes:

- A Nostr kind, a `d` tag, or the content of kinds `31420`, `31421`, `31422`, or `31423`.
- An action name (`take`, `fiat-sent`, `resolve`, and the others), a phase name, or a dispute status.
- A deadline, a hold length, or a Fiber lock budget.

Say that in the pull request, and update the README when the public behavior changes. The shipping app and an older hub have no version check yet, so a quiet wire change will strand a client.

## Set up

Install a current stable Rust toolchain. The crate is `twine-daemon`, edition 2024.

```bash
cargo test
cargo fmt --check
```

`cargo test` is the default suite. It uses an in-process Fiber stand-in and recorded `fnn` 0.10.1 JSON-RPC replies. It does not need a node, a relay, or a secret.

To run the daemon locally, export the variables in the Configuration section of the README, then:

```bash
cargo run
```

The live multi-node suite is optional and slow. It needs `ckb`, `ckb-cli`, and a Fiber checkout at v0.10.1. See [tests/e2e/README.md](tests/e2e/README.md).

```bash
make e2e-up
make e2e
make e2e-down
```

Do not commit `tests/e2e/.env`, node logs, `twine.db`, or anything under a local Fiber store.

## Tests

Every pull request runs `cargo fmt --check` and `cargo test`. Add or adjust a test when you change a trade decision, a deadline, a parse, or a database write. Put the test next to the code it covers.

Five tests are `#[ignore]`d. They talk to live Fiber nodes and run under `make e2e`, one at a time. Leave them ignored. Do not point the default suite at a network.

## Where code goes

| Path | Put it here |
| --- | --- |
| `src/app/` | One file per action a client sends. Shared order checks live in `order.rs`. |
| `src/engine/mod.rs` | Startup, dispatch, and the watch loop. |
| `src/engine/hold.rs` | The inbound hold: lock, expiry, refund. |
| `src/engine/route.rs` | The dry-run route check and the phases it moves. |
| `src/engine/payout.rs` | Paying the buyer and settling the hold. |
| `src/engine/rules.rs` | The answers the daemon gives, and the checks those answers share. |
| `src/state.rs` | Which actor may do what in which phase. |
| `src/db/` | Schema in `mod.rs`. One file per table. Dispute columns stay on trades. |
| `src/fiber/` | JSON-RPC and invoice parsing. |
| `src/nostr.rs` | Gift wrap, relays, and the public events this daemon signs. |
| `src/types.rs` | Wire names and payloads. |
| `src/constant.rs` | Timings, kind numbers, and the Fiber comments that say why a number exists. |
| `src/main.rs` | Process startup only. Trade behavior does not go here. |

`src/lib.rs` exports what the binary needs: `Config`, `Phase`, `PublishedSolver`, and `CKB_RATE_POLL_SECS`. Do not glob-export a module from the crate root. `db`, `engine`, `fiber`, `nostr`, and `price` stay public because the binary uses them.

## Rules a change has to keep

The coordinator never holds fiat, and it never holds a key that can spend locked CKB. The buyer mints the preimage. The daemon learns it only by paying the buyer's invoice, then uses it to settle the hold. A change that lets the hub settle first, or that stores the preimage before that payout, will not be merged.

A few more:

- Cancel is allowed only while the hold is still unpaid.
- Fiat opens only after Fiber reports a route. The route check is `send_payment` with `dry_run: true`. It must not send the payment.
- A `fiat-sent` report is kept even if the route disappears afterward.
- The daemon does not read trade chat. It stores the buyer's sealed chat key so it can resend it, and it has no key that can open that seal.
- The daemon key cannot be a solver. A read solver cannot `resolve`.
- Fiber timing comments in `constant.rs` stay. They record which Fiber constant a number comes from. Do not replace them with a restatement of the arithmetic.
- Match every variant of a phase, an action, or a probe result. Do not add a wildcard to silence a new case.

## Style

Format with `cargo fmt`. Imports go at the top of the file. A comment says why, in a sentence or two, or it does not get written. Do not add a docstring that repeats the function name.

Prefer the crates already in `Cargo.toml`. A new dependency needs a reason. Do not add a crate to format a string or to hash bytes the standard library already handles.

Log with `tracing`. Do not log a secret, a preimage, an invoice payment secret, or a chat key.

## Pull requests

One change per pull request. The description should say why the change exists and how you tested it. Link the issue if there is one.

Before you open it:

```bash
cargo fmt --check
cargo test
```

If you touched a deadline, a Fiber lock, or a live node call, also run `make e2e` when you can, and say if you did not.

Keep the diff to the files the change needs. Do not reformat unrelated code, and do not commit generated databases, `.env` files, or key material.

## Security

Do not open a public issue for a vulnerability that could leak a key, reveal a preimage, or settle a hold without paying the buyer. Use [GitHub private vulnerability reporting](https://docs.github.com/en/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability) for this repository. Include the phase, the call, and the result. Leave out live secrets.
