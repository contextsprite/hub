//! "This broke for me": a person's report that something went wrong, and
//! the experiments that were on when they made it. An experiment is
//! something the box does differently for a while; the report keeps their
//! names as they were then, so it can be told later whether one of them
//! was the cause.

use anyhow::{Result, bail};
use sprite_proto::{Experiment, PROBLEM_SAID_MAX, ProblemGroup, ProblemNew, ProblemReport};

use crate::store::Store;

/// Every experiment the box knows, as name and title. All start off. What
/// an experiment does lives with its own code, which asks [`is_on`].
pub const EXPERIMENTS: &[(&str, &str)] = &[("request_recording", "Request recording")];

/// The most reports counted into groups: the latest ones.
const GROUPED: usize = 10_000;

fn key(name: &str) -> String {
    format!("experiment:{name}")
}

pub fn is_on(store: &Store, name: &str) -> bool {
    store.meta(&key(name)).ok().flatten().as_deref() == Some("on")
}

pub fn experiments(store: &Store) -> Vec<Experiment> {
    EXPERIMENTS
        .iter()
        .map(|(name, title)| Experiment {
            name: name.to_string(),
            title: title.to_string(),
            on: is_on(store, name),
        })
        .collect()
}

/// Switch one on or off. False when there is none with this name.
pub fn set(store: &Store, name: &str, on: bool) -> Result<bool> {
    if !EXPERIMENTS.iter().any(|(n, _)| *n == name) {
        return Ok(false);
    }
    store.set_meta(&key(name), if on { "on" } else { "off" })?;
    Ok(true)
}

/// Keep a report with the experiments that are on at this moment.
pub fn add(store: &Store, mut new: ProblemNew) -> Result<ProblemReport> {
    new.place = new.place.trim().to_string();
    new.about = new.about.trim().to_string();
    new.said = new.said.trim().to_string();
    if new.place.is_empty() {
        bail!("a report says where it was made");
    }
    if new.place.chars().count() > 64 || new.about.chars().count() > 128 {
        bail!("where the report was made, or what it is about, is too long");
    }
    if new.said.chars().count() > PROBLEM_SAID_MAX {
        bail!("the sentence is too long: at most {PROBLEM_SAID_MAX} characters");
    }
    let on: Vec<String> = experiments(store).into_iter().filter(|e| e.on).map(|e| e.name).collect();
    store.problem_add(&new, &on)
}

/// The reports counted by experiment and kind, the most reported first.
pub fn groups(store: &Store) -> Result<Vec<ProblemGroup>> {
    let mut groups: Vec<ProblemGroup> = Vec::new();
    for report in store.problems(GROUPED)? {
        let none = [String::new()];
        let names = if report.experiments.is_empty() { &none[..] } else { &report.experiments[..] };
        for name in names {
            let at = match groups.iter().position(|g| g.experiment == *name && g.kind == report.kind) {
                Some(at) => at,
                None => {
                    groups.push(ProblemGroup {
                        experiment: name.clone(),
                        kind: report.kind,
                        ..Default::default()
                    });
                    groups.len() - 1
                }
            };
            let group = &mut groups[at];
            group.count += 1;
            group.unseen += u64::from(!report.seen);
            group.latest = group.latest.max(report.at);
        }
    }
    groups.sort_by(|a, b| b.count.cmp(&a.count).then(b.latest.cmp(&a.latest)));
    Ok(groups)
}
