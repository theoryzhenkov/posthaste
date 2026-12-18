-- The app plane: the client backend's own tables and views, living in the
-- kernel's database file (docs/backend/L1-backend §4). Every table has one
-- writer module under `store/`, listed in tools/table-writers.map. Nothing
-- here writes a kernel table.
--
-- Tables are created once and kept. Views store nothing, so they are dropped
-- and recreated on every open and always match this file.

-- =========================================================================
-- Body cache (bodies.rs)
-- =========================================================================

-- Ordinary rowid tables: the rows carry large values.
CREATE TABLE IF NOT EXISTS app_message_body (
    account_id            TEXT NOT NULL,
    provider_id           TEXT NOT NULL,
    blob_id               TEXT,
    body_html             TEXT,
    body_text             TEXT,
    raw_mime              BLOB,
    list_unsubscribe_json TEXT,
    fetched_at            TEXT NOT NULL,
    PRIMARY KEY (account_id, provider_id)
);

CREATE TABLE IF NOT EXISTS app_message_attachment (
    account_id  TEXT    NOT NULL,
    provider_id TEXT    NOT NULL,
    part_index  INTEGER NOT NULL CHECK (part_index >= 0),
    blob_id     TEXT    NOT NULL,
    filename    TEXT,
    mime_type   TEXT    NOT NULL,
    size        INTEGER NOT NULL CHECK (size >= 0),
    cid         TEXT,
    is_inline   INTEGER NOT NULL CHECK (is_inline IN (0, 1)),
    raw_bytes   BLOB,
    PRIMARY KEY (account_id, provider_id, part_index),
    FOREIGN KEY (account_id, provider_id)
        REFERENCES app_message_body (account_id, provider_id)
        ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_app_message_attachment_blob
    ON app_message_attachment (blob_id);

-- =========================================================================
-- Full-text index (fts.rs)
-- =========================================================================

-- One document per indexed message. `doc_id` is the FTS rowid, so a
-- message's index row is found without scanning the index.
CREATE TABLE IF NOT EXISTS app_message_fts_doc (
    doc_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id  TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    UNIQUE (account_id, provider_id)
);

CREATE VIRTUAL TABLE IF NOT EXISTS app_message_fts USING fts5(
    account_id UNINDEXED,
    provider_id UNINDEXED,
    subject,
    from_text,
    to_text,
    body_text,
    tokenize = 'porter unicode61 remove_diacritics 2'
);

-- =========================================================================
-- Local mailbox roles (role_overrides.rs)
-- =========================================================================

CREATE TABLE IF NOT EXISTS app_mailbox_role_override (
    account_id TEXT NOT NULL,
    mailbox_id TEXT NOT NULL,
    role       TEXT NOT NULL CHECK (
        role IN ('inbox', 'archive', 'drafts', 'sent', 'junk', 'trash', 'snooze')
    ),
    PRIMARY KEY (account_id, mailbox_id)
) WITHOUT ROWID;

-- At most one mailbox per role per account.
CREATE UNIQUE INDEX IF NOT EXISTS idx_app_mailbox_role_override_role
    ON app_mailbox_role_override (account_id, role);

-- =========================================================================
-- Snooze (snooze.rs)
-- =========================================================================

CREATE TABLE IF NOT EXISTS app_message_snooze (
    account_id  TEXT    NOT NULL,
    provider_id TEXT    NOT NULL,
    until_unix  INTEGER NOT NULL,
    PRIMARY KEY (account_id, provider_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_app_message_snooze_until
    ON app_message_snooze (until_unix);

-- =========================================================================
-- Undo/redo history (rev_log.rs)
-- =========================================================================

CREATE TABLE IF NOT EXISTS app_rev_log (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT    NOT NULL,
    seq        INTEGER NOT NULL CHECK (seq >= 1),
    message_id TEXT    NOT NULL,
    source_id  TEXT    NOT NULL,
    diff_json  TEXT    NOT NULL,
    created_at TEXT    NOT NULL,
    UNIQUE (account_id, seq)
);

-- `cursor_seq` is the `seq` of the topmost applied step; 0 means all undone.
CREATE TABLE IF NOT EXISTS app_rev_cursor (
    account_id TEXT    NOT NULL PRIMARY KEY,
    cursor_seq INTEGER NOT NULL CHECK (cursor_seq >= 0)
) WITHOUT ROWID;

-- =========================================================================
-- Address book (address_book.rs)
-- =========================================================================

CREATE TABLE IF NOT EXISTS app_address_book (
    account_id   TEXT NOT NULL,
    email        TEXT NOT NULL,
    name         TEXT,
    last_used_at TEXT NOT NULL,
    PRIMARY KEY (account_id, email)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_app_address_book_recent
    ON app_address_book (account_id, last_used_at DESC);

-- =========================================================================
-- Automation backfill jobs (backfill.rs)
-- =========================================================================

CREATE TABLE IF NOT EXISTS app_automation_backfill_job (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id  TEXT    NOT NULL,
    rule_id     TEXT    NOT NULL,
    status      TEXT    NOT NULL CHECK (status IN ('pending', 'running', 'completed', 'failed')),
    matched     INTEGER NOT NULL CHECK (matched >= 0),
    applied     INTEGER NOT NULL CHECK (applied >= 0),
    started_at  TEXT    NOT NULL,
    finished_at TEXT,
    last_error  TEXT
);

CREATE INDEX IF NOT EXISTS idx_app_automation_backfill_job_account
    ON app_automation_backfill_job (account_id, id);

-- =========================================================================
-- Views: the kernel's views with local roles and authored mail folded in
-- =========================================================================

DROP VIEW IF EXISTS app_view_mailboxes;
DROP VIEW IF EXISTS app_view_authored;
DROP VIEW IF EXISTS app_view_messages;
DROP VIEW IF EXISTS app_view_message_keywords;
DROP VIEW IF EXISTS app_view_message_mailboxes;

-- Mailboxes the provider has created, each with its effective role: a local
-- override wins, and a provider role is dropped while another mailbox holds
-- that role by override. A pending create has no id yet and is left out.
CREATE VIEW app_view_mailboxes AS
SELECT
    mb.account_id AS account_id,
    mb.mailbox_id AS mailbox_id,
    mb.name       AS name,
    CASE
        WHEN ov.role IS NOT NULL THEN ov.role
        WHEN EXISTS (
            SELECT 1 FROM app_mailbox_role_override taken
            WHERE taken.account_id = mb.account_id
              AND taken.role = mb.role
        ) THEN NULL
        ELSE mb.role
    END AS role
FROM view_mailboxes mb
LEFT JOIN app_mailbox_role_override ov
  ON ov.account_id = mb.account_id
 AND ov.mailbox_id = mb.mailbox_id
WHERE mb.mailbox_id IS NOT NULL;

-- Authored messages still shown, with the scope the send state puts them in
-- (docs/kernel/L2-authored-mail §6). `outbox` is a scope, not a mailbox role.
CREATE VIEW app_view_authored AS
SELECT
    am.account_id   AS account_id,
    am.local_id     AS local_id,
    am.message_id   AS message_id,
    am.send_kind    AS send_kind,
    CASE am.send_kind
        WHEN 'composing' THEN 'drafts'
        WHEN 'failed'    THEN 'drafts'
        WHEN 'delivered' THEN 'sent'
        ELSE 'outbox'
    END AS scope_role,
    am.hold_wall    AS hold_wall,
    am.content_json AS content_json
FROM authored_messages am
WHERE NOT EXISTS (
    SELECT 1 FROM patch_rows pr
    WHERE pr.account_id = am.account_id
      AND pr.target_kind = 'authored'
      AND pr.target_id = am.local_id
      AND pr.patch_kind = 'destroy'
);

-- One row per message the user sees: the kernel's visible remote messages
-- with their immutable data, then authored messages rendered from their
-- content. `(account_id, message_id, kind)` is the key.
--
-- An authored message has no date of its own: it carries its scheduled send
-- time when it has one, and otherwise the last representable instant, so
-- local work sorts as newest. Its thread is its Sent copy's when base has
-- one, else its parent's, else a thread of its own.
--
-- CROSS JOIN fixes the join order: the immutable data drives and visibility
-- is probed per row, so a filter on message id or account uses the data's
-- primary key. The two thread lookups name the Message-ID index: without
-- statistics the planner prefers to walk the account's whole primary key.
CREATE VIEW app_view_messages AS
SELECT
    meta.account_id        AS account_id,
    meta.provider_id       AS message_id,
    'remote'               AS kind,
    meta.thread_id         AS thread_id,
    meta.subject           AS subject,
    meta.from_json         AS from_json,
    meta.to_json           AS to_json,
    meta.cc_json           AS cc_json,
    meta.bcc_json          AS bcc_json,
    meta.reply_to_json     AS reply_to_json,
    meta.date              AS date,
    meta.preview           AS preview,
    meta.size              AS size,
    meta.has_attachment    AS has_attachment,
    meta.message_id        AS rfc_message_id,
    meta.in_reply_to       AS in_reply_to,
    meta.authored_local_id AS draft_id,
    vm.version             AS version
FROM base_message_metas meta
CROSS JOIN view_messages vm
  ON vm.account_id = meta.account_id
 AND vm.provider_id = meta.provider_id
UNION ALL
SELECT
    au.account_id,
    au.local_id,
    'authored',
    COALESCE(
        (SELECT copy.thread_id
         FROM base_message_metas copy INDEXED BY idx_base_message_metas_message_id
         WHERE copy.account_id = au.account_id
           AND copy.message_id = au.message_id
         ORDER BY copy.provider_id
         LIMIT 1),
        (SELECT parent.thread_id
         FROM base_message_metas parent INDEXED BY idx_base_message_metas_message_id
         WHERE parent.account_id = au.account_id
           AND parent.message_id =
               trim(trim(json_extract(au.content_json, '$.in_reply_to')), '<>')
         ORDER BY parent.provider_id
         LIMIT 1),
        'authored:' || au.local_id
    ),
    COALESCE(json_extract(au.content_json, '$.subject'), ''),
    CASE
        WHEN json_extract(au.content_json, '$.from') IS NULL THEN '[]'
        ELSE json_array(json_extract(au.content_json, '$.from'))
    END,
    COALESCE(json_extract(au.content_json, '$.to'), '[]'),
    COALESCE(json_extract(au.content_json, '$.cc'), '[]'),
    COALESCE(json_extract(au.content_json, '$.bcc'), '[]'),
    '[]',
    COALESCE(au.hold_wall, '9999-12-31T23:59:59.999Z'),
    substr(COALESCE(json_extract(au.content_json, '$.body'), ''), 1, 256),
    length(CAST(au.content_json AS BLOB)),
    COALESCE(json_array_length(au.content_json, '$.attachments'), 0) > 0,
    au.message_id,
    json_extract(au.content_json, '$.in_reply_to'),
    au.local_id,
    NULL
FROM app_view_authored au;

-- Effective keywords per message. An authored message is read, is a draft
-- while it sits in Drafts, and takes the patches that target it.
CREATE VIEW app_view_message_keywords AS
SELECT
    vk.account_id  AS account_id,
    vk.provider_id AS message_id,
    'remote'       AS kind,
    vk.keyword     AS keyword
FROM view_message_keywords vk
UNION ALL
SELECT account_id, message_id, 'authored', keyword
FROM (
    SELECT au.account_id AS account_id, au.local_id AS message_id, own.keyword AS keyword
    FROM app_view_authored au
    JOIN (
        SELECT '$seen' AS keyword, NULL AS scope_role
        UNION ALL
        SELECT '$draft', 'drafts'
    ) own
      ON own.scope_role IS NULL OR own.scope_role = au.scope_role
    WHERE NOT EXISTS (
        SELECT 1 FROM patch_keywords pk
        WHERE pk.account_id = au.account_id
          AND pk.target_kind = 'authored'
          AND pk.target_id = au.local_id
          AND pk.keyword = own.keyword
          AND pk.op = 'remove'
    )
    UNION
    SELECT au.account_id, au.local_id, pk.keyword
    FROM app_view_authored au
    JOIN patch_keywords pk
      ON pk.account_id = au.account_id
     AND pk.target_kind = 'authored'
     AND pk.target_id = au.local_id
     AND pk.op = 'add'
);

-- Effective mailboxes per message, with each mailbox's effective role and
-- name. An authored message sits in its scope: `mailbox_id` is the mailbox
-- holding the scope's role, or NULL when no mailbox does (always so for
-- `outbox`). Patches that target it move it like any other message.
CREATE VIEW app_view_message_mailboxes AS
SELECT
    mm.account_id  AS account_id,
    mm.provider_id AS message_id,
    'remote'       AS kind,
    mm.mailbox_id  AS mailbox_id,
    mb.role        AS role,
    mb.name        AS name
FROM view_message_mailboxes mm
LEFT JOIN app_view_mailboxes mb
  ON mb.account_id = mm.account_id
 AND mb.mailbox_id = mm.mailbox_id
UNION ALL
SELECT account_id, message_id, 'authored', mailbox_id, role, name
FROM (
    SELECT
        au.account_id AS account_id,
        au.local_id   AS message_id,
        mb.mailbox_id AS mailbox_id,
        au.scope_role AS role,
        mb.name       AS name
    FROM app_view_authored au
    LEFT JOIN app_view_mailboxes mb
      ON mb.account_id = au.account_id
     AND mb.role = au.scope_role
    WHERE mb.mailbox_id IS NULL
       OR NOT EXISTS (
            SELECT 1 FROM patch_mailboxes pm
            WHERE pm.account_id = au.account_id
              AND pm.target_kind = 'authored'
              AND pm.target_id = au.local_id
              AND pm.mailbox_id = mb.mailbox_id
              AND pm.op = 'remove'
       )
    UNION
    SELECT au.account_id, au.local_id, pm.mailbox_id, mb.role, mb.name
    FROM app_view_authored au
    JOIN patch_mailboxes pm
      ON pm.account_id = au.account_id
     AND pm.target_kind = 'authored'
     AND pm.target_id = au.local_id
     AND pm.op = 'add'
    LEFT JOIN app_view_mailboxes mb
      ON mb.account_id = pm.account_id
     AND mb.mailbox_id = pm.mailbox_id
);
