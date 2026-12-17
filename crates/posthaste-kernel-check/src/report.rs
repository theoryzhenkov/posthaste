//! Runs a scenario of the model and describes what the checker found.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use posthaste_algebra::Entry;
use stateright::{Checker, Expectation, HasDiscoveries, Model};

use crate::ids::{Mess, Msg};
use crate::model::{Action, Bounds, KernelModel, State};
use crate::props::name;
use crate::scenarios::Scenario;

/// Checker threads: `POSTHASTE_CHECK_THREADS`, else half the available cores.
pub fn default_threads() -> usize {
    std::env::var("POSTHASTE_CHECK_THREADS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)))
}

pub struct Counterexample {
    pub property: &'static str,
    pub steps: Vec<(String, String)>,
    pub note: Option<String>,
}

pub struct Report {
    pub bounds: Bounds,
    pub states: usize,
    pub unique: usize,
    pub depth: usize,
    pub elapsed: Duration,
    /// The search ended because the state target was reached, not because the
    /// space was exhausted.
    pub truncated: bool,
    pub violated: Vec<Counterexample>,
    pub held: Vec<&'static str>,
    pub witnessed: Vec<&'static str>,
    pub unwitnessed: Vec<&'static str>,
}

impl Report {
    pub fn violated(&self, property: &str) -> Option<&Counterexample> {
        self.violated
            .iter()
            .find(|found| found.property == property)
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "bounds: {:?}\nstates generated: {}, unique: {}, max depth: {}, time: {:.1?}, {}",
            self.bounds,
            self.states,
            self.unique,
            self.depth,
            self.elapsed,
            if self.truncated {
                "TRUNCATED at the state target (not exhaustive)"
            } else {
                "exhausted"
            },
        );
        let _ = writeln!(out, "\nVIOLATED ({}):", self.violated.len());
        for found in &self.violated {
            let _ = writeln!(
                out,
                "\n  {} ({} steps){}",
                found.property,
                found.steps.len(),
                found
                    .note
                    .as_ref()
                    .map(|n| format!(" -- {n}"))
                    .unwrap_or_default()
            );
            for (index, (action, state)) in found.steps.iter().enumerate() {
                let _ = writeln!(out, "    {:>2}. {action}\n        {state}", index + 1);
            }
        }
        let _ = writeln!(out, "\nHELD (no counterexample found): {:?}", self.held);
        let _ = writeln!(out, "WITNESSED: {:?}", self.witnessed);
        let _ = writeln!(out, "NOT WITNESSED: {:?}", self.unwitnessed);
        out
    }
}

/// One line of state for a trace.
pub fn brief(s: &State) -> String {
    let base: Vec<String> = Msg::ALL
        .iter()
        .filter_map(|m| match s.store.base.get(&m.id())? {
            Entry::Present {
                value,
                version,
                origin,
            } => {
                let mess = Mess::of(value);
                Some(format!(
                    "{m:?}@{}{origin:?}={}/{}",
                    version.0, mess.mb, mess.kw
                ))
            }
            Entry::Gone { version } => Some(format!("{m:?}@{} gone", version.0)),
        })
        .collect();
    let rows: Vec<String> = s
        .store
        .patches
        .values()
        .map(|r| {
            format!(
                "{:?}:{:?} a{} nb{:?}",
                r.target,
                r.patch,
                r.attempts,
                r.not_before.map(|i| i.as_nanos())
            )
        })
        .collect();
    let send: Vec<String> = s
        .store
        .authored
        .values()
        .map(|a| format!("{:?}", a.send))
        .collect();
    let server: Vec<String> = s
        .prov
        .hist
        .iter()
        .map(|(m, h)| {
            let h: Vec<String> = h
                .iter()
                .map(|(v, st)| {
                    st.map_or_else(
                        || format!("{v}:gone"),
                        |st| format!("{v}:{}/{}", st.mb, st.kw),
                    )
                })
                .collect();
            format!("{m:?}[{}]", h.join(" "))
        })
        .collect();
    format!(
        "t={} {:?}{} | base {base:?} | rows {rows:?} | send {send:?} | journal {:?} | server {server:?} | lingering {} | notices {} | ckpt {:?}",
        s.now,
        s.driver,
        if s.online { "" } else { " OFFLINE" },
        s.store.journal,
        s.prov.lingering.len(),
        s.store.notices,
        s.store.checkpoint.as_ref().map(|c| c.seq),
    )
}

type Found = std::collections::HashMap<&'static str, stateright::Path<State, Action>>;

struct Explored {
    found: Found,
    states: usize,
    unique: usize,
    depth: usize,
    done: bool,
}

