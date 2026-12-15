//! A small deterministic property test: random user commands, outcome faults,
//! restarts, and sync cycles against a simulated provider, checking the
//! per-step MUSTs, then a healthy drain that must converge. (The full
//! reference model with proptest is a later step.)

use std::collections::BTreeMap;

use super::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self, below: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % below
    }
}

#[derive(Default)]
struct Provider {
    drafts: BTreeMap<ProviderId, Rev>,
    sent: BTreeMap<ProviderId, LocalId>,
    minted: u32,
}

impl Provider {
    fn rows(&self) -> Vec<RemoteMessage> {
        let drafts = self
            .drafts
            .iter()
            .map(|(id, r)| draft_row(id.as_str(), "m", r.get()));
        let sent = self.sent.keys().map(|id| sent_row(id.as_str(), "m"));
        drafts.chain(sent).collect()
    }

    /// Performs `command` on the provider and returns what the adapter would
    /// report when it all works.
    fn apply(&mut self, command: &ProviderCommand) -> ProviderOutcome {
        self.minted += 1;
        let fresh = pid(&format!("p{}", self.minted));
        match command {
            ProviderCommand::SaveDraft { content, .. } => {
                self.drafts.insert(fresh.clone(), content.rev);
                ProviderOutcome::Copy(CopyOutcome::Done {
                    readback: readback(
                        vec![draft_row(fresh.as_str(), "m", content.rev.get())],
                        vec![],
                    ),
                })
            }
            ProviderCommand::DestroyCopy { copy, .. } => {
                self.drafts.remove(copy);
                ProviderOutcome::Copy(CopyOutcome::Done {
                    readback: readback(vec![], vec![copy.clone()]),
                })
            }
            ProviderCommand::Send { .. } => {
                self.sent.insert(fresh.clone(), m());
                ProviderOutcome::Send(SendOutcome::Accepted {
                    filing: SendFiling::Provider,
                    readback: readback(vec![sent_row(fresh.as_str(), "m")], vec![]),
                })
            }
            ProviderCommand::FileSent { .. } => unreachable!("provider files"),
        }
    }
}

fn is_copy_command(command: &ProviderCommand) -> bool {
    !matches!(command, ProviderCommand::Send { .. })
}

struct Sim {
    world: World,
    provider: Provider,
    pending: Vec<(CallId, ProviderCommand)>,
    rng: Rng,
    healthy: bool,
}

impl Sim {
    fn new(seed: u64) -> Self {
        let mut sim = Self {
            world: World::new(),
            provider: Provider::default(),
            pending: Vec::new(),
            rng: Rng(seed),
            healthy: false,
        };
        sim.step(Event::User(Command::Compose {
            id: m(),
            body: body("hello"),
        }));
        sim
    }

    /// Steps and checks the per-step MUSTs. A rejection must leave the state alone.
    fn step(&mut self, event: Event) {
        let before = self.world.kernel.clone();
        let before_send = before.authored(&m()).map(|a| a.send.clone());
        let before_op = before.authored(&m()).map(|a| a.copies.op.clone());
        let before_observations = before.authored(&m()).map(|a| a.copies.observations);
        let sent_before = self.provider.sent.len();
        if self.world.try_step(event.clone()).is_err() {
            assert_eq!(self.world.kernel, before, "rejection changed state");
            return;
        }
        let executes = self.world.executes();

        // no-write-while-settling: nothing is issued to an unsettled scope
        // before its settle_at
        let blocked = match before_observations {
            Some(Observations::Unsettled { settle_at, .. }) => self.world.clocks().mono < settle_at,
            _ => false,
        };
        assert!(
            !blocked || executes.is_empty(),
            "{event:?} issued {executes:?}"
        );
        // settled-decisions: a copy command needs a Current scope
        if executes.iter().any(|(_, c)| is_copy_command(c)) {
            assert_eq!(
                self.world.entity().copies.observations,
                Observations::Current
            );
        }
        // one-copy-op, no-repeat-on-stale: a copy command is issued only when the
        // op just became idle by the event that idles it
        let copy_commands = executes.iter().filter(|(_, c)| is_copy_command(c)).count();
        assert!(copy_commands <= 1);
        if copy_commands == 1 {
            let ok = match (&before_op, &event) {
                (None | Some(CopyOp::Idle), _) => true,
                (Some(CopyOp::InFlight { call, .. }), Event::Provider(answered, _)) => {
                    call == answered
                }
                (Some(CopyOp::Backoff { .. }), Event::Tick) => true,
                (
                    Some(CopyOp::Stuck { .. }),
                    Event::Restarted
                    | Event::User(Command::RetryCopy { .. } | Command::Edit { .. }),
                ) => true,
                _ => false,
            };
            assert!(ok, "{before_op:?} / {event:?}");
        }
        // send-at-most-once: Execute(Send) only from the rows that name it
        let sends = executes.iter().filter(|(_, c)| !is_copy_command(c)).count();
        assert!(sends <= 1);
        if sends == 1 {
            let ok = matches!(
                (&before_send, &event),
                (
                    Some(Send::Composing),
                    Event::User(Command::Send { due: None, .. })
                ) | (Some(Send::Held { .. } | Send::Retrying { .. }), Event::Tick)
                    | (
                        Some(Send::Uncertain { .. } | Send::Failed { .. }),
                        Event::User(Command::RetrySend { .. }),
                    )
            );
            assert!(ok, "{before_send:?} / {event:?}");
        }
        // sent-copy-kept: nothing destroys a Sent copy
        for (_, command) in &executes {
            if let ProviderCommand::DestroyCopy { copy, .. } = command {
                assert!(
                    !self.provider.sent.contains_key(copy),
                    "destroyed a Sent copy"
                );
            }
        }
        assert!(self.provider.sent.len() >= sent_before);

        if matches!(event, Event::Restarted) {
            // calls in flight at a crash are lost; the provider may have applied them
            for (_, command) in std::mem::take(&mut self.pending) {
                if self.rng.next(2) == 0 {
                    self.provider.apply(&command);
                }
            }
        }
        self.pending.extend(executes);
    }

