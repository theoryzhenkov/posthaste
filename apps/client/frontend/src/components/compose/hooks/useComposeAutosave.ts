import { useEffect, useRef, useState } from 'react'

import type { Recipient, ReplyContext } from '@/data/transport/api'
import type { ComposeIntent } from '@/domain/composeIntent'
import { useCommands } from '@/data'

import {
  buildSendInput,
  readAttachmentForSend,
  toSendMessageRequest,
} from '../form/model'
import type { ComposeForm } from '../form/model'

/**
 * Compose draft persistence — traditional email-client model backed by
 * backend-minted `LocalId`s (`L2-authored-mail`).
 *
 * There is NO continuous background autosave and NO client-minted draft key.
 * The in-progress message is persisted as an authored draft ONLY on an
 * explicit user action: the close-without-send prompt's "Save as draft" calls
 * {@link saveDraft} once.
 *
 * - First save calls `compose`, and stores the backend-minted `localId`.
 * - Later saves (or resuming an existing local authored draft) call
 *   `editAuthored` under that `localId`.
 * - Sending passes `localId` directly into `send`, which transitions the
 *   authored entity in place (`Composing -> Held`), so no separate post-send
 *   discard is ever needed for a local draft.
 */
export function useComposeAutosave({
  resetKey,
  fixedLocalId,
  intentKind,
  replyContext,
  form,
  resolveSubmissionSourceId,
}: {
  form: ComposeForm
  resetKey: string
  /** When resuming an existing local authored draft, its backend `LocalId`. */
  fixedLocalId: string | undefined
  intentKind: ComposeIntent['kind']
  replyContext: ReplyContext | undefined
  resolveSubmissionSourceId: (from: Recipient | null) => string
}) {
  const commands = useCommands()
  const [localId, setLocalId] = useState<string | null>(
    () => fixedLocalId ?? null,
  )
  const localIdRef = useRef<string | null>(fixedLocalId ?? null)
  const seenResetKeyRef = useRef(resetKey)
  const savedOnceRef = useRef(false)
  const savingRef = useRef(false)
  const finalizedRef = useRef(false)

  // Latest form/context read by the save closure. Updated in an effect (never
  // during render) so the React Compiler can optimize freely.
  const stateRef = useRef({ form, intentKind, replyContext })
  useEffect(() => {
    stateRef.current = { form, intentKind, replyContext }
  })

  useEffect(() => {
    if (seenResetKeyRef.current === resetKey) {
      return
    }
    seenResetKeyRef.current = resetKey
    savedOnceRef.current = false
    finalizedRef.current = false
    const next = fixedLocalId ?? null
    localIdRef.current = next
    setLocalId(next)
  }, [resetKey, fixedLocalId])

  // When resuming an authored draft, its `localId` arrives once the draft
  // detail loads. Adopt it before any save runs so edits update in place.
  useEffect(() => {
    if (fixedLocalId && fixedLocalId !== localId && !savedOnceRef.current) {
      localIdRef.current = fixedLocalId
      setLocalId(fixedLocalId)
    }
  }, [fixedLocalId, localId])

  const saveDraft = async (): Promise<void> => {
    if (savingRef.current || finalizedRef.current) {
      return
    }
    savingRef.current = true
    try {
      const current = stateRef.current
      const input = buildSendInput(current.form)
      if (current.intentKind === 'reply' && current.replyContext) {
        input.inReplyTo = current.replyContext.inReplyTo
        input.references = current.replyContext.references
      }
      input.attachments = await Promise.all(
        current.form.attachments.map(readAttachmentForSend),
      )
      const sourceId = resolveSubmissionSourceId(input.from)
      const currentLocalId = localIdRef.current
      const content = toSendMessageRequest(input, currentLocalId)
      const result = await commands.saveDraft(sourceId, content, currentLocalId)
      localIdRef.current = result.localId
      setLocalId(result.localId)
      savedOnceRef.current = true
    } catch {
      // Best-effort: leave the content in the form. The compose is closing, so
      // there is no retry; the unsaved content is simply not persisted.
    } finally {
      savingRef.current = false
    }
  }

  return { localId, saveDraft }
}