fn explore(
    bounds: Bounds,
    target_states: usize,
    only: Option<&'static str>,
    threads: usize,
) -> Explored {
    let mut builder = KernelModel::new(bounds)
        .checker()
        .target_state_count(target_states)
        .threads(threads);
    if let Some(property) = only {
        builder = builder.finish_when(HasDiscoveries::AnyOf(
            BTreeSet::from([property]).into_iter().collect(),
        ));
    }
    let checker = builder.spawn_bfs().join();
    Explored {
        found: checker.discoveries(),
        states: checker.state_count(),
        unique: checker.unique_state_count(),
        depth: checker.max_depth(),
        done: checker.is_done(),
    }
}

fn describe(
    judge: &KernelModel,
    property: &'static str,
    path: &stateright::Path<State, Action>,
) -> Counterexample {
    let steps = path
        .clone()
        .into_vec()
        .windows(2)
        .map(|pair| {
            let action: &Action = pair[0].1.as_ref().expect("a step has an action");
            (format!("{action:?}"), brief(&pair[1].0))
        })
        .collect();
    let note = (property == name::LIVENESS)
        .then(|| judge.drain(path.last_state()).err())
        .flatten();
    Counterexample {
        property,
        steps,
        note,
    }
}

/// Explores the scenario. Parallel BFS does not discover in depth order, so
/// with several threads each violated property is searched again on one
/// thread, which stops at the first (and so the shortest) counterexample.
pub fn run(scenario: &Scenario, threads: usize) -> Report {
    // For development: `KERNEL_CHECK_TARGET=20000000` caps the state count.
    let target = std::env::var("KERNEL_CHECK_TARGET")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(scenario.target_states);
    let scenario = &Scenario {
        target_states: target,
        name: scenario.name.clone(),
        bounds: scenario.bounds,
    };
    let judge = KernelModel::new(scenario.bounds);
    let properties = judge.properties();
    let started = Instant::now();
    let full = explore(scenario.bounds, scenario.target_states, None, threads);
    let elapsed = started.elapsed();

    let (mut violated, mut held, mut witnessed, mut unwitnessed) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for property in &properties {
        match (&property.expectation, full.found.get(property.name)) {
            (Expectation::Sometimes, Some(_)) => witnessed.push(property.name),
            (Expectation::Sometimes, None) => unwitnessed.push(property.name),
            (_, None) => held.push(property.name),
            (_, Some(path)) => {
                let path = if threads > 1 {
                    let shortest = explore(
                        scenario.bounds,
                        scenario.target_states,
                        Some(property.name),
                        1,
                    );
                    shortest
                        .found
                        .get(property.name)
                        .cloned()
                        .unwrap_or_else(|| path.clone())
                } else {
                    path.clone()
                };
                violated.push(describe(&judge, property.name, &path));
            }
        }
    }
    Report {
        bounds: scenario.bounds,
        states: full.states,
        unique: full.unique,
        depth: full.depth,
        elapsed,
        truncated: !full.done || full.states >= scenario.target_states,
        violated,
        held,
        witnessed,
        unwitnessed,
    }
}

/// Runs each scenario to exhaustion (or its state target) and prints its
/// report, then a summary of which properties failed where and the sizes.
pub fn run_scenarios(scenarios: &[Scenario], threads: usize) -> Vec<(String, Report)> {
    let mut reports = Vec::new();
    // For development: `KERNEL_CHECK_FILTER=send` runs only scenarios whose name has it.
    let filter = std::env::var("KERNEL_CHECK_FILTER").unwrap_or_default();
    for scenario in scenarios.iter().filter(|s| s.name.contains(&filter)) {
        println!("=== {}", scenario.name);
        let report = run(scenario, threads);
        println!("{}", report.render());
        reports.push((scenario.name.clone(), report));
    }
    println!("=== summary (property: shortest counterexample, scenario)");
    let mut shortest: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
    for (scenario, report) in &reports {
        for found in &report.violated {
            let entry = shortest
                .entry(found.property)
                .or_insert((usize::MAX, scenario.as_str()));
            if found.steps.len() < entry.0 {
                *entry = (found.steps.len(), scenario);
            }
        }
    }
    for (property, (len, scenario)) in &shortest {
        println!("  VIOLATED {property}: {len} steps ({scenario})");
    }
    for (scenario, report) in &reports {
        println!(
            "  {scenario}: {} unique states ({} generated) in {:.1?}{}",
            report.unique,
            report.states,
            report.elapsed,
            if report.truncated { " (truncated)" } else { "" }
        );
    }
    reports
}

/// The names of the properties violated in any report.
pub fn violated_names(reports: &[(String, Report)]) -> BTreeSet<&'static str> {
    reports
        .iter()
        .flat_map(|(_, report)| report.violated.iter().map(|found| found.property))
        .collect()
}
