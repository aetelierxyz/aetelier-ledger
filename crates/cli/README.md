# aetelier-ledger-cli

Inspect Aetelier token balances and buy token bundles and 30-day passes with USDC over x402 on Solana.

Every command prints exactly one JSON object on stdout, including errors; `--help` and `--version` print plain text. Prompts, warnings and the memo of a prepared payment go to stderr.

## Install

Release binaries for macOS arm64 and Linux x86_64 and arm64 are attached to each [release](https://github.com/aetelierxyz/aetelier-ledger/releases); the [repository README](../../README.md#install) shows how to download and verify them. From source, with Rust 1.89 or later:

```bash
cargo install --locked --git https://github.com/aetelierxyz/aetelier-ledger --tag v0.0.5 aetelier-ledger-cli
```

## Commands

| Command | What it does | Needs |
|---|---|---|
| `catalog` | Bundles, 30-day passes, card plans and prices | nothing |
| `status` | Whether USDC top-ups are `operational`, `degraded` or `disabled` | nothing |
| `balance` | Token balances and entitlements | API key |
| `history [--limit N] [--offset N]` | Ledger entries, newest first | API key |
| `limits` | Your rolling 24 h top-up cap, what is committed and left, when the next amount frees up, open intents and prepares left | API key |
| `buy <sku> [--yes] [--wait S]` | Pays for a bundle or a 30-day pass and waits for settlement (default 180 s) | API key, keypair, network |
| `receipt <memo> [--wait S]` | Receipt of a top-up, optionally waiting for a final state | API key |
| `topups [--state S] [--limit N] [--before T]` | Your top-ups, newest first | API key |
| `topups --signature SIG` | The top-up paid by one transaction | API key |
| `whoami` | Whether your API key is live, its id and when it expires | API key |
| `keygen <path>` | Writes a new payer keypair readable only by you; never overwrites | path |
| `address [--network N]` | Payer address and, with a network, its USDC balance | keypair |

- `catalog`, `status`, `balance`, `history`, `limits`, `topups` and `whoami` print the server's JSON unchanged.
- `topups --state` takes `open`, `expired`, `settling`, `settled` or `failed`; `--limit` takes 1 to 100 and the server's default is 20. To read the next page, pass a page's `next_before`, when it is not null, as `--before`.
- `--signature` finds the top-up behind a transaction signature, for example one seen in the payer wallet. It cannot be combined with the other filters.
- Against a server without these routes, `limits`, `topups` and `whoami` exit 1 with `not_supported`.
- A read answered 429 or 503 is tried up to three times, after its `Retry-After` (5 s when absent, 30 s at most); one refused with `x402_disabled` exits 6 at once.

## Settings

A flag wins over its variable.

| Setting | Flag | Variable | Default |
|---|---|---|---|
| Base URL | `--url` | `AETELIER_URL` | `https://aetelier.xyz` |
| API key | none | `AETELIER_API_KEY` | none |
| Payer keypair file | `--keypair` | `AETELIER_PAYER_KEYPAIR` | none |
| Network | `--network devnet\|mainnet` | `AETELIER_NETWORK` | none |
| Solana RPC | `--rpc-url` | `AETELIER_RPC_URL` | public endpoint of the network |

- `--url` and `--rpc-url` must use https, or http on a loopback host.
- The Solana RPC must serve the chosen network. `buy` and `address --network` ask it for its genesis hash and refuse an RPC on another cluster with `rpc_network_mismatch` (exit 1).
- The API key is created in the web app under Settings, API keys.
- The keypair file is a Solana CLI JSON byte array. Files readable by group or others are refused.
- The payer wallet needs USDC only; transaction fees are paid by the facilitator.
- On mainnet, `buy` pays only the Aetelier treasury `74voCLtQkUTUU51pKC3zf38wCmbnE6rNmt284pWGsFNf`, built into the binary.

## What `buy` checks before signing

- The bundle or pass and its price come from `catalog`; the prompt shows bundle or pass, price, network, payer and, for a non-default URL, the host. `--yes` skips the prompt; without a terminal and without `--yes` the purchase is refused.
- With a reachable RPC on the chosen network, a missing USDC account or a short balance stops the purchase before anything is created; an unreachable RPC only prints a warning.
- A prepare refused with `x402_rate_limited`, `KEY_CHECK_UNAVAILABLE` or another 503 is sent once more after its `Retry-After` (5 s when absent), if that wait is 60 s or less. `x402_disabled`, `x402_too_many_open_intents` and the 24 h caps are never retried. Nothing is signed before a prepare succeeds.
- The server's payment requirements must name the chosen network, the USDC mint of that network, the confirmed amount, the prepared memo and a fee payer other than you, and the signing window must still be open.
- The transaction is rebuilt locally from those requirements and signed only if it is byte-for-byte identical to the one the server prepared.

## 30-day passes

A plan can also be bought in USDC as a 30-day pass, `pass_dev_30d`, `pass_pro_30d` or `pass_max_30d`. It credits the same units and gives the same features as the monthly plan for 30 days, and it does not renew. Buying the same pass again adds 30 days and credits its units again. A pass cannot be bought if the plan would then end more than 90 days after the day of purchase. An account can hold only one plan at a time, and a monthly plan whose renewal payment has failed still counts as one.

## After the payment is sent

- Right after prepare, before signing, `buy` prints the memo to stderr on a line of its own, exactly `memo: <memo>`, followed by a line of advice; `sed -n 's/^memo: //p'` on the saved stderr extracts it. If the run is interrupted, `receipt <memo>` tells whether the payment landed; run it before buying again.
- A submitted payment is never retried automatically.
- The receipt must show the memo, sku, units and amount bought. Anything else exits 2 with `receipt_mismatch` and the memo: check `receipt <memo>` before buying again.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Settled, or the read succeeded |
| 1 | Usage or configuration error |
| 2 | Refused for safety, or declined; after paying, a receipt that does not match the purchase (`receipt_mismatch`): read `receipt <memo>` before buying again |
| 3 | Not authorised (401, 403) |
| 4 | Payment rejected or expired, not enough USDC, or a pass that cannot be bought (`x402_card_plan_open`, `x402_other_pass_active`, `x402_pass_too_far_ahead`): nothing is charged |
| 5 | Pending: still settling, or the outcome after submitting is unknown (no answer, 5xx); run `receipt <memo>` |
| 6 | Temporary failure before any payment was sent (429, 5xx, network); safe to retry, after `retry_after_secs` when given |
| 7 | Limit reached: the account's or the service's rolling 24 h top-up cap (`x402_user_cap_reached`, `x402_service_cap_reached`); the same purchase is refused until `resets_at`, when given; `limits` shows what is left on the account |

Errors print `{"error":{"code","message","http_status","memo","retry_after_secs","resets_at"}}`. `http_status` and `memo` appear when known, `retry_after_secs` when the server sent `Retry-After`, and `resets_at` (RFC 3339, UTC) when the server says when a cap frees enough for the purchase. `receipt` prints the server's reply and exits 0, 4 or 5 by state; a state or failure this version does not know exits 5 and is printed as the server sent it.

## Example

```bash
mkdir -p ~/.config/aetelier
aetelier-ledger-cli keygen ~/.config/aetelier/payer.json
export AETELIER_API_KEY=<API key> AETELIER_PAYER_KEYPAIR=~/.config/aetelier/payer.json AETELIER_NETWORK=mainnet
aetelier-ledger-cli address
aetelier-ledger-cli limits
aetelier-ledger-cli buy data_5000
aetelier-ledger-cli balance
```

`address` prints the payer address and its USDC balance on mainnet. Fund that address with only the USDC you mean to spend: every purchase needs the keypair's signature, so its balance bounds what can be bought. `buy data_5000` pays 50 USDC for 5,000 data tokens after the prompt; with `--yes` it runs without one.
