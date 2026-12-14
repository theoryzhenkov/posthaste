use posthaste_domain_model::MailboxId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImapMailboxReplacementDelta {
    pub add: Vec<MailboxId>,
    pub remove: Vec<MailboxId>,
}

pub fn imap_mailbox_replacement_delta(
    current_mailbox_ids: &[MailboxId],
    target_mailbox_ids: &[MailboxId],
) -> ImapMailboxReplacementDelta {
    let current = current_mailbox_ids
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let target = target_mailbox_ids
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();

    ImapMailboxReplacementDelta {
        add: target.difference(&current).cloned().collect(),
        remove: current.difference(&target).cloned().collect(),
    }
}
