// The MailClient facade: the only way UI code touches the API.
//
// It composes the two transport units — HttpTransport (fetch/auth, error
// mapping, token-in-URL rules) and EventStream (SSE lifecycle, reconnect,
// run-id/generation tracking, prompt dispatch) — behind one object, and owns
// the read/write wire shapes: canonical query bodies, command envelopes with
// idempotency ids, and the multi-step verbs (role resolution, send holds,
// draft minting). Components read state through the react-query hooks
// (queries/queries.ts) and change it through the verbs (transport/
// commands.ts); they never see HTTP, SSE, or generations directly.

import type {
  AccountId,
  AccountsResult,
  BlobId,
  Command,
  CommandAccepted,
  CommandEnvelope,
  DomainEventKind,
  MailboxCountsQuery,
  MailboxCountsResult,
  MailboxId,
  MailListQuery,
  MailListResult,
  MessageDetailQuery,
  MessageDetailResult,
  MessageId,
  PendingWorkQuery,
  PendingWorkResult,
  Query,
  QueryEnvelope,
  SendMessageRequest,
  ThreadQuery,
  ThreadView,
} from '@/gen'
import type { ConnectionStatus } from '@/domain/vocabulary'
import { newId } from '@/lib/ambient/random'
import { HttpTransport, type FetchLike } from '@/data/transport/http'
import {
  EventStream,
  type EventCallback,
  type EventSourceLike,
} from '@/data/transport/eventStream'

export { MailApiError, type FetchLike } from '@/data/transport/http'
export { type EventSourceLike } from '@/data/transport/eventStream'

export interface MailClientOptions {
  /** Origin prefix for every request; '' when served behind the dev proxy. */
  baseUrl: string
  /** Session secret or capability token; sent as a bearer header, and as
   * `?token=` on the event stream (EventSource cannot set headers). */
  token: string
  /** Base delay between stream reconnect attempts (doubles per failure). */
  reconnectDelayMs?: number
  /** Open the event stream immediately; on by default. */
  autoConnect?: boolean
  fetchImpl?: FetchLike
  eventSourceFactory?: (url: string) => EventSourceLike
}

/** Connection options for the boot-time MailClient. The desktop shell
 * injects the embedded backend's port and per-launch session token as window
 * globals via an initialization script, before any bundle code runs; when
 * they are present the client talks to the loopback API directly. Absent
 * (browser tab behind the vite dev proxy), requests stay same-origin with no
 * token — the proxy injects the Authorization header. */
export function bootstrapClientOptions(): Pick<MailClientOptions, 'baseUrl' | 'token'> {
  if (typeof window !== 'undefined') {
    const globals = window as unknown as {
      __POSTHASTE_PORT__?: unknown
      __POSTHASTE_TOKEN__?: unknown
    }
    if (
      typeof globals.__POSTHASTE_PORT__ === 'number' &&
      typeof globals.__POSTHASTE_TOKEN__ === 'string'
    ) {
      return {
        baseUrl: `http://127.0.0.1:${globals.__POSTHASTE_PORT__}`,
        token: globals.__POSTHASTE_TOKEN__,
      }
    }
  }
  return { baseUrl: '', token: '' }
}

/** Sorts keys and drops absent filters (undefined and null encode the same
 * "no filter" on the wire) so that equivalent queries share one cache entry. */
function canonicalize(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(canonicalize)
  if (v !== null && typeof v === 'object') {
    const out: Record<string, unknown> = {}
    for (const k of Object.keys(v).sort()) {
      const val = (v as Record<string, unknown>)[k]
      if (val === undefined || val === null) continue
      out[k] = canonicalize(val)
    }
    return out
  }
  return v
}

/** The canonical identity of a query: two queries with the same key share one
 * cache entry and one fetch. */
export function canonicalQueryKey(q: Query): string {
  return JSON.stringify(canonicalize(q))
}

export class MailClient {
  private readonly http: HttpTransport
  private readonly stream: EventStream

  constructor(opts: MailClientOptions) {
    this.http = new HttpTransport(opts)
    this.stream = new EventStream({
      url: this.http.streamUrl(),
      reconnectDelayMs: opts.reconnectDelayMs,
      eventSourceFactory: opts.eventSourceFactory,
    })
    if (opts.autoConnect !== false) this.stream.connect()
  }

