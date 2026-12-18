/**
 * Outbox: active sends, pending offline changes, and dismissible kernel notices.
 *
 * Reads the `pendingWork` family (all accounts when unscoped). Active sends
 * expose `retrySend` / `cancelSend`; notices expose `dismissNotice`; queued
 * patches and mailbox requests settle automatically once the account reconnects.
 */
import type {
  AuthoredSendState,
  MailboxRequestKind,
  PendingAuthoredRow,
  PendingPatchKind,
} from '@/gen'
import { useCommands, usePendingWork } from '@/data'
import { notifyFromError } from '@/data/notifications/notifyFromError'
import { now as currentTime } from '@/lib/ambient/time'

import { SettingsPage, SettingsPageHeader } from '../panel/shared'

/**
 * Format a held send's `sendAt` for the outbox copy (e.g. "Jan 4, 9:00 AM").
 * Falls back to the raw string if unparseable.
 */
function formatScheduledTime(sendAt: string): string {
  const parsed = new Date(sendAt)
  if (Number.isNaN(parsed.getTime())) {
    return sendAt
  }
  const sameYear = parsed.getFullYear() === currentTime().getFullYear()
  return parsed.toLocaleString(undefined, {
    month: 'short',
    day: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
    ...(sameYear ? {} : { year: 'numeric' }),
  })
}

function scheduledFor(row: PendingAuthoredRow): string | null {
  if (row.state !== 'held' || !row.sendAt) {
    return null
  }
  return formatScheduledTime(row.sendAt)
}

const SEND_STATE_TONE: Record<AuthoredSendState, string> = {
  held: 'text-amber-700 border-amber-500/30 bg-amber-500/10',
  sending: 'text-blue-700 border-blue-500/30 bg-blue-500/10',
  uncertain: 'text-orange-700 border-orange-500/40 bg-orange-500/10',
  failed: 'text-rose-700 border-rose-500/30 bg-rose-500/10',
}

const SEND_STATE_LABELS: Record<AuthoredSendState, string> = {
  held: 'Queued',
  sending: 'Sending',
  uncertain: 'May not have sent',
  failed: 'Failed',
}

const PATCH_KIND_LABELS: Record<PendingPatchKind, string> = {
  changeKeywords: 'Flag / tag change',
  changeMailboxes: 'Mailbox move',
  change: 'Message change',
  destroy: 'Delete',
}

const MAILBOX_REQUEST_LABELS: Record<MailboxRequestKind, string> = {
  create: 'Create mailbox',
  rename: 'Rename mailbox',
  delete: 'Delete mailbox',
}

function isRetryable(state: AuthoredSendState): boolean {
  return state === 'failed' || state === 'uncertain'
}

function isCancelable(state: AuthoredSendState): boolean {
  return state === 'held' || state === 'failed' || state === 'uncertain'
}

