---
scope: L2
summary: "DEVIATION register — reality ledger for the mail-kernel specs (docs/kernel/, revised L2-optimism and L1-backend). One row per divergence between the specified kernel and the code at HEAD 69b1e7b. Rows open with the 2026-12-14 spec revision (end states revised 2026-12-15 for the pipeline design) and close when the code lands and the spec's [::state] marker is removed."
modified: 2026-12-15
reviewed: 2026-12-15
lifecycle: ephemeral
type: DEVIATION
state: open
depends:
  - path: docs/kernel/L1-kernel
  - path: docs/kernel/L2-algebra
  - path: docs/kernel/L2-port
  - path: docs/kernel/L2-planner
  - path: docs/kernel/L2-authored-mail
  - path: docs/kernel/L2-driver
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
| K1 | kernel/L1-kernel §1–§3; kernel/L2-algebra | No kernel crate. Lifecycle decisions are spread through async service code: `domain-service/src/service/outbox/{queue,flush,settle,draft,push}.rs`, `service/replay.rs`, `service/sync_ops.rs`. | Pure units (`posthaste-algebra`, `-planner`, `-send`, `-port`) and one driver per account (`posthaste-driver`); the service hosts them. | open |
| K2 | kernel/L2-authored-mail §3; kernel/L2-planner §5; backend/L1-backend §6 | `Operation` is a flat struct (`domain-model/src/model/outbox.rs:206`): `state`, `attempts`, `last_error`, `send_at`, `hold_until_mono`, `payload: Value` + `kind`. `OperationState::can_transition_to` (`:114`) has no production caller. `update_operation_state` (`store/src/outbox.rs:346`) is an unguarded `UPDATE`; `mark_operation_settled` (`:419`) has no predecessor check. State is written from about 12 sites in 5 files. | Typed unit states (`Send`, patch rows); each unit's transitions in one pure function; illegal events rejected. | open |
| K3 | kernel/L1-kernel §4; kernel/L2-driver §2, §5 | One send spans about 5 write transactions (claim, provider call, settle, overlay, event, then adoption, alias, and remove). Effects are not persisted before execution. Crash recovery relies on the next sync healing the gap. | Claim and settle are one transaction each; one journaled command in flight per account; a journal row found at restart is settled as unknown. | open |
| K4 | kernel/L1-kernel §3, §5; kernel/L2-authored-mail `held-is-outbox` | The held phase is derived: `Pending ∧ attempts == 0 ∧ (send_at ∨ hold_until_mono)` (`replay.rs`, `send_is_held`). The flusher compares clocks to decide readiness. The snooze scheduler takes a wall-clock `now` (`mutation.rs:257`). | `Held` is state, due checked at claim from the `Clocks` argument; units read no clock. Snooze is not in the core; a later unit composes its delta when due. | open |
| K5 | kernel/L2-authored-mail §1; kernel/L1-kernel §6; backend/L2-optimism "Identity" | The frontend mints the compose key (`useComposeAutosave.ts`). `draft_alias` rotates key → provider id (about 7 set and 3 remove sites). Sends use a `send-<uuid>` entity and a `send_alias` table, adopted by `rfc_message_id LIKE 'token%'`. `reconcile_operation_entity_id` rewrites op entity ids. Resolution falls back silently via `unwrap_or(key)`. | Backend-minted `LocalId`, never rewritten; stable `ProviderId`s by port promise; exact `Message-ID` lookup; no alias tables. | open |
| K6 | kernel/L2-authored-mail §2–§5; backend/L2-optimism "Two kinds" | A draft is a sequence of `DraftCreate`/`DraftUpdate`/`DraftDelete` ops. A `Send` op consumes it through `payload.draft_id`, in three places (gateway at `outbox/push.rs:195–225`, `settle_content_op_overlay` at `outbox/draft.rs:495`, and the fold). **Live regression:** `draft_send_consumption` tests fail; the consumed draft stays in Drafts after send. | One authored entity per message with local drafts; send is a transition of it; it retires when base shows its Sent copy. | open |
| K7 | kernel/L1-kernel §2; kernel/L2-planner §3; backend/L2-optimism "Planes" | 28 manual `refresh_message_overlay` / `replay_account_overrides` call sites in 10 files. `settle_content_op_overlay` writes tombstones and removals directly. The overlay port exposes raw write methods. There are two folds: replica-core for assertions and bespoke entity folding in `replay.rs`. Conversation projections ignore the overlay. | The view is SQL over base and the local planes and stores nothing; no refresh call sites exist. | open |
| K8 | kernel/L2-algebra §1; kernel/L2-port `patch-paths` | **Data-loss risk.** `AddToMailbox`/`RemoveFromMailbox` are read-modify-write into a full `ReplaceMailboxes` (`mutation.rs:320–360`). They are pushed to JMAP as a whole `mailboxIds` value with `expected_state = None` (`outbox/push.rs:249`), which erases concurrent remote label changes. Unsnooze writes `[inbox]` only (`mutation.rs:281`), stripping labels. | Net deltas per message; JMAP patch paths; IMAP `±FLAGS` / `±X-GM-LABELS` / `MOVE`; no whole-set writes. | open — folded into the kernel migration (owner, 2026-12-14: the app is not a daily driver, so no interim fix) |
| K9 | kernel/L2-planner §4–§5 `finite-retry`, `oldest-first` | Ordering and flushing are per account. A transiently failing op has no attempt cap or backoff, so one poisoned op can wedge the account's outbox (BE-H2, open since 2026-07). | One net patch per message; batches by residual; finite retry with backoff, then the row leaves with a notice. | open |
| K10 | kernel/L2-planner §5 `retire-on-residual` | Work leaves the log through several mechanisms: readback settlement removal (`settle.rs:77`), causal truncation, `adopt_sent_copies` (`sync_ops.rs:535`, which also enqueues a new mutation from inside a sweep), and hand-written tombstones. | One `Retirement` function per unit; a patch retires when base, merged by version, shows it. | open |
| K11 | kernel/L2-port; backend/L1-backend §3 | The IMAP gateway ignores the `cursors` argument (`imap/src/gateway/mail_gateway.rs:7,21`) and reads its own state from an embedded `MailStore`. `SyncBatch` is a JMAP/IMAP union whose deletion behaviour depends on flags. Two apply pipelines exist (streamed and batch). Full resync strips a JMAP cursor and is a no-op on IMAP. | Stateless adapters declaring promises and an ordering tier; opaque checkpoints; versioned facts merged by `join`; `RemoveAbsent` with `as_of`; one applier. | open |
| K12 | kernel/L1-kernel §5 | Id newtypes are open (`pub String`, `Default`, `From<&str>`); keywords and roles are strings beside unused enums; timestamps are `String`; settlement is a product of `Option`s. | Private-field ids without `Default`; `MessageRef`; typed `Keyword`, `MailboxRole`, timestamps; `ProviderOutcome` sum type. | closed — 2026-12-15, plan step 2: ids are closed (private field, no `Default`, fallible construction), `Keyword` and `MailboxRole` are typed on records, and `Timestamp` has one sortable stored form. `MessageRef`/`LocalId` moved to K5 (the L1-kernel §5 marker now points there); `ProviderOutcome` lands with the kernel (step 3) and the adapters (step 6); the `Option`-product settlement is deleted with the outbox (step 5). |
| K13 | backend/L1-backend §5; kernel/L2-driver | `supervisor.rs` (1,954 lines) keeps runtime state in six maps, two epoch counters, a coalescer reset by hand after timeouts, and about 12 `mark_*` writers. The push ladder is locals inside `async_stream!`. A breaker probe cancelled by a deadline can leave `HalfOpen` stranded (`provider-call/src/breaker.rs:83`, unproven). | One sequential driver per account; account health derived from its state; the supervisor only starts and stops drivers. | open |
| K14 | kernel/L1-kernel `model-checked`, `algebra-proven` | One property test in the workspace (`store/src/tests/prune_floor_guard.rs`); no reference model; no simulated provider. CI was red from 2026-07-19 to 2026-12-14; it is now green on `main`, runs inside the nix devshell, and its 9 jobs are required checks. | Exhaustive proofs of the algebra's laws; a Stateright model of the loop and units against a versioned provider model with faults; view SQL checked against `apply`. | open |