  /** Tears the client down; it cannot be reused. */
  close(): void {
    this.stream.close()
  }

  // ---------------------------------------------------------------- stream

  getConnectionStatus(): ConnectionStatus {
    return this.stream.getStatus()
  }

  /** Arrow property: passed unbound to useSyncExternalStore. */
  subscribeConnection = (cb: () => void): (() => void) =>
    this.stream.subscribeStatus(cb)

  /** Subscribes to generation advances heard on the event stream (including
   * run rotations, which void every baseline). The mirror — the react-query
   * cache — invalidates everything it holds on each advance (stream.ts);
   * there is no per-key policy. */
  subscribeGeneration(cb: (generation: number) => void): () => void {
    return this.stream.subscribeGeneration(cb)
  }

  /** Subscribes to domain events for UI reactions (notifications, the undo
   * toast). Payloads are prompts: they trigger the callback and nothing else —
   * they are never folded into cached answers. `kind` is an exact topic like
   * `message.updated`, or `*` for every event. */
  onEvent(kind: DomainEventKind | '*', cb: EventCallback): () => void {
    return this.stream.onEvent(kind, cb)
  }

  // ----------------------------------------------------------------- reads

  /** One-shot read: evaluates the query once; caching is react-query's job. */
  async query(q: { mailList: MailListQuery }): Promise<QueryEnvelope<MailListResult>>
  async query(q: { thread: ThreadQuery }): Promise<QueryEnvelope<ThreadView>>
  async query(q: { messageDetail: MessageDetailQuery }): Promise<QueryEnvelope<MessageDetailResult>>
  async query(q: { mailboxCounts: MailboxCountsQuery }): Promise<QueryEnvelope<MailboxCountsResult>>
  async query(q: { accounts: Record<string, never> }): Promise<QueryEnvelope<AccountsResult>>
  async query(q: { pendingWork: PendingWorkQuery }): Promise<QueryEnvelope<PendingWorkResult>>
  async query(q: Query): Promise<QueryEnvelope<unknown>>
  async query(q: Query): Promise<QueryEnvelope<unknown>> {
    const json = await this.http.postJson('/api/query', JSON.stringify(canonicalize(q)))
    return json as QueryEnvelope<unknown>
  }

  // ------------------------------------------------------------------ blobs

  /** Authenticated URL for a blob GET (attachment downloads, inline parts).
   * Blobs are immutable, so the browser may cache the response. */
  blobUrl(blobId: BlobId): string {
    return this.http.getUrl(`/api/blobs/${encodeURIComponent(blobId)}`)
  }

  /** Authenticated URL for an account logo GET, same token rules as blobs. */
  accountLogoUrl(imageId: string): string {
    return this.http.getUrl(`/api/account-assets/logos/${encodeURIComponent(imageId)}`)
  }

  // ------------------------------------------------------------------ verbs

  /** Posts one typed command with a fresh idempotency id (or the caller's).
   * The returned generation raises the stream's baseline so a late heartbeat
   * stamped at or below it is not mistaken for news; the caller (runCommand)
   * invalidates the react-query mirror so answers catch up — rows change
   * because the backend's answer changed, never because the client edited a
   * list. */
  async command(command: Command, id: string = newId()): Promise<CommandAccepted> {
    const envelope: CommandEnvelope = { id, command }
    const json = await this.http.postJson('/api/command', JSON.stringify(envelope))
    const accepted = json as CommandAccepted
    this.stream.observeGeneration(accepted.generation)
    return accepted
  }

  /** Exclusive primary-folder roles cleared when moving a message to another
   * role mailbox via a net delta, preserving custom labels across concurrent
   * edits (`L2-algebra §1`). */
  private static readonly EXCLUSIVE_FOLDER_ROLES = new Set([
    'inbox',
    'archive',
    'trash',
    'junk',
    'snooze',
  ])

  /** Moves the message to the account's archive mailbox, resolved by role. */
  async archive(accountId: AccountId, messageId: MessageId): Promise<CommandAccepted> {
    return this.moveToRole(accountId, messageId, 'archive')
  }

  /** Moves the message to the account's trash mailbox, resolved by role. */
  async trash(accountId: AccountId, messageId: MessageId): Promise<CommandAccepted> {
    return this.moveToRole(accountId, messageId, 'trash')
  }