export function OutboxPane() {
  const pendingQuery = usePendingWork()
  const commands = useCommands()
  const authored = pendingQuery.data?.authored ?? []
  const patches = pendingQuery.data?.patches ?? []
  const mailboxRequests = pendingQuery.data?.mailboxRequests ?? []
  const notices = pendingQuery.data?.notices ?? []
  const isEmpty =
    authored.length === 0 &&
    patches.length === 0 &&
    mailboxRequests.length === 0 &&
    notices.length === 0

  const cancelSend = (accountId: string, localId: string) => {
    void commands
      .cancelSend(accountId, localId)
      .catch((error: unknown) =>
        notifyFromError(error, "Couldn't cancel the send"),
      )
  }
  const retrySend = (accountId: string, localId: string) => {
    void commands
      .retrySend(accountId, localId)
      .catch((error: unknown) =>
        notifyFromError(error, "Couldn't retry the send"),
      )
  }
  const dismissNotice = (accountId: string, noticeId: number) => {
    void commands
      .dismissNotice(accountId, noticeId)
      .catch((error: unknown) =>
        notifyFromError(error, "Couldn't dismiss the notice"),
      )
  }

  return (
    <SettingsPage>
      <SettingsPageHeader
        title="Outbox"
        description="Pending sends, offline changes, and sync notices across your accounts."
      />
      {isEmpty ? (
        <p className="text-[13px] text-muted-foreground">Nothing queued.</p>
      ) : (
        <div className="flex flex-col gap-5">
          {notices.length > 0 ? (
            <section className="flex flex-col gap-2">
              <h3 className="text-[12px] font-semibold uppercase tracking-wide text-muted-foreground">
                Notices
              </h3>
              <ul className="flex flex-col gap-2">
                {notices.map((notice) => (
                  <li
                    key={`${notice.accountId}:${notice.id}`}
                    className="flex items-start justify-between gap-3 rounded-md border border-orange-500/40 bg-orange-500/5 px-3 py-2"
                  >
                    <div className="min-w-0">
                      <p className="text-[13px] font-medium text-foreground">
                        {notice.message}
                      </p>
                      <p className="mt-0.5 text-[11px] text-muted-foreground">
                        {notice.kind}
                      </p>
                    </div>
                    <button
                      type="button"
                      className="shrink-0 rounded-md border border-border px-2 py-0.5 text-[11px] font-medium text-foreground hover:bg-muted"
                      onClick={() => dismissNotice(notice.accountId, notice.id)}
                    >
                      Dismiss
                    </button>
                  </li>
                ))}
              </ul>
            </section>
          ) : null}

          {authored.length > 0 ? (
            <section className="flex flex-col gap-2">
              <h3 className="text-[12px] font-semibold uppercase tracking-wide text-muted-foreground">
                Outgoing mail
              </h3>
              <ul className="flex flex-col gap-2">
                {authored.map((row) => {
                  const uncertain = row.state === 'uncertain'
                  const scheduled = scheduledFor(row)
                  const title = row.subject.trim() || '(no subject)'
                  return (
                    <li
                      key={`${row.accountId}:${row.localId}`}
                      className={`flex items-start justify-between gap-3 rounded-md border px-3 py-2 ${
                        uncertain
                          ? 'border-orange-500/40 bg-orange-500/5'
                          : 'border-border/70'
                      }`}
                    >
                      <div className="min-w-0">
                        <p className="truncate text-[13px] font-medium text-foreground">
                          {title}
                        </p>
                        {row.to.length > 0 ? (
                          <p className="mt-0.5 truncate text-[12px] text-muted-foreground">
                            To: {row.to.join(', ')}
                          </p>
                        ) : null}
                        {uncertain ? (
                          <p className="mt-0.5 text-[12px] text-orange-700">
                            This message may or may not have been delivered.
                            Retry to re-send it, or cancel to move it back to
                            Drafts.
                          </p>
                        ) : null}
                        {scheduled ? (
                          <p className="mt-0.5 text-[12px] text-muted-foreground">
                            Scheduled for {scheduled} — sends when Posthaste is
                            open. Cancel to return to Drafts.
                          </p>
                        ) : null}
                        {row.lastError ? (
                          <p className="mt-0.5 truncate text-[12px] text-muted-foreground">
                            {row.lastError}
                          </p>
                        ) : null}
                      </div>
                      <div className="flex shrink-0 items-center gap-2">
                        {isRetryable(row.state) ? (
                          <button
                            type="button"
                            className="rounded-md border border-border px-2 py-0.5 text-[11px] font-medium text-foreground hover:bg-muted"
                            onClick={() =>
                              retrySend(row.accountId, row.localId)
                            }
                          >
                            Retry
                          </button>
                        ) : null}
                        {isCancelable(row.state) ? (
                          <button
                            type="button"
                            aria-label="Cancel send"
                            title="Cancel send"
                            className="rounded-md border border-border px-2 py-0.5 text-[11px] font-medium text-muted-foreground hover:bg-muted"
                            onClick={() =>
                              cancelSend(row.accountId, row.localId)
                            }
                          >
                            ✕
                          </button>
                        ) : null}
                        <span
                          className={`rounded-full border px-2 py-0.5 text-[11px] font-medium ${SEND_STATE_TONE[row.state]}`}
                        >
                          {SEND_STATE_LABELS[row.state]}
                        </span>
                      </div>
                    </li>
                  )
                })}
              </ul>
            </section>
          ) : null}

          {patches.length > 0 || mailboxRequests.length > 0 ? (
            <section className="flex flex-col gap-2">
              <h3 className="text-[12px] font-semibold uppercase tracking-wide text-muted-foreground">
                Pending sync changes
              </h3>
              <ul className="flex flex-col gap-2">
                {patches.map((patch) => (
                  <li
                    key={`patch:${patch.accountId}:${patch.targetKind}:${patch.targetId}:${patch.kind}`}
                    className="flex items-center justify-between gap-3 rounded-md border border-border/70 px-3 py-2"
                  >
                    <div className="min-w-0">
                      <p className="text-[13px] font-medium text-foreground">
                        {PATCH_KIND_LABELS[patch.kind]}
                      </p>
                      <p className="mt-0.5 truncate text-[12px] text-muted-foreground">
                        Message {patch.targetId}
                        {patch.attempts > 0
                          ? ` · ${patch.attempts} ${patch.attempts === 1 ? 'attempt' : 'attempts'}`
                          : ''}
                      </p>
                    </div>
                    <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700">
                      Syncing
                    </span>
                  </li>
                ))}
                {mailboxRequests.map((req) => (
                  <li
                    key={`mb:${req.accountId}:${req.requestId}`}
                    className="flex items-center justify-between gap-3 rounded-md border border-border/70 px-3 py-2"
                  >
                    <div className="min-w-0">
                      <p className="text-[13px] font-medium text-foreground">
                        {MAILBOX_REQUEST_LABELS[req.kind]}
                        {req.name ? ` “${req.name}”` : ''}
                      </p>
                      {req.attempts > 0 ? (
                        <p className="mt-0.5 text-[12px] text-muted-foreground">
                          {req.attempts}{' '}
                          {req.attempts === 1 ? 'attempt' : 'attempts'}
                        </p>
                      ) : null}
                    </div>
                    <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700">
                      Syncing
                    </span>
                  </li>
                ))}
              </ul>
            </section>
          ) : null}
        </div>
      )}
    </SettingsPage>
  )
}
