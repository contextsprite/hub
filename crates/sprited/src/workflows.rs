//! Workflows: small state machines a person sets up over what their
//! sources bring in.
//!
//! Every state waits for one input, or none: a new item that passes the
//! state's checks, or an amount of time. Entering a state is the only
//! moment anything is done. The first state waits for an item, and each
//! item that passes starts one run. Runs are kept in the person's database
//! with absolute times, so they carry on across a restart once the data is
//! unlocked again; while it is locked nothing runs.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};
use sprite_proto::{WfAction, WfCheck, WfInput, WfRun, WfStep, WorkflowChange, WorkflowDef, WorkflowInfo, new_id};

use crate::hub::Hub;
use crate::now;
use crate::store::Store;

/// The first state takes no item dated longer ago than this, unless it says
/// otherwise: mail from last week, or a position the phone held back while
/// out of reach, starts nothing.
const FRESH_SECS: u64 = 3600;
/// A run that passes through this many states without waiting has a loop in it.
const MAX_STEPS: usize = 40;
const MAX_WORKFLOWS: usize = 100;

/// An item as checks and text see it: `title`, `text`, `kind` and its fields.
type Context = Map<String, Value>;

fn word(context: &Context, field: &str) -> String {
    match context.get(field) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn holds(check: &WfCheck, context: &Context) -> bool {
    let have = word(context, &check.field);
    let (a, b) = (have.trim().to_lowercase(), check.value.trim().to_lowercase());
    let numbers = || Some((a.parse::<f64>().ok()?, b.parse::<f64>().ok()?));
    match check.op.as_str() {
        "is" => a == b,
        "is_not" => a != b,
        "contains" => a.contains(&b),
        "has" => !a.is_empty(),
        "above" => numbers().is_some_and(|(a, b)| a > b),
        "below" => numbers().is_some_and(|(a, b)| a < b),
        _ => false,
    }
}

fn passes(input: &WfInput, context: &Context) -> bool {
    input.on == "item" && word(context, "kind") == input.kind && input.checks.iter().all(|c| holds(c, context))
}

/// Put an item's words where the text says `{title}`, `{text}` or `{field}`.
fn fill(text: &str, context: &Context) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        match rest[open..].find('}') {
            Some(close) => {
                out.push_str(&word(context, &rest[open + 1..open + close]));
                rest = &rest[open + close + 1..];
            }
            None => {
                out.push_str(&rest[open..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// What one pass over a person's workflows did.
#[derive(Default)]
struct Pass {
    /// Notices to announce on the person's phones.
    notices: Vec<u64>,
    changed: bool,
}

impl Hub {
    pub fn workflow_info(&self, store: &Store, id: &str) -> Result<Option<WorkflowInfo>> {
        let Some(mut info) = store.workflows()?.into_iter().find(|w| w.id == id) else {
            return Ok(None);
        };
        info.recent = store.runs_of(id, 20)?;
        // What lately would have started it: the person's check on a
        // workflow someone else wrote, before they switch it on.
        if let Some(input) = info.def.state(&info.def.start).and_then(|s| s.waits.as_ref()) {
            for hit in store.items_search("", std::slice::from_ref(&input.kind), 0, 0, 200)? {
                let Some((kind, title, _, _, payload)) = store.item(&hit.id)? else { continue };
                info.looked_at += 1;
                if passes(input, &context_of(&kind, &title, &payload)) {
                    info.would_start_count += 1;
                    if info.would_start.len() < 5 {
                        info.would_start.push(title);
                    }
                }
            }
        }
        Ok(Some(info))
    }

    /// Tell a person something: keep it as a notice and announce it on
    /// their phones.
    pub fn tell(&self, person_id: &str, store: &Store, title: &str, text: &str, by: &str) -> Result<u64> {
        let seq = store.notice_add(title, text, by)?;
        self.news.lock().unwrap().push((person_id.to_string(), seq));
        self.bump();
        Ok(seq)
    }

    /// An assistant wrote a workflow. It is kept switched off until the
    /// person reads it in the app and says yes; with `replaces`, it then
    /// takes that workflow's place.
    pub fn workflow_propose(&self, person_id: &str, store: &Store, def: &WorkflowDef, by: &str, replaces: &str) -> Result<WorkflowInfo> {
        def.check().map_err(|e| anyhow!(e))?;
        let all = store.workflows()?;
        if all.len() >= MAX_WORKFLOWS || all.iter().filter(|w| w.waiting).count() >= 10 {
            bail!("too many workflows are waiting for the person already; ask them to look at those first");
        }
        if !replaces.is_empty() && !all.iter().any(|w| w.id == replaces && !w.waiting) {
            bail!("there is no workflow {replaces} to replace");
        }
        if store.meta("workflow_seq")?.is_none() {
            store.set_meta("workflow_seq", &store.last_seq()?.to_string())?;
        }
        let id = new_id("wf");
        store.workflow_propose(&id, def, by, replaces)?;
        let what = if replaces.is_empty() {
            "wrote a workflow for you"
        } else {
            "wants to change a workflow"
        };
        self.tell(
            person_id,
            store,
            &format!("{by} {what}"),
            &format!("\"{}\" does nothing until you read it and switch it on, under Workflows.", def.name),
            &format!("agent:{by}"),
        )?;
        self.workflow_info(store, &id)?.ok_or_else(|| anyhow!("the workflow was not kept"))
    }

    pub fn workflow_add(&self, store: &Store, def: &WorkflowDef) -> Result<WorkflowInfo> {
        def.check().map_err(|e| anyhow!(e))?;
        if store.workflows()?.len() >= MAX_WORKFLOWS {
            bail!("that is the most workflows a person can have");
        }
        // Nothing that came in before now starts a run.
        if store.meta("workflow_seq")?.is_none() {
            store.set_meta("workflow_seq", &store.last_seq()?.to_string())?;
        }
        let id = new_id("wf");
        store.workflow_put(&id, def)?;
        self.bump();
        self.workflow_info(store, &id)?.ok_or_else(|| anyhow!("the workflow was not kept"))
    }

    /// Switch a workflow on or off, or rewrite it. Either way the runs it
    /// has under way stop: they were started under the old terms.
    pub fn workflow_change(&self, store: &Store, id: &str, change: &WorkflowChange) -> Result<Option<WorkflowInfo>> {
        let Some(before) = store.workflows()?.into_iter().find(|w| w.id == id) else {
            return Ok(None);
        };
        // Saying yes to a workflow written to take another's place.
        if before.waiting && change.enabled == Some(true) && !before.replaces.is_empty() {
            store.workflow_remove(&before.replaces)?;
        }
        if let Some(def) = &change.def {
            def.check().map_err(|e| anyhow!(e))?;
            store.workflow_put(id, def)?;
        }
        if let Some(enabled) = change.enabled {
            store.workflow_enable(id, enabled)?;
        }
        if change.def.is_some() || change.enabled == Some(false) {
            for (mut run, context) in store.runs_active()?.into_iter().filter(|(r, _)| r.workflow_id == id) {
                let why = if change.def.is_some() {
                    "The workflow was changed."
                } else {
                    "The workflow was switched off."
                };
                end(&mut run, "stopped", why);
                store.run_save(&run, &context)?;
            }
        }
        self.bump();
        self.workflow_info(store, id)
    }

    pub fn workflow_remove(&self, store: &Store, id: &str) -> Result<bool> {
        let removed = store.workflow_remove(id)?;
        self.bump();
        Ok(removed)
    }

    /// Do what entering `next` and every state after it asks, until a state
    /// waits or the run ends.
    fn advance(&self, store: &Store, def: &WorkflowDef, run: &mut WfRun, context: &Context, mut next: String, pass: &mut Pass) {
        for _ in 0..MAX_STEPS {
            let Some(state) = def.state(&next) else {
                let why = if next.is_empty() { "Done." } else { "It led to a state that is not there." };
                end(run, if next.is_empty() { "done" } else { "failed" }, why);
                return;
            };
            run.state = state.id.clone();
            run.wake_at = 0;
            if let Some(action) = &state.does {
                match self.act(store, &run.workflow_id, action, context, pass) {
                    Ok(text) => step(run, &text),
                    Err(e) => {
                        end(run, "failed", &format!("Could not {}: {e}", action.act));
                        return;
                    }
                }
            }
            match &state.waits {
                None => next = state.then.clone(),
                Some(input) if input.on == "time" => {
                    run.wake_at = now() + input.after_secs;
                    step(run, &format!("Waiting {}.", span(input.after_secs)));
                    return;
                }
                Some(input) => {
                    if input.within_secs > 0 {
                        run.wake_at = now() + input.within_secs;
                    }
                    step(run, &format!("Waiting for a new {} item.", input.kind));
                    return;
                }
            }
        }
        end(run, "failed", "It went round in a circle without waiting for anything.");
    }

    fn act(&self, store: &Store, workflow_id: &str, action: &WfAction, context: &Context, pass: &mut Pass) -> Result<String> {
        let (title, text) = (fill(&action.title, context), fill(&action.text, context));
        if title.is_empty() {
            bail!("its title came out empty");
        }
        let by = format!("workflow:{workflow_id}");
        match action.act.as_str() {
            "notify" => {
                pass.notices.push(store.notice_add(&title, &text, &by)?);
                Ok(format!("Told you: {title}"))
            }
            "note" => {
                store.note_create("note", &title, &text, &[], &by)?;
                Ok(format!("Wrote the note \"{title}\"."))
            }
            other => bail!("the box does not know how to {other}"),
        }
    }

    /// Take in what arrived since the last pass and what time has brought.
    /// Returns when the earliest waiting run wants waking.
    fn workflows_pass(&self, store: &Store, pass: &mut Pass) -> Result<Option<u64>> {
        let Some(mut seq) = store.meta("workflow_seq")?.and_then(|s| s.parse::<u64>().ok()) else {
            return Ok(None);
        };
        let workflows: Vec<WorkflowInfo> = store.workflows()?.into_iter().filter(|w| w.enabled).collect();
        let def_of = |id: &str| workflows.iter().find(|w| w.id == id).map(|w| &w.def);

        // New items: first to the runs that wait for one, then to first states.
        loop {
            let (changes, upto) = store.changes_since(seq)?;
            for change in changes.iter().filter(|c| c.op == "create" && c.by.starts_with("source:")) {
                let Some((kind, title, at, _, payload)) = store.item(&change.id)? else {
                    continue;
                };
                let context = context_of(&kind, &title, &payload);

                for (mut run, started_by) in store.runs_active()? {
                    let Some(def) = def_of(&run.workflow_id) else { continue };
                    let Some(state) = def.state(&run.state) else { continue };
                    if state.waits.as_ref().is_some_and(|input| passes(input, &context)) {
                        step(&mut run, &format!("Arrived: {title}"));
                        let first: Context = serde_json::from_str(&started_by).unwrap_or_default();
                        self.advance(store, def, &mut run, &first, state.then.clone(), pass);
                        store.run_save(&run, &started_by)?;
                        pass.changed = true;
                    }
                }
                for workflow in &workflows {
                    let Some(state) = workflow.def.state(&workflow.def.start) else { continue };
                    let Some(input) = &state.waits else { continue };
                    let fresh = if input.within_secs > 0 { input.within_secs } else { FRESH_SECS };
                    if !passes(input, &context) || (at > 0 && at + fresh < now()) {
                        continue;
                    }
                    let mut run = WfRun {
                        id: new_id("run"),
                        workflow_id: workflow.id.clone(),
                        started_by: title.clone(),
                        started_at: now(),
                        ..Default::default()
                    };
                    step(&mut run, &format!("Started by: {title}"));
                    self.advance(store, &workflow.def, &mut run, &context, state.then.clone(), pass);
                    store.run_save(&run, &serde_json::to_string(&context)?)?;
                    store.runs_trim(&workflow.id);
                    pass.changed = true;
                }
            }
            let done = changes.is_empty();
            seq = upto;
            store.set_meta("workflow_seq", &seq.to_string())?;
            if done {
                break;
            }
        }

        // Time: a wait that is over, or an item that did not come in time.
        let mut earliest = None;
        for (mut run, started_by) in store.runs_active()? {
            let Some(def) = def_of(&run.workflow_id) else { continue };
            if run.wake_at > 0 && run.wake_at <= now() {
                let state = def.state(&run.state);
                let timed = state.and_then(|s| s.waits.as_ref()).is_some_and(|i| i.on == "time");
                let next = state.map(|s| if timed { s.then.clone() } else { s.otherwise.clone() }).unwrap_or_default();
                if !timed {
                    step(&mut run, "Nothing came in time.");
                }
                let first: Context = serde_json::from_str(&started_by).unwrap_or_default();
                self.advance(store, def, &mut run, &first, next, pass);
                store.run_save(&run, &started_by)?;
                pass.changed = true;
            }
            if run.ended_at == 0 && run.wake_at > 0 {
                earliest = Some(earliest.map_or(run.wake_at, |e: u64| e.min(run.wake_at)));
            }
        }
        Ok(earliest)
    }
}

fn context_of(kind: &str, title: &str, payload: &str) -> Context {
    let mut context: Context = serde_json::from_str(payload).unwrap_or_default();
    context.insert("title".into(), title.into());
    context.insert("kind".into(), kind.into());
    context.entry("text").or_insert(Value::String(String::new()));
    context
}

fn step(run: &mut WfRun, text: &str) {
    run.steps.push(WfStep {
        at: now(),
        state: run.state.clone(),
        text: text.to_string(),
    });
    if run.steps.len() > 60 {
        run.steps.remove(1);
    }
}

fn end(run: &mut WfRun, outcome: &str, text: &str) {
    step(run, text);
    run.state = String::new();
    run.wake_at = 0;
    run.ended_at = now();
    run.outcome = outcome.to_string();
}

fn span(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s} seconds"),
        s if s < 7200 => format!("{} minutes", s / 60),
        s if s < 172_800 => format!("{} hours", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

/// Run everyone's workflows for as long as the box is up: whenever
/// something is written, and when a waiting run's time comes.
pub fn spawn(hub: Arc<Hub>) {
    tokio::spawn(async move {
        let mut feed = hub.feed.subscribe();
        loop {
            feed.borrow_and_update();
            let mut wake = now() + 30;
            for (person_id, store) in hub.open_people() {
                let mut pass = Pass::default();
                match hub.workflows_pass(&store, &mut pass) {
                    Ok(Some(at)) => wake = wake.min(at),
                    Ok(None) => {}
                    Err(e) => eprintln!("sprited: a pass over workflows failed: {e:#}"),
                }
                if pass.changed {
                    hub.bump();
                }
                for notice in pass.notices {
                    crate::push::news(&hub, &person_id, notice).await;
                }
            }
            let waiting: Vec<(String, u64)> = std::mem::take(&mut *hub.news.lock().unwrap());
            for (person_id, notice) in waiting {
                crate::push::news(&hub, &person_id, notice).await;
            }
            let pause = Duration::from_secs(wake.saturating_sub(now()).clamp(1, 30));
            tokio::select! {
                _ = feed.changed() => {}
                _ = tokio::time::sleep(pause) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(json: Value) -> Context {
        json.as_object().unwrap().clone()
    }

    #[test]
    fn checks_and_text() {
        let item = context(serde_json::json!({ "kind": "location", "title": "Arrived at Gym", "arrived": "Gym", "speed_kmh": 4.5 }));
        let check = |field: &str, op: &str, value: &str| {
            holds(
                &WfCheck {
                    field: field.into(),
                    op: op.into(),
                    value: value.into(),
                },
                &item,
            )
        };
        assert!(check("arrived", "is", "gym "));
        assert!(!check("arrived", "is", "Home"));
        assert!(check("left", "is_not", "Gym"));
        assert!(check("title", "contains", "gym"));
        assert!(check("arrived", "has", ""));
        assert!(!check("left", "has", ""));
        assert!(check("speed_kmh", "below", "5"));
        assert!(!check("speed_kmh", "above", "5"));
        assert!(!check("arrived", "above", "5"));
        assert_eq!(fill("At {arrived}: {title} {nothing}{", &item), "At Gym: Arrived at Gym {");
    }
}