  /** Moves the message to the mailbox carrying `role` as a net delta: adds the
   * target role mailbox and removes other exclusive-folder role mailboxes,
   * leaving custom labels untouched. */
  async moveToRole(
    accountId: AccountId,
    messageId: MessageId,
    role: string,
  ): Promise<CommandAccepted> {
    const { data } = await this.query({ mailboxCounts: { accountId } })
    const accountRows = data.rows.filter((r) => r.accountId === accountId)
    const target = accountRows.find((r) => r.mailbox.role === role)
    if (!target) {
      throw new Error(`account ${accountId} has no mailbox with role '${role}'`)
    }
    const targetId = target.mailbox.id
    const remove = accountRows
      .filter(
        (r) =>
          r.mailbox.id !== targetId &&
          r.mailbox.role !== null &&
          MailClient.EXCLUSIVE_FOLDER_ROLES.has(r.mailbox.role),
      )
      .map((r) => r.mailbox.id)
    return this.changeMailboxes(accountId, messageId, [targetId], remove)
  }

  /** Moves the message to an explicit destination mailbox as a net delta: adds
   * `mailboxId` and removes the message's other current mailboxes. */
  async moveToMailbox(
    accountId: AccountId,
    messageId: MessageId,
    mailboxId: MailboxId,
    currentMailboxIds?: readonly MailboxId[],
  ): Promise<CommandAccepted> {
    let current = currentMailboxIds
    if (!current) {
      const { data } = await this.query({ messageDetail: { accountId, messageId } })
      current = data.summary.mailboxIds
    }
    const remove = current.filter((id) => id !== mailboxId)
    return this.changeMailboxes(accountId, messageId, [mailboxId], remove)
  }

  /** Applies a net mailbox delta (adds and removes only the named mailboxes). */
  changeMailboxes(
    accountId: AccountId,
    messageId: MessageId,
    add: MailboxId[],
    remove: MailboxId[],
  ): Promise<CommandAccepted> {
    return this.command({ changeMailboxes: { accountId, messageId, add, remove } })
  }

  /** Resolves the account's mailbox carrying the given role (inbox, junk, …). */
  async mailboxWithRole(accountId: AccountId, role: string): Promise<MailboxId> {
    const { data } = await this.query({ mailboxCounts: { accountId } })
    const row = data.rows.find((r) => r.accountId === accountId && r.mailbox.role === role)
    if (!row) {
      throw new Error(`account ${accountId} has no mailbox with role '${role}'`)
    }
    return row.mailbox.id
  }

  /** Submits the message. Hold semantics — the undo-send window and the
   * send-later time — travel inside the request itself; acceptance means
   * "recorded and visible", and the verdict arrives as pending-work state.
   * When `opts.localId` names an existing `Composing` draft, the backend
   * transitions that entity in place; otherwise it mints a fresh `LocalId` and
   * returns it in `accepted.localId` — the handle for `cancelSend`/`retrySend`. */
  async send(
    accountId: AccountId,
    request: SendMessageRequest,
    opts?: { localId?: string | null; undoWindowSeconds?: number; sendAt?: string },
  ): Promise<{ accepted: CommandAccepted; localId: string }> {
    const merged: SendMessageRequest = { ...request }
    if (opts?.undoWindowSeconds !== undefined) merged.undoWindowSeconds = opts.undoWindowSeconds
    if (opts?.sendAt !== undefined) merged.sendAt = opts.sendAt
    const commandId = newId()
    const accepted = await this.command(
      {
        send: {
          accountId,
          ...(opts?.localId ? { localId: opts.localId } : {}),
          request: merged,
        },
      },
      commandId,
    )
    const localId = accepted.localId ?? opts?.localId ?? commandId
    return { accepted, localId }
  }

  /** Creates a local authored draft on first save (the backend mints its
   * stable `localId`) and updates it in place via `editAuthored` on every
   * subsequent save. */
  async saveDraft(
    accountId: AccountId,
    content: SendMessageRequest,
    localId?: string | null,
  ): Promise<{ localId: string; accepted: CommandAccepted }> {
    if (localId) {
      const accepted = await this.command({
        editAuthored: { accountId, localId, content },
      })
      return { localId: accepted.localId ?? localId, accepted }
    }
    const accepted = await this.command({
      compose: { accountId, content },
    })
    if (!accepted.localId) {
      throw new Error('compose response missing backend-minted localId')
    }
    return { localId: accepted.localId, accepted }
  }
}
