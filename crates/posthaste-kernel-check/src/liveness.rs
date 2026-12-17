//! Bounded liveness: from any reached state, with the user, the foreign writer
//! and the faults stopped and the provider reachable, the driver alone brings
//! the account to rest.
//!
//! Stateright's `eventually` is unsound on paths that close a cycle or join a
//! DAG, and this model has both, so liveness is a *drain* evaluated on each
//! state: restart if down, finish the command in flight (the provider applies
//! it and answers honestly), then pull a fresh listing, claim, and advance the
//! clock to the next deadline, until nothing is left to do. Within
//! [`MAX_STEPS`] the account must rest:
//!
//! - the journal, patch plane and mailbox requests are empty;
//! - base equals the server, message by message;
//! - every authored message is retired, `Composing`, `Failed` or `Uncertain`.

use posthaste_algebra::Entry;
use posthaste_send::SendState;

use crate::ids::{Mess, Msg};
use crate::model::{Action, Driver, KernelModel, State};
use crate::provider::{ListingKind, Reach};

const MAX_STEPS: usize = 200;

impl KernelModel {
    fn drain_step(&self, s: &mut State, action: &Action) -> Result<(), String> {
        self.step(s, action)
            .ok_or_else(|| format!("the drain could not take {action:?}"))
    }

    /// A fresh pull, then a claim; true if the claim took a command.
    fn pull_and_claim(&self, s: &mut State) -> Result<bool, String> {
        let picks = s
            .prov
            .pick_choices(posthaste_port::Tier::Linearizable)
            .into_iter()
            .map(|(m, indices)| (m, indices[0]))
            .collect();
        self.drain_step(
            s,
            &Action::Pull {
                picks,
                listing: ListingKind::Latest,
            },
        )?;
        self.drain_step(s, &Action::Claim)?;
        Ok(matches!(s.driver, Driver::Claimed))
    }

    /// Runs the driver alone until nothing is left to do; `Err` says why the
    /// account does not rest.
    pub fn drain(&self, start: &State) -> Result<(), String> {
        let mut s = start.clone();
        s.online = true;
        s.left.pulls = u8::MAX;
        for _ in 0..MAX_STEPS {
            let action = match &s.driver {
                Driver::Down => Action::Restart,
                Driver::Claimed => Action::Reach(Reach::Applied),
                Driver::Reached { known, .. } => Action::Answer { known: *known },
                Driver::Answered(_) => Action::Settle,
                Driver::Idle => {
                    // Pulls are free in the drain; keep the budget out of the
                    // comparison that detects rest.
                    let before = shape(&s);
                    let claimed = self.pull_and_claim(&mut s)?;
                    if claimed {
                        continue;
                    }
                    if shape(&s) == before && self.step(&mut s, &Action::Advance).is_none() {
                        return rests(&s);
                    }
                    continue;
                }
            };
            self.drain_step(&mut s, &action)?;
        }
        Err(format!("still busy after {MAX_STEPS} steps"))
    }
}

/// What a drain round may change: everything but versions and pull budgets,
/// which a pull moves even when nothing else does.
fn shape(s: &State) -> String {
    let store = &s.store;
    let base: Vec<_> = store
        .base
        .iter()
        .map(|(id, e)| match e {
            Entry::Present { value, .. } => (id, Some(value)),
            Entry::Gone { .. } => (id, None),
        })
        .collect();
    format!(
        "{base:?} {:?} {:?} {:?} {} {}",
        store.patches, store.authored, store.journal, store.notices, s.now
    )
}

fn rests(s: &State) -> Result<(), String> {
    let store = &s.store;
    if !store.journal.is_empty() {
        return Err("a command is still journaled".to_owned());
    }
    if !store.patches.is_empty() {
        return Err(format!(
            "patch rows remain: {:?}",
            store.patches.values().collect::<Vec<_>>()
        ));
    }
    if !store.requests.is_empty() {
        return Err("mailbox requests remain".to_owned());
    }
    for m in Msg::ALL {
        let base = match store.base.get(&m.id()) {
            Some(Entry::Present { value, .. }) => Some(Mess::of(value)),
            _ => None,
        };
        if base != s.prov.current(m) {
            return Err(format!(
                "base shows {base:?} for {m:?}, the server {:?}",
                s.prov.current(m)
            ));
        }
    }
    for authored in store.authored.values() {
        if !matches!(
            authored.send,
            SendState::Composing | SendState::Failed { .. } | SendState::Uncertain
        ) {
            return Err(format!("the authored message rests in {:?}", authored.send));
        }
    }
    Ok(())
}
