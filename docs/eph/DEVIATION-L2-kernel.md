---
scope: L2
summary: "DEVIATION register — reality ledger for the mail-kernel specs (docs/kernel/, revised L2-optimism and L1-backend). All rows K1–K14 are closed as of 2026-12-18 following the Step 1–8 mail-kernel rebuild and legacy crate retirement."
modified: 2026-12-18
reviewed: 2026-12-18
lifecycle: ephemeral
type: DEVIATION
state: closed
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

The specs carry the intended kernel. This ledger tracked how the pre-kernel
code at HEAD `69b1e7b` diverged from it. All fourteen rows (`K1`–`K14`) are
now closed: the pure kernel crates, SQLite store, JMAP and Gmail adapters,
sequential driver, model checker, backend/frontend/tools cutover, and legacy
crate retirement have landed, and every `[::state planned]` marker referencing
this register has been removed.

## Rows

| Row | Spec section | Pre-kernel state (`69b1e7b`) | End state (landed) | Status |
|---|---|---|---|---|
| K1 | kernel/L1-kernel §1–§3; kernel/L2-algebra | Lifecycle spread through async `domain-service` outbox/replay/sync code. | Pure units (`posthaste-algebra`, `-port`, `-planner`, `-send`, `-kernel`), `posthaste-kernel-store`, `posthaste-driver`, `posthaste-jmap`, `posthaste-gmail`; all 7 legacy crates retired. | closed — 2026-12-18 (steps 2–8) |
| K2 | kernel/L2-authored-mail §3; kernel/L2-planner §5; backend/L1-backend §6 | Flat `Operation` struct with unguarded state updates from 12 sites. | Typed `SendState` and patch/mailbox-request rows; transitions live in pure unit functions rejecting illegal events; single-writer SQLite table modules enforced by CI. | closed — 2026-12-18 (steps 3, 5, 8) |
| K3 | kernel/L1-kernel §4; kernel/L2-driver §2, §5 | One send spanned ~5 transactions; crash recovery waited for sync. | Claim, settle, user, ingest, and restart are single SQLite transactions; one journaled command in flight per account; restart settles any leftover journal row as unknown. | closed — 2026-12-18 (steps 4, 5, 7) |
| K4 | kernel/L1-kernel §3, §5; kernel/L2-authored-mail `held-is-outbox` | Held phase derived from flags and flusher read wall clocks directly. | `SendState::Held` is explicit state; readiness checked from the `Clocks` argument in pure units; snooze lives in the companion `AppStore` and submits net deltas when due. | closed — 2026-12-18 (steps 3, 8a, 8b) |
| K5 | kernel/L2-authored-mail §1; kernel/L1-kernel §6; backend/L2-optimism "Identity" | Frontend minted `draftKey`; `draft_alias`/`send_alias` tables rotated IDs. | Backend mints `LocalId` on `compose`/`send` and returns it in `CommandAccepted.localId`; no client draft-key minting; exact normalized `Message-ID` matching; alias tables deleted. | closed — 2026-12-18 (steps 3, 5, 8c) |
| K6 | kernel/L2-authored-mail §2–§5; backend/L2-optimism "Two kinds" | Draft ops consumed by separate send op; `draft_send_consumption` failed. | One authored entity per message; `send` transitions `localId` in place (`Composing -> Held -> Delivered`) and retires on Sent copy; all 4 `draft_send_consumption` tests pass. | closed — 2026-12-18 (steps 3, 8b, 8c, 8d) |
| K7 | kernel/L1-kernel §2; kernel/L2-planner §3; backend/L2-optimism "Planes" | 28 manual overlay refresh sites and two incompatible fold engines. | SQL `view_*` reads compose base and local planes directly with zero stored overlay rows and zero refresh call sites; exhaustively verified against Rust `apply` in `view_sql.rs`. | closed — 2026-12-18 (steps 5, 8b, 8d) |
| K8 | kernel/L2-algebra §1; kernel/L2-port `patch-paths` | `ReplaceMailboxes` wrote whole `mailboxIds` sets, clobbering remote labels. | Net `Delta` (`ChangeMailboxes`) end-to-end across models, backend, frontend, tools, JMAP RFC 8621 patch paths, and Gmail `±FLAGS` / `±X-GM-LABELS` / `UID MOVE`; no whole-set writes. | closed — 2026-12-18 (steps 2, 6, 8c) |
| K9 | kernel/L2-planner §4–§5 `finite-retry`, `oldest-first` | Unbounded retries could wedge an account's outbox. | One net patch per message, batched by residual, finite retry with backoff, then retirement with a dismissible `Notice` exposed via `pendingWork` / `dismissNotice`. | closed — 2026-12-18 (steps 3, 7, 8c) |
| K10 | kernel/L2-planner §5 `retire-on-residual` | Multiple ad-hoc retirement mechanisms across settle and sync sweeps. | One pure retirement function per unit; patches retire in claim/settle when version-merged base satisfies the residual. | closed — 2026-12-18 (steps 3, 4, 5) |
| K11 | kernel/L2-port; backend/L1-backend §3 | Stateful IMAP gateway with embedded store and union `SyncBatch`. | Stateless `JmapAdapter` (`Tier::Linearizable`) and `GmailAdapter` (`Tier::Versioned`), opaque `Checkpoint`, versioned `Fact`s merged by join, `RemoveAbsent` listings, single applier. | closed — 2026-12-18 (steps 5, 6, 8d) |
| K12 | kernel/L1-kernel §5 | Open string IDs, string keywords/roles, `Option`-product settlement. | Closed private-field IDs without `Default`, typed `Keyword`/`MailboxRole`/`Timestamp`, `MessageRef`/`LocalId`, sum-type `Outcome`/`ItemOutcome`/`SendOutcome`; legacy outbox deleted. | closed — 2026-12-18 (steps 2, 3, 5, 8d) |
| K13 | backend/L1-backend §5; kernel/L2-driver | 1,954-line `supervisor.rs` with six maps and manual coalescer resets. | Sequential per-account `Driver` loop; account health derived from `DriverSnapshot`; `AccountSupervisor` only starts/stops drivers and bridges events/backfill. | closed — 2026-12-18 (steps 7, 8b) |
| K14 | kernel/L1-kernel `model-checked`, `algebra-proven` | One property test, no reference model, no simulated fault provider. | Exhaustive small-universe algebra/unit proofs, Stateright `posthaste-kernel-check` model (CI fast + nightly deep/liveness), SQL view equivalence test, live Stalwart + mock Gmail gates. | closed — 2026-12-18 (steps 2, 3, 4, 5, 8d) |