    fn deliver(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let at = self.rng.next(self.pending.len() as u64) as usize;
        let (call, command) = self.pending.remove(at);
        let fault = if self.healthy { 9 } else { self.rng.next(10) };
        let outcome = match fault {
            0 | 1 => match &command {
                ProviderCommand::Send { .. } => ProviderOutcome::Send(not_dispatched()),
                _ => ProviderOutcome::Copy(not_applied()),
            },
            2 => {
                // unknown: may or may not have been applied
                if self.rng.next(2) == 0 {
                    self.provider.apply(&command);
                }
                match &command {
                    ProviderCommand::Send { .. } => ProviderOutcome::Send(send_unknown()),
                    _ => ProviderOutcome::Copy(CopyOutcome::Unknown {
                        cause: Uncertainty::Reported("lost".into()),
                    }),
                }
            }
            _ => self.provider.apply(&command),
        };
        self.step(Event::Provider(call, outcome));
    }

    fn sync(&mut self) {
        self.step(Event::Remote(RemoteDelta::CycleStarted));
        let ids = CompleteIdSet(
            self.provider
                .drafts
                .keys()
                .chain(self.provider.sent.keys())
                .cloned()
                .collect(),
        );
        self.step(Event::Remote(RemoteDelta::Snapshot {
            scope: Scope::Account,
            page: self.provider.rows(),
            ids: Some(ids),
            next: Checkpoint::default(),
        }));
        self.step(Event::Remote(RemoteDelta::CycleCompleted));
    }

    fn user(&mut self, command: Command) {
        self.step(Event::User(command));
    }

    fn random_action(&mut self) {
        match self.rng.next(15) {
            0 => self.user(Command::Edit {
                id: m(),
                body: body("edited"),
            }),
            1 => self.user(Command::Send { id: m(), due: None }),
            2 => {
                self.user(Command::Send {
                    id: m(),
                    due: Some(HoldRequest::UndoWindow),
                });
            }
            3 => self.user(Command::CancelSend { id: m() }),
            4 => self.user(Command::RetrySend { id: m() }),
            9 => self.user(Command::RetryCopy { id: m() }),
            5 if self.rng.next(4) == 0 => self.user(Command::Discard { id: m() }),
            6 => {
                self.world.now_ms += self.rng.next(5_000);
                self.step(Event::Tick);
            }
            7 if self.rng.next(4) == 0 => {
                self.world.now_ms = self.rng.next(100);
                self.step(Event::Restarted);
            }
            8 => self.sync(),
            _ => self.deliver(),
        }
    }

    /// Healthy provider, advancing ticks, completing cycles: copies converge.
    fn drain(&mut self) {
        self.healthy = true;
        for round in 0..60 {
            while !self.pending.is_empty() {
                self.deliver();
            }
            self.world.now_ms += 100_000;
            self.step(Event::Tick);
            self.sync();
            if let Some(a) = self.world.kernel.authored(&m()) {
                let command = match a.send {
                    Send::Uncertain { .. } | Send::Failed { .. } if round > 20 => {
                        Some(Command::Discard { id: m() })
                    }
                    Send::Uncertain { .. } | Send::Failed { .. } => {
                        Some(Command::RetrySend { id: m() })
                    }
                    _ if matches!(a.copies.op, CopyOp::Stuck { .. }) => {
                        Some(Command::RetryCopy { id: m() }) // the user retries a stuck copy
                    }
                    _ => None,
                };
                if let Some(command) = command {
                    self.step(Event::User(command));
                }
            }
        }
    }
}

#[test]
fn random_runs_keep_the_invariants_and_converge() {
    for seed in 0..300 {
        let mut sim = Sim::new(seed);
        for _ in 0..80 {
            sim.random_action();
        }
        sim.drain();

        let drafts_of_m: Vec<_> = sim.provider.drafts.values().copied().collect();
        match sim.world.kernel.authored(&m()) {
            None => {
                assert!(
                    drafts_of_m.is_empty(),
                    "seed {seed}: a draft survived retirement"
                );
            }
            Some(entity) => match &entity.send {
                Send::Composing => {
                    assert_eq!(drafts_of_m, [entity.content.rev], "seed {seed}");
                    assert_eq!(entity.copies.op, CopyOp::Idle, "seed {seed}");
                }
                Send::Held { .. } => unreachable!("seed {seed}: drained past every hold"),
                other => panic!(
                    "seed {seed}: ended in {other:?}\n{entity:?}\n{:?}",
                    sim.provider.sent
                ),
            },
        }
    }
}
