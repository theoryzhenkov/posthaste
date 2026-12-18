//! Exhaustive proof of `view-matches-apply` (docs/kernel/L1-kernel §9):
//! across every combination of base state, patch (none / destroy / all 81 valid
//! deltas over 2 mailboxes x 2 keywords), and authored-message hiding, the SQL
//! views (`view_messages`, `view_message_mailboxes`, `view_message_keywords`)
//! agree identically with Rust's `posthaste_algebra::apply(base, patch)`.

use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::{apply, Delta, Entry, MessageState, Origin, Patch, Version};
use posthaste_kernel::Writes;
use posthaste_kernel_store::KernelStore;
use posthaste_planner::{PatchRow, PatchWrite, Retirement};
use posthaste_port::{Content, MessageMeta};
use posthaste_send::{compose, Retirement as SendRetirement, Write as SendWrite};
use posthaste_vocab::{
    AccountId, BlobId, Keyword, LocalId, MailboxId, MessageIdHeader, MessageRef, ProviderId,
    SystemKeyword, ThreadId, Timestamp,
};

fn acc() -> AccountId {
    AccountId::new("a1").unwrap()
}

fn pid() -> ProviderId {
    ProviderId::new("m1").unwrap()
}

fn lid() -> LocalId {
    LocalId::new("l1").unwrap()
}

fn all_mailboxes() -> [MailboxId; 2] {
    [
        MailboxId::new("inbox").unwrap(),
        MailboxId::new("arch").unwrap(),
    ]
}

fn all_keywords() -> [Keyword; 2] {
    [
        Keyword::System(SystemKeyword::Seen),
        Keyword::System(SystemKeyword::Flagged),
    ]
}

fn state_from_bits(bits: u8) -> MessageState {
    let mbs = all_mailboxes();
    let kws = all_keywords();
    let mut mailboxes = BTreeSet::new();
    let mut keywords = BTreeSet::new();
    for (i, m) in mbs.iter().enumerate() {
        if bits & (1 << i) != 0 {
            mailboxes.insert(m.clone());
        }
    }
    for (i, k) in kws.iter().enumerate() {
        if bits & (1 << (i + 2)) != 0 {
            keywords.insert(k.clone());
        }
    }
    MessageState {
        mailboxes,
        keywords,
    }
}

/// Every valid disjoint Delta over 2 mailboxes x 2 keywords: 3^4 = 81 deltas
/// (each element is untouched, added, or removed).
fn all_deltas() -> Vec<Delta> {
    let mut out = Vec::with_capacity(81);
    for code in 0..81u8 {
        let mut add_bits = 0u8;
        let mut rem_bits = 0u8;
        let mut n = code;
        for bit in 0..4u8 {
            match n % 3 {
                1 => add_bits |= 1 << bit,
                2 => rem_bits |= 1 << bit,
                _ => {}
            }
            n /= 3;
        }
        out.push(Delta::new(state_from_bits(add_bits), state_from_bits(rem_bits)).unwrap());
    }
    out
}

#[test]
fn view_sql_matches_rust_apply_exhaustively() {
    let store = KernelStore::open_in_memory().unwrap();
    let account = acc();
    let id = pid();
    let local = lid();
    let mid = MessageIdHeader::from_local(&local).normalized().to_owned();

    // Attach meta carrying the authored Message-ID so we can toggle hiding via
    // inserting/removing the authored entity.
    let meta = MessageMeta {
        subject: "s".into(),
        from: vec![],
        to: vec![],
        cc: vec![],
        bcc: vec![],
        reply_to: vec![],
        date: Timestamp::from_unix_timestamp(0).unwrap(),
        preview: String::new(),
        size: 0,
        has_attachment: false,
        thread_id: ThreadId::new("t1").unwrap(),
        blob_id: BlobId::new("b1").unwrap(),
        message_id: Some(mid),
        in_reply_to: None,
        authored_local_id: None,
    };
    store
        .apply_writes(
            &account,
            &Writes {
                metas: vec![(id.clone(), meta)],
                ..Writes::default()
            },
        )
        .unwrap();

    let deltas = all_deltas();
    assert_eq!(deltas.len(), 81);

    let mut base_cases: Vec<Option<MessageState>> = vec![None];
    for bits in 0..16u8 {
        base_cases.push(Some(state_from_bits(bits)));
    }

    let mut patch_cases: Vec<Option<Patch>> = vec![None, Some(Patch::Destroy)];
    patch_cases.extend(deltas.into_iter().map(|d| Some(Patch::Change(d))));

    let mut checked = 0usize;
    let mut version = 1u64;

    for hidden in [false, true] {
        let authored_write = if hidden {
            SendWrite::Upsert(compose(local.clone(), Content::default()))
        } else {
            SendWrite::Remove {
                local: local.clone(),
                retirement: SendRetirement::Destroyed,
            }
        };
        store
            .apply_writes(
                &account,
                &Writes {
                    authored: vec![authored_write],
                    ..Writes::default()
                },
            )
            .unwrap();

        for base in &base_cases {
            version += 1;
            let entry = match base {
                Some(s) => Entry::Present {
                    value: s.clone(),
                    version: Version(version),
                    origin: Origin::Fact,
                },
                None => Entry::Gone {
                    version: Version(version),
                },
            };
            store
                .apply_writes(
                    &account,
                    &Writes {
                        messages: BTreeMap::from([(id.clone(), entry)]),
                        ..Writes::default()
                    },
                )
                .unwrap();

            for patch in &patch_cases {
                let patch_write = match patch {
                    Some(p) => PatchWrite::Upsert(PatchRow {
                        target: MessageRef::Remote(id.clone()),
                        patch: p.clone(),
                        attempts: 0,
                        not_before: None,
                        order: 1,
                        unconfirmed: false,
                    }),
                    None => {
                        PatchWrite::Delete(MessageRef::Remote(id.clone()), Retirement::Satisfied)
                    }
                };
                store
                    .apply_writes(
                        &account,
                        &Writes {
                            patches: vec![patch_write],
                            ..Writes::default()
                        },
                    )
                    .unwrap();

                let expected: Option<MessageState> = if hidden {
                    None
                } else {
                    match (base, patch) {
                        (None, _) | (_, Some(Patch::Destroy)) => None,
                        (Some(s), None) => Some(s.clone()),
                        (Some(s), Some(Patch::Change(d))) => Some(apply(s, d)),
                    }
                };

                let got = store.view_message(&account, &id).unwrap();
                assert_eq!(
                    got, expected,
                    "SQL view diverged for hidden={hidden}, base={base:?}, patch={patch:?}"
                );

                // Verify mailbox counts agree with the visible state.
                let counts = store.view_mailbox_counts(&account).unwrap();
                let mut expected_counts = BTreeMap::new();
                if let Some(ref st) = expected {
                    for m in &st.mailboxes {
                        expected_counts.insert(m.clone(), 1);
                    }
                }
                assert_eq!(counts, expected_counts);
                checked += 1;
            }
        }
    }

    // 2 (hidden) x 17 (base: Gone + 16 states) x 83 (None + Destroy + 81 deltas) = 2,822 cases
    assert_eq!(checked, 2 * 17 * 83);
}
