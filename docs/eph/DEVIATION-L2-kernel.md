---
scope: L2
summary: "DEVIATION register — reality ledger for the mail-kernel specs (docs/kernel/, revised L2-optimism and L1-backend). One row per divergence between the specified kernel and the code at HEAD 69b1e7b. Rows open with the 2026-12-14 spec revision and close when the code lands and the spec's [::state] marker is removed."
modified: 2026-12-15
reviewed: 2026-12-15
lifecycle: ephemeral
type: DEVIATION
state: open
depends:
  - path: docs/kernel/L1-kernel
  - path: docs/kernel/L2-authored-mail
  - path: docs/kernel/L2-intents
  - path: docs/kernel/L2-sync
  - path: docs/backend/L2-optimism
  - path: docs/backend/L1-backend
dependents: []
---

# DEVIATION — Mail kernel (reality ledger)

The specs carry the intended kernel. This file records how the code differs
from it today. Reality is never edited back into a spec.

Evidence comes from the architecture review of 2026-12-14 (HEAD `69b1e7b`).
Line numbers are as of that commit.

Row lifecycle: `open` (spec written, code lags) → `landing` (migration in
flight) → `closed` (code matches spec, `[::state]` marker removed, spec
`reviewed` bumped).

## Rows

| Row | Spec section | Current state (reality) | End state (intent) | Status |
|-----|--------------|--------------------------|--------------------|--------|
| K1 | kernel/L1-kernel §1–§2 | No kernel crate. Lifecycle decisions are spread through async service code: `domain-service/src/service/outbox/{queue,flush,settle,draft,push}.rs`, `service/replay.rs`, `service/sync_ops.rs`. | `posthaste-kernel`: pure `step`/`view`; the service is a shell that commits and executes. | open |
| K2 | kernel/L1-kernel `step-total`, `no-side-flags`; backend/L1-backend §6 | `Operation` is a flat struct (`domain-model/src/model/outbox.rs:206`): `state`, `attempts`, `last_error`, `send_at`, `hold_until_mono`, `payload: Value` + `kind`. `OperationState::can_transition_to` (`:114`) has no production caller. `update_operation_state` (`store/src/outbox.rs:346`) is an unguarded `UPDATE`; `mark_operation_settled` (`:419`) has no predecessor check. State is written from about 12 sites in 5 files. | Typed machine enums; one transition `match`; illegal events rejected. | open |
| K3 | kernel/L1-kernel §3 `single-commit`, `effects-reissuable` | One send spans about 5 write transactions (claim, provider call, settle, overlay, event, then adoption, alias, and remove). Effects are not persisted before execution. Crash recovery relies on the next sync healing the gap. | State, effects, and view diff commit in one transaction; effects run after commit and are re-issuable. | open |
| K4 | kernel/L1-kernel §4 `time-as-input`; kernel/L2-authored-mail `held-is-state` | The held phase is derived: `Pending ∧ attempts == 0 ∧ (send_at ∨ hold_until_mono)` (`replay.rs`, `send_is_held`). The flusher compares clocks to decide readiness. The snooze scheduler takes a wall-clock `now` (`mutation.rs:257`). | `Held` state left on a `Tick`; snooze returns on a `Tick`; the kernel reads no clock. | open |
| K5 | kernel/L2-authored-mail §1; backend/L2-optimism "Identity" | The frontend mints the compose key (`useComposeAutosave.ts`). `draft_alias` rotates key → provider id (about 7 set and 3 remove sites). Sends use a `send-<uuid>` entity and a `send_alias` table, adopted by `rfc_message_id LIKE 'token%'`. `reconcile_operation_entity_id` rewrites op entity ids. Resolution falls back silently via `unwrap_or(key)`. | Backend-minted `LocalId`, never rewritten; provider ids as state attributes; exact `Message-ID` / `authored_local_id` lookup; no alias tables. | open |
| K6 | kernel/L2-authored-mail §2–§3; backend/L2-optimism "Two kinds" | A draft is a sequence of `DraftCreate`/`DraftUpdate`/`DraftDelete` ops. A `Send` op consumes it through `payload.draft_id`, in three places (gateway at `outbox/push.rs:195–225`, `settle_content_op_overlay` at `outbox/draft.rs:495`, and the fold). **Live regression:** `draft_send_consumption` tests fail; the consumed draft stays in Drafts after send. | One authored entity per message; send is a transition; disposal of the draft copy is part of the send command only. | open |
| K7 | kernel/L1-kernel §6 `view-single-writer`; backend/L2-optimism "Three planes"; backend/L1-backend §4 | 28 manual `refresh_message_overlay` / `replay_account_overrides` call sites in 10 files. `settle_content_op_overlay` writes tombstones and removals directly. The overlay port exposes raw write methods. There are two folds: replica-core for assertions and bespoke entity folding in `replay.rs`. Conversation projections ignore the overlay. | One `view()`; the overlay is written only from its diff, in the commit, through `OverlayWrite`. | open |
| K8 | kernel/L2-intents §1 `intents-are-deltas`, `no-full-set-writes` | **Data-loss risk.** `AddToMailbox`/`RemoveFromMailbox` are read-modify-write into a full `ReplaceMailboxes` (`mutation.rs:320–360`). They are pushed to JMAP as a whole `mailboxIds` value with `expected_state = None` (`outbox/push.rs:249`), which erases concurrent remote label changes. Unsnooze writes `[inbox]` only (`mutation.rs:281`), stripping labels. | Delta intents; JMAP patch paths; IMAP `±FLAGS` / `MOVE` / `±X-GM-LABELS`. | open — folded into the kernel migration (owner, 2026-12-14: the app is not a daily driver, so no interim fix) |
| K9 | kernel/L2-intents §2–§3 `finite-retry`, `per-target-order` | Ordering and flushing are per account. A transiently failing op has no attempt cap or backoff, so one poisoned op can wedge the account's outbox (BE-H2, open since 2026-07). | Per-message ordering; finite retry with backoff, then `Rejected`. | open |
| K10 | kernel/L2-intents §4 `one-retire` | Work leaves the log through several mechanisms: readback settlement removal (`settle.rs:77`), causal truncation, `adopt_sent_copies` (`sync_ops.rs:535`, which also enqueues a new mutation from inside a sweep), and hand-written tombstones. | One retire function with a `Retirement` reason. | open |
| K11 | kernel/L2-sync §1–§4; backend/L1-backend §3 | The IMAP gateway ignores the `cursors` argument (`imap/src/gateway/mail_gateway.rs:7,21`) and reads its own state from an embedded `MailStore`. `SyncBatch` is a JMAP/IMAP union whose deletion behaviour depends on flags. Two apply pipelines exist (streamed and batch). Full resync strips a JMAP cursor and is a no-op on IMAP. | Stateless adapters; opaque checkpoints; `RemoteDelta` with `CompleteIdSet`; one applier. | open |
| K12 | kernel/L1-kernel §5 | Id newtypes are open (`pub String`, `Default`, `From<&str>`); keywords and roles are strings beside unused enums; timestamps are `String`; settlement is a product of `Option`s. | Private-field ids without `Default`; `MessageRef`; typed `Keyword`, `MailboxRole`, timestamps; `ProviderOutcome` sum type. | closed — 2026-12-15, plan step 2: ids are closed (private field, no `Default`, fallible construction), `Keyword` and `MailboxRole` are typed on records, and `Timestamp` has one sortable stored form. `MessageRef`/`LocalId` moved to K5 (the L1-kernel §5 marker now points there); `ProviderOutcome` lands with the kernel (step 3) and the adapters (step 6); the `Option`-product settlement is deleted with the outbox (step 5). |
| K13 | backend/L1-backend §5 | `supervisor.rs` (1,954 lines) keeps runtime state in six maps, two epoch counters, a coalescer reset by hand after timeouts, and about 12 `mark_*` writers. The push ladder is locals inside `async_stream!`. A breaker probe cancelled by a deadline can leave `HalfOpen` stranded (`provider-call/src/breaker.rs:83`, unproven). | `AccountRuntime` and `PushState` reducers; derived health; the breaker records cancelled probes. | open |
| K14 | kernel/L1-kernel `model-checked` | One property test in the workspace (`store/src/tests/prune_floor_guard.rs`); no reference model; no simulated provider. CI was red from 2026-07-19 to 2026-12-14; it is now green on `main`, runs inside the nix devshell, and its 9 jobs are required checks. | Reference model plus `SimProvider` with fault injection; state-machine property tests over every MUST. | open |
