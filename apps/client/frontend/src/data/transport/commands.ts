// Command verbs over POST /api/command. Every write goes through `runCommand`:
// the facade posts the typed intent with an idempotency id, and on acceptance
// every query react-query holds is invalidated so answers catch up to the
// returned generation — rows change because the backend's answer changed,
// never because the client edited a cache.

import { useQueryClient, type QueryClient } from '@tanstack/react-query'
import { useMemo } from 'react'
import type { MailClient } from '@/data/transport/client'
import { newId } from '@/lib/ambient/random'
import type {
  AccountId,
  AppSettings,
  Command,
  CommandAccepted,
  MailboxId,
  MailboxRole,
  MessageId,
  SendMessageRequest,
} from '@/gen'
import { useMailClient } from '../context'

export async function runCommand(
  client: MailClient,
  queryClient: QueryClient,
  command: Command,
  id: string = newId(),
): Promise<CommandAccepted> {
  const accepted = await client.command(command, id)
  void queryClient.invalidateQueries()
  return accepted
}

/** The bound verb set components call; stable per client+queryClient pair. */
export function useCommands() {
  const client = useMailClient()
  const queryClient = useQueryClient()
  return useMemo(() => makeCommands(client, queryClient), [client, queryClient])
}

function makeCommands(client: MailClient, queryClient: QueryClient) {
  const run = (command: Command, id?: string) =>
    runCommand(client, queryClient, command, id)

  const setKeywords = (
    accountId: AccountId,
    messageId: MessageId,
    add: string[],
    remove: string[],
    opts?: {
      /** `false` keeps an IMPLICIT gesture (the auto-mark-read on opening a
       *  message) out of the account's undo history, so a deliberate action's
       *  toast/shell Undo is never hijacked by its read-state side effect. */
      recordUndo?: boolean
    },
  ) =>
    run({
      setKeywords: {
        accountId,
        messageId,
        change: { add, remove },
        ...(opts?.recordUndo === false ? { recordUndo: false } : {}),
      },
    })

  return {
    /** Escape hatch for intents without a dedicated verb yet. */
    run,

    setKeywords,
    markRead: (accountId: AccountId, messageId: MessageId) =>
      setKeywords(accountId, messageId, ['$seen'], []),
    markUnread: (accountId: AccountId, messageId: MessageId) =>
      setKeywords(accountId, messageId, [], ['$seen']),
    flag: (accountId: AccountId, messageId: MessageId) =>
      setKeywords(accountId, messageId, ['$flagged'], []),
    unflag: (accountId: AccountId, messageId: MessageId) =>
      setKeywords(accountId, messageId, [], ['$flagged']),

    /** Applies a net mailbox delta (preserving untouched mailboxes/labels). */
    changeMailboxes: (
      accountId: AccountId,
      messageId: MessageId,
      add: MailboxId[],
      remove: MailboxId[],
    ) => run({ changeMailboxes: { accountId, messageId, add, remove } }),

    /** Moves the message to an explicit mailbox as a net delta. */
    moveToMailbox: async (
      accountId: AccountId,
      messageId: MessageId,
      mailboxId: MailboxId,
      currentMailboxIds?: readonly MailboxId[],
    ) => {
      const accepted = await client.moveToMailbox(
        accountId,
        messageId,
        mailboxId,
        currentMailboxIds,
      )
      void queryClient.invalidateQueries()
      return accepted
    },

    destroy: (accountId: AccountId, messageId: MessageId) =>
      run({ destroy: { accountId, messageId } }),

    createMailbox: (accountId: AccountId, name: string) =>
      run({ createMailbox: { accountId, name } }),
    renameMailbox: (accountId: AccountId, mailboxId: MailboxId, name: string) =>
      run({ renameMailbox: { accountId, mailboxId, name } }),
    /** Deletes a mailbox; `removeEmails` is the confirm-with-count safety
     * flag — a non-empty delete is refused with a conflict without it. */
    deleteMailbox: (
      accountId: AccountId,
      mailboxId: MailboxId,
      removeEmails: boolean,
    ) => run({ deleteMailbox: { accountId, mailboxId, removeEmails } }),
    setMailboxRole: (
      accountId: AccountId,
      mailboxId: MailboxId,
      role: MailboxRole | null,
    ) => run({ setMailboxRole: { accountId, mailboxId, role } }),

    /** Moves the message to the account's archive mailbox, resolved by role. */
    archive: async (accountId: AccountId, messageId: MessageId) => {
      const accepted = await client.archive(accountId, messageId)
      void queryClient.invalidateQueries()
      return accepted
    },

    /** Moves the message to the account's trash mailbox, resolved by role. */
    trash: async (accountId: AccountId, messageId: MessageId) => {
      const accepted = await client.trash(accountId, messageId)
      void queryClient.invalidateQueries()
      return accepted
    },

    /** Moves the message to the account's mailbox carrying `role` as a net delta. */
    moveToRole: async (accountId: AccountId, messageId: MessageId, role: string) => {
      const accepted = await client.moveToRole(accountId, messageId, role)
      void queryClient.invalidateQueries()
      return accepted
    },

    /** Submits the message; hold semantics (undo window, send-later) travel
     * inside the request. Returns the backend-minted `localId` to watch or
     * cancel in pending-work. */
    send: async (
      accountId: AccountId,
      request: SendMessageRequest,
      opts?: { localId?: string | null; undoWindowSeconds?: number; sendAt?: string },
    ) => {
      const result = await client.send(accountId, request, opts)
      void queryClient.invalidateQueries()
      return result
    },

    /** Creates an authored draft on first save (backend mints `localId`),
     * updates it in place via `editAuthored` after. */
    saveDraft: async (
      accountId: AccountId,
      content: SendMessageRequest,
      localId?: string | null,
    ) => {
      const result = await client.saveDraft(accountId, content, localId)
      void queryClient.invalidateQueries()
      return result
    },

    discardAuthored: (accountId: AccountId, localId: string) =>
      run({ discardAuthored: { accountId, localId } }),

    retrySend: (accountId: AccountId, localId: string) =>
      run({ retrySend: { accountId, localId } }),

    cancelSend: (accountId: AccountId, localId: string) =>
      run({ cancelSend: { accountId, localId } }),

    dismissNotice: (accountId: AccountId, noticeId: number) =>
      run({ dismissNotice: { accountId, noticeId } }),

    snooze: (accountId: AccountId, messageId: MessageId, until: string) =>
      run({ snooze: { accountId, messageId, until } }),
    unsnooze: (accountId: AccountId, messageId: MessageId) =>
      run({ unsnooze: { accountId, messageId } }),

    undo: (accountId: AccountId) => run({ undo: { accountId } }),
    redo: (accountId: AccountId) => run({ redo: { accountId } }),

    /** Writes the FULL settings document (read-modify-write against the
     * `appSettings` query). `forceBackfill` asks the backend to re-run
     * backfill-enabled automation rules against existing mail after saving. */
    updateSettings: (
      settings: AppSettings,
      opts?: { forceBackfill?: boolean },
    ) =>
      run({
        updateSettings: {
          settings,
          forceBackfill: opts?.forceBackfill ?? false,
        },
      }),

    /** Rebuilds message details (Cc, Bcc, Reply-To, unsubscribe links) from
     * the mail already cached on this device. Network-free and non-destructive
     * — it only fills fields that are still blank — but it runs to completion
     * before resolving, so callers must show progress. */
    rederiveMessageMetadata: () => run({ rederiveMessageMetadata: {} }),
  }
}
