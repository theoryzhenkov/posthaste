-- =========================================================================
-- Base plane (provider truth; written only by the applier)
-- =========================================================================

CREATE TABLE IF NOT EXISTS base_messages (
    account_id  TEXT    NOT NULL,
    provider_id TEXT    NOT NULL,
    gone        INTEGER NOT NULL CHECK (gone IN (0, 1)),
    version     INTEGER NOT NULL CHECK (version >= 0),
    origin      TEXT    NOT NULL CHECK (origin IN ('fact', 'write_through')),
    PRIMARY KEY (account_id, provider_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS base_message_mailboxes (
    account_id  TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    mailbox_id  TEXT NOT NULL,
    PRIMARY KEY (account_id, provider_id, mailbox_id),
    FOREIGN KEY (account_id, provider_id)
        REFERENCES base_messages (account_id, provider_id)
        ON DELETE CASCADE
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_base_message_mailboxes_by_box
    ON base_message_mailboxes (account_id, mailbox_id, provider_id);

CREATE TABLE IF NOT EXISTS base_message_keywords (
    account_id  TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    keyword     TEXT NOT NULL,
    PRIMARY KEY (account_id, provider_id, keyword),
    FOREIGN KEY (account_id, provider_id)
        REFERENCES base_messages (account_id, provider_id)
        ON DELETE CASCADE
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS base_message_metas (
    account_id        TEXT    NOT NULL,
    provider_id       TEXT    NOT NULL,
    subject           TEXT    NOT NULL,
    from_json         TEXT    NOT NULL,
    to_json           TEXT    NOT NULL,
    cc_json           TEXT    NOT NULL,
    bcc_json          TEXT    NOT NULL DEFAULT '[]',
    reply_to_json     TEXT    NOT NULL DEFAULT '[]',
    date              TEXT    NOT NULL,
    preview           TEXT    NOT NULL,
    size              INTEGER NOT NULL CHECK (size >= 0),
    has_attachment    INTEGER NOT NULL CHECK (has_attachment IN (0, 1)),
    thread_id         TEXT    NOT NULL,
    blob_id           TEXT    NOT NULL,
    message_id        TEXT,
    in_reply_to       TEXT,
    authored_local_id TEXT,
    PRIMARY KEY (account_id, provider_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_base_message_metas_message_id
    ON base_message_metas (account_id, message_id)
    WHERE message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_base_message_metas_thread
    ON base_message_metas (account_id, thread_id);

CREATE INDEX IF NOT EXISTS idx_base_message_metas_date
    ON base_message_metas (account_id, date DESC, provider_id DESC);

CREATE TABLE IF NOT EXISTS base_mailboxes (
    account_id TEXT    NOT NULL,
    mailbox_id TEXT    NOT NULL,
    gone       INTEGER NOT NULL CHECK (gone IN (0, 1)),
    version    INTEGER NOT NULL CHECK (version >= 0),
    origin     TEXT    NOT NULL CHECK (origin IN ('fact', 'write_through')),
    name       TEXT,
    parent_id  TEXT,
    role       TEXT,
    PRIMARY KEY (account_id, mailbox_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS base_checkpoints (
    account_id      TEXT    NOT NULL PRIMARY KEY,
    provider_opaque TEXT    NOT NULL,
    seq             INTEGER NOT NULL CHECK (seq >= 0)
) WITHOUT ROWID;

-- =========================================================================
-- Patch plane (one net delta or destroy per message; written only by planner)
-- =========================================================================

CREATE TABLE IF NOT EXISTS patch_rows (
    account_id    TEXT    NOT NULL,
    target_kind   TEXT    NOT NULL CHECK (target_kind IN ('remote', 'authored')),
    target_id     TEXT    NOT NULL,
    patch_kind    TEXT    NOT NULL CHECK (patch_kind IN ('change', 'destroy')),
    attempts      INTEGER NOT NULL CHECK (attempts >= 0),
    not_before_ns INTEGER CHECK (not_before_ns IS NULL OR not_before_ns >= 0),
    seq_order     INTEGER NOT NULL CHECK (seq_order >= 0),
    unconfirmed   INTEGER NOT NULL CHECK (unconfirmed IN (0, 1)),
    PRIMARY KEY (account_id, target_kind, target_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS patch_mailboxes (
    account_id  TEXT NOT NULL,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('remote', 'authored')),
    target_id   TEXT NOT NULL,
    mailbox_id  TEXT NOT NULL,
    op          TEXT NOT NULL CHECK (op IN ('add', 'remove')),
    PRIMARY KEY (account_id, target_kind, target_id, mailbox_id),
    FOREIGN KEY (account_id, target_kind, target_id)
        REFERENCES patch_rows (account_id, target_kind, target_id)
        ON DELETE CASCADE
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_patch_mailboxes_by_box
    ON patch_mailboxes (account_id, target_kind, op, mailbox_id, target_id);

CREATE TABLE IF NOT EXISTS patch_keywords (
    account_id  TEXT NOT NULL,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('remote', 'authored')),
    target_id   TEXT NOT NULL,
    keyword     TEXT NOT NULL,
    op          TEXT NOT NULL CHECK (op IN ('add', 'remove')),
    PRIMARY KEY (account_id, target_kind, target_id, keyword),
    FOREIGN KEY (account_id, target_kind, target_id)
        REFERENCES patch_rows (account_id, target_kind, target_id)
        ON DELETE CASCADE
) WITHOUT ROWID;

-- =========================================================================
-- Authored plane (authored mail + pending mailbox requests)
-- =========================================================================

CREATE TABLE IF NOT EXISTS authored_messages (
    account_id   TEXT    NOT NULL,
    local_id     TEXT    NOT NULL,
    message_id   TEXT    NOT NULL,
    content_json TEXT    NOT NULL,
    rev          INTEGER NOT NULL CHECK (rev >= 1),
    send_kind    TEXT    NOT NULL CHECK (
        send_kind IN ('composing', 'held', 'sending', 'uncertain', 'failed', 'delivered')
    ),
    hold_kind    TEXT    CHECK (hold_kind IS NULL OR hold_kind IN ('monotonic', 'wall')),
    hold_mono_ns INTEGER CHECK (hold_mono_ns IS NULL OR hold_mono_ns >= 0),
    hold_wall    TEXT,
    attempt      INTEGER CHECK (attempt IS NULL OR attempt >= 0),
    fail_kind    TEXT    CHECK (fail_kind IS NULL OR fail_kind IN ('rejected', 'attempts_exhausted')),
    fail_reason  TEXT,
    PRIMARY KEY (account_id, local_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_authored_messages_message_id
    ON authored_messages (account_id, message_id);

CREATE TABLE IF NOT EXISTS mailbox_requests (
    account_id    TEXT    NOT NULL,
    request_id    INTEGER NOT NULL CHECK (request_id >= 0),
    op_kind       TEXT    NOT NULL CHECK (op_kind IN ('create', 'rename', 'delete')),
    parent_id     TEXT,
    target_id     TEXT,
    name          TEXT,
    attempts      INTEGER NOT NULL CHECK (attempts >= 0),
    not_before_ns INTEGER CHECK (not_before_ns IS NULL OR not_before_ns >= 0),
    PRIMARY KEY (account_id, request_id)
) WITHOUT ROWID;

-- =========================================================================
-- Journal plane (one in-flight command per account, notices, sequence numbers)
-- =========================================================================

CREATE TABLE IF NOT EXISTS journal (
    account_id   TEXT NOT NULL PRIMARY KEY,
    command_json TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS notices (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id  TEXT    NOT NULL,
    notice_json TEXT    NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_notices_account
    ON notices (account_id, id);

CREATE TABLE IF NOT EXISTS account_counters (
    account_id           TEXT    NOT NULL PRIMARY KEY,
    next_patch_order     INTEGER NOT NULL CHECK (next_patch_order >= 1),
    next_mailbox_request INTEGER NOT NULL CHECK (next_mailbox_request >= 1)
) WITHOUT ROWID;

-- =========================================================================
-- Stateless SQL views (L1-kernel §2, §9 `view-matches-apply`)
-- =========================================================================

-- Visible remote messages: present in base, not destroyed by a patch, and not
-- hidden by an active authored message carrying the same Message-ID.
CREATE VIEW IF NOT EXISTS view_messages AS
SELECT
    bm.account_id,
    bm.provider_id,
    bm.version,
    bm.origin
FROM base_messages bm
LEFT JOIN base_message_metas meta
  ON meta.account_id = bm.account_id
 AND meta.provider_id = bm.provider_id
WHERE bm.gone = 0
  AND NOT EXISTS (
      SELECT 1 FROM patch_rows pr
      WHERE pr.account_id = bm.account_id
        AND pr.target_kind = 'remote'
        AND pr.target_id = bm.provider_id
        AND pr.patch_kind = 'destroy'
  )
  AND (
      meta.message_id IS NULL
      OR NOT EXISTS (
          SELECT 1 FROM authored_messages am
          WHERE am.account_id = bm.account_id
            AND am.message_id = meta.message_id
      )
  );

-- Effective mailboxes per visible remote message: (base \ remove) U add.
-- Since Delta keeps add and remove disjoint, this equals (base U add) \ remove.
CREATE VIEW IF NOT EXISTS view_message_mailboxes AS
SELECT
    vm.account_id,
    vm.provider_id,
    bmm.mailbox_id
FROM view_messages vm
JOIN base_message_mailboxes bmm
  ON bmm.account_id = vm.account_id
 AND bmm.provider_id = vm.provider_id
WHERE NOT EXISTS (
    SELECT 1 FROM patch_mailboxes pm
    WHERE pm.account_id = vm.account_id
      AND pm.target_kind = 'remote'
      AND pm.target_id = vm.provider_id
      AND pm.mailbox_id = bmm.mailbox_id
      AND pm.op = 'remove'
)
UNION
SELECT
    vm.account_id,
    vm.provider_id,
    pm.mailbox_id
FROM view_messages vm
JOIN patch_mailboxes pm
  ON pm.account_id = vm.account_id
 AND pm.target_kind = 'remote'
 AND pm.target_id = vm.provider_id
 AND pm.op = 'add';

-- Effective keywords per visible remote message: (base \ remove) U add.
CREATE VIEW IF NOT EXISTS view_message_keywords AS
SELECT
    vm.account_id,
    vm.provider_id,
    bmk.keyword
FROM view_messages vm
JOIN base_message_keywords bmk
  ON bmk.account_id = vm.account_id
 AND bmk.provider_id = vm.provider_id
WHERE NOT EXISTS (
    SELECT 1 FROM patch_keywords pk
    WHERE pk.account_id = vm.account_id
      AND pk.target_kind = 'remote'
      AND pk.target_id = vm.provider_id
      AND pk.keyword = bmk.keyword
      AND pk.op = 'remove'
)
UNION
SELECT
    vm.account_id,
    vm.provider_id,
    pk.keyword
FROM view_messages vm
JOIN patch_keywords pk
  ON pk.account_id = vm.account_id
 AND pk.target_kind = 'remote'
 AND pk.target_id = vm.provider_id
 AND pk.op = 'add';

-- Sent copies in base matching an active authored message (L2-authored-mail §4):
-- present in a Sent mailbox, no $draft keyword, exact normalized Message-ID match.
CREATE VIEW IF NOT EXISTS view_sent_copies AS
SELECT
    am.account_id,
    am.local_id,
    bm.provider_id
FROM authored_messages am
JOIN base_message_metas meta
  ON meta.account_id = am.account_id
 AND meta.message_id = am.message_id
JOIN base_messages bm
  ON bm.account_id = meta.account_id
 AND bm.provider_id = meta.provider_id
 AND bm.gone = 0
JOIN base_message_mailboxes bmm
  ON bmm.account_id = bm.account_id
 AND bmm.provider_id = bm.provider_id
JOIN base_mailboxes mb
  ON mb.account_id = bmm.account_id
 AND mb.mailbox_id = bmm.mailbox_id
 AND mb.gone = 0
 AND mb.role = 'sent'
WHERE NOT EXISTS (
    SELECT 1 FROM base_message_keywords bmk
    WHERE bmk.account_id = bm.account_id
      AND bmk.provider_id = bm.provider_id
      AND bmk.keyword = '$draft'
);

-- Mailboxes with pending creates, renames, and deletes reflected (L2-planner §6).
CREATE VIEW IF NOT EXISTS view_mailboxes AS
SELECT
    mb.account_id,
    mb.mailbox_id AS mailbox_id,
    NULL AS request_id,
    COALESCE(
        (SELECT mr.name FROM mailbox_requests mr
         WHERE mr.account_id = mb.account_id
           AND mr.op_kind = 'rename'
           AND mr.target_id = mb.mailbox_id
         ORDER BY mr.request_id DESC
         LIMIT 1),
        mb.name
    ) AS name,
    mb.parent_id AS parent_id,
    mb.role AS role,
    CASE
        WHEN EXISTS (
            SELECT 1 FROM mailbox_requests mr
            WHERE mr.account_id = mb.account_id
              AND mr.op_kind = 'delete'
              AND mr.target_id = mb.mailbox_id
        ) THEN 'deleting'
        WHEN EXISTS (
            SELECT 1 FROM mailbox_requests mr
            WHERE mr.account_id = mb.account_id
              AND mr.op_kind = 'rename'
              AND mr.target_id = mb.mailbox_id
        ) THEN 'renaming'
        ELSE 'synced'
    END AS pending_state,
    CASE
        WHEN EXISTS (
            SELECT 1 FROM mailbox_requests mr
            WHERE mr.account_id = mb.account_id
              AND mr.op_kind = 'delete'
              AND mr.target_id = mb.mailbox_id
        ) THEN 0
        ELSE 1
    END AS targetable
FROM base_mailboxes mb
WHERE mb.gone = 0
UNION ALL
SELECT
    mr.account_id,
    NULL AS mailbox_id,
    mr.request_id AS request_id,
    mr.name AS name,
    mr.parent_id AS parent_id,
    NULL AS role,
    'creating' AS pending_state,
    0 AS targetable
FROM mailbox_requests mr
WHERE mr.op_kind = 'create';
