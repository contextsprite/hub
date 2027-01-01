//! Workflows: statecharts a person's assistant writes over what their
//! sources bring in, run here on the box.
//!
//! What a workflow is, is in `sprite-flow`. This is what runs one: a run
//! is started by an item, a time or a schedule, sits in one state, and
//! leaves it on an item, the person's answer, a timer, a check on what it
//! remembers, or by going stale. Runs are kept in the person's database
//! with absolute times, so they carry on across a restart once the data
//! is unlocked again; while it is locked nothing runs. A run keeps the
//! version of the workflow it started under.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::{FixedOffset, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sprite_flow::cond::{Fields, fill, render, show, time_fields};
use sprite_flow::time::{Moment, add, day_moment, iso, parse_moment, seconds};
use sprite_flow::{ASK_WITHIN, Action, Catalog, Event, Workflow, words};
use sprite_proto::{WfLine, WfRun, WfStep, WorkflowChange, WorkflowInfo, new_id};

use crate::hub::Hub;
use crate::now;
use crate::store::{Made, Store};

/// An item dated longer ago than this starts nothing: mail from last
/// week, or a position the phone held back while out of reach.
const FRESH_SECS: u64 = 3600;
/// A run that passes through this many states without waiting has a loop in it.
const MAX_STEPS: usize = 40;
const MAX_WORKFLOWS: usize = 100;

/// A run that calls this many tools without waiting for anything has a loop in it.
const MAX_CALLS: u32 = 20;
/// A tool that has not answered after this long never will: the box
/// stops a connector at two minutes, or was restarted meanwhile.
const CALL_SECS: u64 = 300;
/// An item a run would start with is read later when the model could not
/// be asked: this long after, and three times as long each time after it.
const READ_AGAIN_SECS: u64 = 300;
const READ_AGAIN: u32 = 5;
/// How long a run waits for the person's yes to something it asked a
/// plugin to do. After that the request is taken back.
const YES_SECS: u64 = 3 * DAY;
/// The most items kept for a run while it waits for an answer.
const MISSED: usize = 50;

struct ToolCall<'a> {
    tool: &'a str,
    args: Option<&'a Fields>,
    save: &'a str,
    rest: &'a [Action],
    then: Then,
}

struct ModelAsk<'a> {
    question: &'a str,
    given: &'a str,
    shape: Value,
    rest: &'a [Action],
    then: Then,
    item: Fields,
}

struct IncomingItem<'a> {
    id: &'a str,
    kind: &'a str,
    title: &'a str,
    fields: &'a Fields,
}

/// What the engine keeps for a run beside what the person sees of it.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Data {
    /// When the run entered its state.
    entered: u64,
    timers: Vec<Timer>,
    stale_at: u64,
    ask_until: u64,
    /// Whether each time event of the state held when last looked at.
    truth: HashMap<String, bool>,
    /// The item that started the run: it cannot also move it.
    item_id: String,
    /// The tool of a plugin the run is waiting on. Nothing else moves
    /// the run until it answers.
    calling: Option<Calling>,
    /// When a state that polls asks its tool next.
    poll_at: u64,
    /// Tools called since the run last waited for anything.
    calls: u32,
    /// What came in while the run waited for an answer, by id: it is
    /// looked at after.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missed: Vec<String>,
}

/// A tool being asked, and how the run carries on with its answer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Calling {
    tool: String,
    /// What the tool is given, as JSON.
    input: String,
    /// The name its answer is kept under; empty to keep nothing.
    save: String,
    /// The actions that come after it in the same list.
    rest: Vec<Action>,
    then: Then,
    /// When the box began asking; 0 until it has.
    started: u64,
    /// For a question to the model about the item that starts a run:
    /// the item, to read the rest of what the run remembers from.
    #[serde(default, skip_serializing_if = "Fields::is_empty")]
    item: Fields,
    /// How often it was asked before, and when it may be asked again.
    #[serde(default)]
    tries: u32,
    #[serde(default)]
    not_before: u64,
    /// The request the person has to say yes to first; empty: none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    approval: String,
}

/// The name a question to the model goes under where a tool's would.
const MODEL: &str = "model:ask";

/// Where a run was when it stopped to call a tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum Then {
    /// In the entry actions of its state.
    #[default]
    Entry,
    /// In the actions of an exit, on the way to this state or staying.
    Go(Option<String>),
    /// In a state that polls: this was the poll.
    Poll,
    /// Before the first state: the model reads the item that starts the
    /// run and, if `judged`, says whether it is one to start for.
    Start { judged: bool },
    /// In a state that has the model decide where to go.
    Think,
    /// An item came in for an event the model judges: if it fits, these
    /// are kept and the run goes on to the target, or stays.
    Judge { target: Option<String>, keep: Fields, title: String },
}

/// A tool to ask for a run, once the pass that found it is over.
pub(crate) struct Call {
    run: String,
    tool: String,
    input: String,
    /// When it was asked: an answer counts only for the call it is to.
    started: u64,
}

/// A plugin's tool by the name a workflow calls it: `plugin.tool`.
pub(crate) fn tool_of(hub: &Hub, name: &str) -> Option<(sprite_proto::ConnectorInfo, sprite_proto::ActionInfo)> {
    hub.connectors.list().into_iter().find_map(|p| {
        let action = p.actions.iter().find(|a| name == format!("{}.{}", p.id, a.name))?.clone();
        Some((p, action))
    })
}

/// Keep a tool's answer as variables `name.field`: an object's fields by
/// name, a list's by number, down to the values.
fn keep(vars: &mut Fields, name: &str, value: &Value) {
    match value {
        Value::Object(map) if !map.is_empty() => map.iter().for_each(|(k, v)| keep(vars, &format!("{name}.{k}"), v)),
        Value::Array(list) if !list.is_empty() => list.iter().take(20).enumerate().for_each(|(i, v)| keep(vars, &format!("{name}.{i}"), v)),
        other => {
            if vars.len() < 1500 {
                vars.insert(name.to_string(), other.clone());
            }
        }
    }
}

/// An `after` of the run's state.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Timer {
    index: usize,
    /// When it fires next; 0 while that is not known or it is done.
    at: u64,
    first: u64,
    fired: u32,
    done: bool,
}

/// What the box has, for checking a workflow against it.
struct BoxCatalog<'a>(&'a Hub, &'a Store);

impl Catalog for BoxCatalog<'_> {
    fn fields(&self, kind: &str) -> Option<Vec<String>> {
        // Any field may be named: sources do not declare theirs yet.
        // What the person keeps themselves can be an event too: a reminder
        // coming due, a chore done.
        (crate::store::OWN_EVENTS.contains(&kind) || self.0.connectors.list().iter().any(|p| p.writes.iter().any(|k| k == kind))).then(Vec::new)
    }
    fn tool(&self, name: &str) -> Option<bool> {
        // A tool that needs the person's approval changes things; one that
        // never does only reads.
        // One where it depends is judged when it is called: a small thing
        // happens, another waits for the person in the app.
        tool_of(self.0, name).map(|(_, action)| action.approval == "always")
    }
    fn own(&self, kind: &str) -> bool {
        crate::store::OWN_TYPES.contains(&kind)
    }
    fn records(&self, kind: &str) -> bool {
        let kept = |info: WorkflowInfo| parse(&info.def).is_ok_and(|w| w.records().iter().any(|k| k == kind));
        self.1.workflows().unwrap_or_default().into_iter().any(kept) || self.1.table(kind).ok().flatten().is_some()
    }
}

/// The person's zone: what "every day at 09:00" means.
pub(crate) fn zone(store: &Store) -> FixedOffset {
    let minutes = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i32>().ok());
    minutes
        .and_then(|m| FixedOffset::east_opt(m * 60))
        .unwrap_or_else(|| *chrono::Local::now().offset())
}

pub(crate) fn moment(secs: u64, zone: &FixedOffset) -> Moment {
    zone.timestamp_opt(secs as i64, 0).single().unwrap_or_default()
}

/// A page's sections in plain lines, for where they cannot be drawn.
fn plain(sections: &[sprite_proto::CardSection]) -> String {
    let mut out = String::new();
    for s in sections {
        out.push_str(&format!("{}\n", s.title));
        for r in &s.rows {
            let parts: Vec<&str> = [r.lead.as_str(), r.title.as_str(), r.figure.as_str()]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect();
            out.push_str(&format!("- {}\n", parts.join(" ")));
        }
        if s.rows.is_empty() {
            out.push_str(&format!("{}\n", s.empty));
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// An item as conditions see it: `title`, `text`, `kind`, `at` and its fields.
/// Whether something of the person's own is still to do.
fn open(fields: &Fields) -> bool {
    fields.get("status").map(show).as_deref() != Some("done")
}

fn item_fields(kind: &str, title: &str, at: u64, payload: &str, zone: &FixedOffset) -> Fields {
    let mut fields: Fields = serde_json::from_str(payload).unwrap_or_default();
    fields.insert("title".into(), title.into());
    fields.insert("kind".into(), kind.into());
    fields.entry("text").or_insert(Value::String(String::new()));
    if at > 0 {
        fields.entry("at").or_insert(iso(&moment(at, zone)).into());
    }
    fields
}

/// A tool's argument with the run's variables in it, however deep.
fn filled(v: &Value, vars: &Fields) -> Value {
    match v {
        Value::String(s) => Value::String(fill(s, vars, "")),
        Value::Array(list) => list.iter().map(|v| filled(v, vars)).collect(),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), filled(v, vars))).collect()),
        other => other.clone(),
    }
}

/// Have the variables under `from` stand under `to` as well, in place of
/// what stood there.
fn one_of(vars: &mut Fields, from: &str, to: &str) {
    vars.retain(|k, _| !k.starts_with(to));
    let found: Vec<_> = vars
        .iter()
        .filter_map(|(k, v)| Some((format!("{to}{}", k.strip_prefix(from)?), v.clone())))
        .collect();
    vars.extend(found);
}

/// What a list the workflow read offers to pick from.
fn picks(vars: &Fields, list: &str) -> Vec<sprite_proto::Pick> {
    let count = vars.get(&format!("{list}.count")).and_then(Value::as_u64).unwrap_or(0);
    (0..count)
        .map(|n| sprite_proto::Pick {
            id: n.to_string(),
            name: vars.get(&format!("{list}.{n}.title")).map(show).unwrap_or_default(),
        })
        .collect()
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
    run.question.clear();
    run.choices.clear();
}

fn parse(def: &Value) -> Result<Workflow> {
    serde_json::from_value(def.clone()).map_err(|e| anyhow!("could not read the workflow: {e}"))
}

/// The shape of the model's answer about an item: `fits` when it judges
/// the item, and each thing it is to read out, which may be null.
fn fits_shape(reads: &[(&String, &sprite_flow::Capture)]) -> Value {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "fits".into(),
        json!({ "type": "boolean", "description": "Whether the item fits what was asked; true if nothing was asked." }),
    );
    for (name, c) in reads {
        let what = match c.type_.as_deref().unwrap_or("text") {
            "number" => json!({ "type": "number" }),
            "date" => json!({ "type": "string", "description": "A day as YYYY-MM-DD, or a moment as YYYY-MM-DDTHH:MM." }),
            "choice" => json!({ "type": "string", "enum": c.choices }),
            _ => json!({ "type": "string" }),
        };
        properties.insert((*name).clone(), json!({ "anyOf": [what, { "type": "null" }] }));
    }
    let required: Vec<&String> = properties.keys().collect();
    json!({ "type": "object", "required": required, "properties": properties, "additionalProperties": false })
}

/// One pass over a person's workflows, or one answer of theirs.
struct Engine<'a> {
    store: &'a Store,
    zone: FixedOffset,
    now: u64,
    /// Notices to announce on the person's phones.
    notices: Vec<u64>,
    changed: bool,
    /// When the clock next starts something; 0 if nothing is set to.
    wake: u64,
    defs: HashMap<(String, u32), Option<Arc<Workflow>>>,
    /// Tools to ask once this pass is over.
    calls: Vec<Call>,
    /// Whether the person gave the box a model to ask.
    model: bool,
    /// The report sections that the person's connected sources bring.
    brought: Vec<(String, sprite_proto::ReportSection)>,
}

impl<'a> Engine<'a> {
    fn new(store: &'a Store) -> Self {
        Engine {
            wake: 0,
            store,
            zone: zone(store),
            now: now(),
            notices: Vec::new(),
            changed: false,
            defs: HashMap::new(),
            calls: Vec::new(),
            model: crate::model::has(store),
            brought: Vec::new(),
        }
    }

    /// With the sections of the sources this person has connected and on.
    fn with_sources(mut self, hub: &Hub) -> Self {
        let sources = self.store.sources().unwrap_or_default();
        for plugin in hub.connectors.list() {
            if plugin.sections.is_empty() {
                continue;
            }
            if let Some(source) = sources.iter().find(|s| s.connector == plugin.id && !s.paused) {
                self.brought.extend(plugin.sections.iter().map(|s| (source.name.clone(), s.clone())));
            }
        }
        self
    }

    fn moment(&self) -> Moment {
        moment(self.now, &self.zone)
    }

    /// Note a time the clock starts something, to be awake for it.
    fn soon(&mut self, at: u64) {
        if at > self.now && (self.wake == 0 || at < self.wake) {
            self.wake = at;
        }
    }

    /// The workflow a run follows: the version it started under.
    fn def(&mut self, id: &str, version: u32) -> Option<Arc<Workflow>> {
        let store = self.store;
        self.defs
            .entry((id.to_string(), version))
            .or_insert_with(|| {
                let text = store.workflow_version(id, version).ok().flatten()?;
                serde_json::from_str::<Workflow>(&text).ok().map(Arc::new)
            })
            .clone()
    }

    /// What a run remembers, with the clock, for a condition to look at.
    fn seen(&self, run: &WfRun) -> Fields {
        let mut fields = time_fields(&self.moment());
        fields.extend(run.vars.clone());
        fields
    }

    fn save(&mut self, run: &WfRun, data: &Data) -> Result<()> {
        self.changed = true;
        // A run that has ended can no longer be answered.
        if run.ended_at > 0 {
            self.store.notices_done_for(&run.id, true, &[])?;
        }
        self.store.run_save(run, &serde_json::to_string(data)?)
    }

    /// When the run next wants looking at, for the person to see.
    fn wake(&self, run: &mut WfRun, data: &Data) {
        let times = data
            .timers
            .iter()
            .filter(|t| !t.done)
            .map(|t| t.at)
            .chain([data.stale_at, data.ask_until, data.poll_at]);
        run.wake_at = times.filter(|t| *t > 0).min().unwrap_or(0);
    }

    /// Work out when the state's timers fire. Called on entering, and
    /// again when what the run remembers changes: "10 minutes before
    /// {leave}" moves with it.
    fn arm(&self, w: &Workflow, run: &WfRun, data: &mut Data, fresh: bool) {
        let Some(state) = w.states.get(&run.state) else { return };
        let entered = moment(data.entered, &self.zone);
        if fresh {
            data.timers = (0..state.after.len()).map(|index| Timer { index, ..Default::default() }).collect();
            data.stale_at = state
                .stale
                .as_ref()
                .and_then(|s| add(entered, &s.after, 1).ok())
                .map_or(0, |t| t.timestamp() as u64);
            data.truth.clear();
            let clock = time_fields(&self.moment());
            for t in &state.on {
                if let Some(Event { time: Some(cond), .. }) = w.events.get(&t.event) {
                    data.truth.insert(t.event.clone(), cond.holds(&clock, &run.vars, &self.moment()));
                }
            }
        }
        for timer in data.timers.iter_mut().filter(|t| t.fired == 0 && !t.done) {
            // Only a timer that hangs on a variable moves after the state was entered.
            if !fresh && !matches!(state.after[timer.index].delay, sprite_flow::Delay::Before { .. }) {
                continue;
            }
            let at = state.after[timer.index].delay.at(&entered, &run.vars);
            timer.at = at.map_or(0, |t| t.timestamp().max(1) as u64);
        }
    }

    /// Stop the run to ask a tool of a plugin. The answer comes back
    /// through [`Engine::called`], which carries on from `then`.
    fn call(&mut self, run: &mut WfRun, data: &mut Data, call: ToolCall<'_>) {
        let input: Fields = call
            .args
            .map(|a| a.iter().map(|(k, v)| (k.clone(), filled(v, &run.vars))).collect())
            .unwrap_or_default();
        data.calling = Some(Calling {
            tool: call.tool.to_string(),
            input: Value::Object(input).to_string(),
            save: call.save.to_string(),
            rest: call.rest.to_vec(),
            then: call.then,
            ..Calling::default()
        });
        run.wake_at = 0;
    }

    /// A tool answered, or could not: keep what it said and carry on
    /// from where the run stopped for it.
    fn called(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data, result: std::result::Result<String, String>) {
        let Some(c) = data.calling.take() else { return };
        if c.tool == MODEL {
            return self.thought(w, run, data, c, result);
        }
        let name = c.tool.replace(['.', '_'], " ");
        if !c.save.is_empty() {
            let old = format!("{}.", c.save);
            run.vars.retain(|k, _| *k != c.save && !k.starts_with(&old));
        }
        match result {
            Ok(text) => {
                if !c.save.is_empty() {
                    let value = serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text));
                    keep(&mut run.vars, &c.save, &value);
                }
                step(run, &format!("Used {name}."));
            }
            Err(e) => {
                if !c.save.is_empty() {
                    run.vars.insert(format!("{}.error", c.save), Value::String(e.clone()));
                }
                step(run, &format!("Could not use {name}: {e}"));
            }
        }
        data.calls += 1;
        if data.calls > MAX_CALLS {
            end(run, "failed", "It kept calling tools without waiting for anything.");
            return;
        }
        if !self.act(w, run, data, &c.rest, c.then.clone()) {
            return;
        }
        match c.then {
            Then::Entry => {
                if let Some(next) = self.entered(w, run, data) {
                    self.enter(w, run, data, &next);
                }
            }
            Then::Go(Some(target)) => self.enter(w, run, data, &target),
            Then::Go(None) => self.settle(w, run, data),
            Then::Poll => {
                let every = w.states.get(&run.state).and_then(|s| s.poll.as_ref()).and_then(|p| p.every.as_deref());
                // No oftener than every five minutes. Tests do not wait that long.
                #[cfg(feature = "test-hooks")]
                let fast = std::env::var("SPRITE_TEST_FAST_POLLS").is_ok_and(|v| v == "1");
                #[cfg(not(feature = "test-hooks"))]
                let fast = false;
                let gap = seconds(every.unwrap_or("15m")).unwrap_or(900).max(300);
                data.poll_at = self.now + if fast { 1 } else { gap };
                self.settle(w, run, data);
            }
            // Questions to the model carry on in `thought`.
            Then::Start { .. } | Then::Think | Then::Judge { .. } => {}
        }
    }

    /// Stop the run to ask the model. `given` is what it is shown, word
    /// for word; `shape` is the answer wanted. The answer comes back
    /// through [`Engine::thought`].
    fn ask_model(&self, run: &mut WfRun, data: &mut Data, ask: ModelAsk<'_>) {
        let system = format!(
            "You answer one question for an automation a person set up on their own home box. Answer only from what you are given; where it does not say, answer null. Now is {}.",
            iso(&self.moment())
        );
        let step = match ask.then {
            Then::Start { .. } => "start",
            Then::Think => "think",
            Then::Judge { .. } => "judge",
            _ => "",
        };
        let input = json!({ "by": format!("workflow:{}", run.workflow_id), "step": step, "run": run.id, "system": format!("{system} {}", crate::IN_ENGLISH), "prompt": format!("{}\n\n{}", ask.question, ask.given), "schema": ask.shape });
        data.calling = Some(Calling {
            tool: MODEL.to_string(),
            input: input.to_string(),
            save: String::new(),
            rest: ask.rest.to_vec(),
            then: ask.then,
            item: ask.item,
            ..Calling::default()
        });
        run.wake_at = 0;
    }

    /// The model answered, or could not.
    fn thought(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data, c: Calling, result: std::result::Result<String, String>) {
        let answer = result.and_then(|text| serde_json::from_str::<Value>(&text).map_err(|_| "its answer could not be read".to_string()));
        match c.then {
            Then::Start { judged } => {
                let answer = match answer {
                    Ok(answer) => answer,
                    // What came in is not lost to a service that is down.
                    Err(e) if c.tries < READ_AGAIN && !crate::model::settled(&e) => {
                        let at = self.now + READ_AGAIN_SECS * 3u64.pow(c.tries);
                        step(run, &format!("Could not ask the model: {e}. It is asked again later."));
                        data.calling = Some(Calling {
                            then: Then::Start { judged },
                            started: 0,
                            tries: c.tries + 1,
                            not_before: at,
                            ..c
                        });
                        run.wake_at = at;
                        return;
                    }
                    Err(e) => return end(run, "failed", &format!("Could not ask the model: {e}")),
                };
                if judged && answer["fits"] != true {
                    return end(run, "skipped", "The model read it: not one for this workflow.");
                }
                let read: Fields = answer.as_object().cloned().unwrap_or_default();
                let title = run.started_by.clone();
                let Some(vars) = self.capture(w, &title, &c.item, Some(&read)) else {
                    return end(run, "skipped", "The model read it: it is not what this workflow requires.");
                };
                run.vars = vars;
                step(run, "The model read it.");
                self.enter(w, run, data, &w.initial);
            }
            Then::Think => {
                let Some(think) = w.states.get(&run.state).and_then(|s| s.think.as_ref()) else {
                    return end(run, "failed", "Its state is not in the workflow any more.");
                };
                let target = match &answer {
                    Ok(a) => {
                        let said = a["answer"].as_str().unwrap_or("");
                        let reason = a["reason"].as_str().unwrap_or("");
                        if let Some(name) = &think.save {
                            run.vars.insert(name.clone(), reason.into());
                        }
                        let sure = a["confidence"].as_f64().unwrap_or(0.0) >= think.confidence.unwrap_or(0.8);
                        match think.choices.get(said).filter(|_| sure) {
                            Some(target) => {
                                step(run, &format!("The model said {said}: {reason}"));
                                target.clone()
                            }
                            None => {
                                step(run, &format!("The model was not sure enough: {reason}"));
                                think.unclear.clone()
                            }
                        }
                    }
                    Err(e) => {
                        step(run, &format!("Could not ask the model: {e}"));
                        think.unclear.clone()
                    }
                };
                self.enter(w, run, data, &target);
            }
            Then::Judge { target, keep, title } => {
                if !matches!(&answer, Ok(a) if a["fits"] == true) {
                    if let Err(e) = &answer {
                        step(run, &format!("Could not ask the model about “{title}”: {e}"));
                    }
                    return self.wake(run, data);
                }
                run.vars.extend(keep);
                self.go(w, run, data, &format!("Came in: {title}"), &c.rest, target.as_deref());
            }
            _ => {}
        }
    }

    /// An item as the model is shown it.
    /// The item with its text cut to so many characters, when the
    /// workflow asks for no more than its beginning.
    fn cut(item: &Fields, most: Option<u32>) -> Fields {
        let mut item = item.clone();
        if let (Some(most), Some(Value::String(text))) = (most, item.get_mut("text"))
            && text.chars().count() > most as usize
        {
            *text = text.chars().take(most as usize).collect::<String>() + "…";
        }
        item
    }

    fn shown(kind: &str, item: &Fields) -> String {
        format!("The item ({kind}):\n{}", serde_json::to_string_pretty(item).unwrap_or_default())
    }

    /// Read a connection's items into what the run remembers: how many
    /// as `name.count`, and each one's fields as `name.0.title` and so on,
    /// with `time` and `day` for when it is dated.
    fn read_items(&mut self, run: &mut WfRun, name: &str, c: &sprite_flow::Connection) -> Result<usize> {
        let kind = c.items.clone().unwrap_or_default();
        let now = self.moment();
        let edge = |text: &Option<String>| -> Result<u64> {
            let Some(text) = text else { return Ok(0) };
            let at = day_moment(&fill(text, &run.vars, ""), &now).ok_or_else(|| anyhow!("“{text}” is not a time it knows"))?;
            Ok(at.timestamp().max(1) as u64)
        };
        let (from, mut until) = (edge(&c.from)?, edge(&c.until)?);
        // From a time on, they come in the order they happened; with no
        // start given, the newest come first.
        if from > 0 && until == 0 {
            until = 4_102_444_800;
        }
        let limit = c.limit.unwrap_or(20).clamp(1, 50) as usize;
        let old = format!("{name}.");
        run.vars.retain(|k, _| !k.starts_with(&old));
        let mut found = 0;
        // What the person keeps themselves is dated by its `due_at`. With
        // only an end given, the ones with no date are read too: a
        // reminder for no day in particular is for every day.
        let own = crate::store::OWN_TYPES.contains(&kind.as_str());
        let mut list: Vec<(String, String, u64, String)> = Vec::new();
        if own {
            for (id, title, text, fields) in self.store.notes_of(&kind)? {
                let mut payload: Fields = serde_json::from_str(&fields).unwrap_or_default();
                // Its id, as an event on it gives: a workflow about one reminder reads that one.
                payload.insert("id".into(), id.into());
                let due = payload.get("due_at").map(show).unwrap_or_default();
                let at = day_moment(&due, &now)
                    .or_else(|| parse_moment(&due, &now))
                    .map_or(0, |m| m.timestamp().max(1) as u64);
                payload.insert("text".into(), text.into());
                // One never marked is open, so "status is not done" holds for it.
                payload.entry("status").or_insert("open".into());
                let inside = if at == 0 {
                    c.from.is_none()
                } else {
                    at >= from && (until == 0 || at < until)
                };
                if inside {
                    list.push((kind.clone(), title, at, serde_json::to_string(&payload)?));
                }
            }
            // Soonest first, then the ones with no date.
            list.sort_by_key(|(_, _, at, _)| if *at == 0 { u64::MAX } else { *at });
        } else {
            // Look at more than asked for: `where` drops some.
            for hit in self.store.items_search("", std::slice::from_ref(&kind), from, until, 200)? {
                if let Some((kind, title, at, _, payload)) = self.store.item(&hit.id)? {
                    list.push((kind, title, at, payload));
                }
            }
        }
        if let Some(near) = c.near.as_ref().and_then(|t| parse_moment(&fill(t, &run.vars, ""), &now)) {
            let near = near.timestamp().max(0) as u64;
            list.sort_by_key(|(_, _, at, _)| at.abs_diff(near));
        }
        for (kind, title, at, payload) in list {
            if found >= limit {
                break;
            }
            let mut fields = item_fields(&kind, &title, at, &payload, &self.zone);
            if !c.where_.as_ref().is_none_or(|w| w.holds(&fields, &run.vars, &now)) {
                continue;
            }
            if at > 0 {
                let when = moment(at, &self.zone);
                fields.insert("time".into(), when.format("%H:%M").to_string().into());
                fields.insert("day".into(), when.format("%A %-d %B").to_string().into());
                // For lists, where the long form is too much: "Fri 11".
                fields.insert("day_short".into(), when.format("%a %-d").to_string().into());
            }
            for (field, value) in fields {
                // A long text is cut: this is for lists, not for reading mail.
                let value = match value {
                    Value::String(s) if s.chars().count() > 300 => Value::String(s.chars().take(300).collect::<String>() + "…"),
                    other => other,
                };
                keep(&mut run.vars, &format!("{name}.{found}.{field}"), &value);
            }
            found += 1;
        }
        run.vars.insert(format!("{name}.count"), found.into());
        Ok(found)
    }

    /// Keep one record, as its action says.
    fn record(&mut self, w: &Workflow, run: &WfRun, a: &Action, kind: &str) -> Result<String> {
        let key = fill(a.key.as_deref().unwrap_or(""), &run.vars, "");
        if key.trim().is_empty() {
            bail!("there is nothing to know the record by");
        }
        let mut fields = Fields::new();
        for (name, value) in a.fields.iter().flatten() {
            // A field that is one variable keeps what it is: a number stays a number.
            let whole = value
                .as_str()
                .and_then(|s| s.strip_prefix('{')?.strip_suffix('}'))
                .filter(|n| !n.contains(['{', '}']));
            let value = match (whole, value) {
                (Some(name), _) => run.vars.get(name).cloned().unwrap_or(Value::Null),
                (None, Value::String(s)) => Value::String(fill(s, &run.vars, "")),
                (None, other) => other.clone(),
            };
            if !value.is_null() && value.as_str() != Some("") {
                fields.insert(name.clone(), value);
            }
        }
        let at = a.at.as_deref().map(|t| fill(t, &run.vars, "")).filter(|t| !t.is_empty());
        let at = at
            .and_then(|t| day_moment(&t, &self.moment()).or_else(|| parse_moment(&t, &self.moment())))
            .map(|m| m.timestamp().max(1) as u64);
        let title = fill(a.title.as_deref().unwrap_or(""), &run.vars, "");
        // A workflow a record starts may add to records, not make
        // more: making one would start it again.
        let only_add = w.start.on.iter().filter_map(|n| w.events.get(n)).any(|e| e.item.as_deref() == Some(kind));
        let new = self.store.record_put(kind, key.trim(), at, title.trim(), &fields, only_add)?;
        self.changed = true;
        let kind = kind.replace('_', " ");
        let title = if title.is_empty() { key.trim() } else { title.trim() };
        Ok(if new {
            format!("Kept a {kind} record: {title}")
        } else {
            format!("Added to the {kind} record: {title}")
        })
    }

    /// Do a list of actions for a run. False if the run stopped part of
    /// the way to call a tool: it carries on from `then` when that answers.
    fn act(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data, actions: &[Action], then: Then) -> bool {
        for (i, a) in actions.iter().enumerate() {
            if let Some(tool) = &a.call {
                self.call(
                    run,
                    data,
                    ToolCall {
                        tool,
                        args: a.args.as_ref(),
                        save: a.save.as_deref().unwrap_or(""),
                        rest: &actions[i + 1..],
                        then,
                    },
                );
                return false;
            }
            if let Some(names) = &a.read {
                for (k, name) in names.iter().enumerate() {
                    let Some(c) = w.connections.get(name) else { continue };
                    if let Some(tool) = &c.tool {
                        // A tool takes a moment: stop here, and read the others after it.
                        let mut rest: Vec<Action> = Vec::new();
                        if k + 1 < names.len() {
                            rest.push(Action {
                                read: Some(names[k + 1..].to_vec()),
                                ..Default::default()
                            });
                        }
                        rest.extend_from_slice(&actions[i + 1..]);
                        self.call(
                            run,
                            data,
                            ToolCall {
                                tool,
                                args: c.args.as_ref(),
                                save: name,
                                rest: &rest,
                                then,
                            },
                        );
                        return false;
                    }
                    match self.read_items(run, name, c) {
                        Ok(n) => step(run, &format!("Read {}: {n} found.", name.replace('_', " "))),
                        Err(e) => step(run, &format!("Could not read {}: {e}", name.replace('_', " "))),
                    }
                }
                continue;
            }
            let laid = a.template.as_ref().and_then(|t| w.templates.get(t)).map(|t| render(t, &run.vars));
            let by = format!("workflow:{}", run.workflow_id);
            let result: Result<String> = (|| {
                if let Some(tell) = &a.tell {
                    let title = fill(tell, &run.vars, "?");
                    let text = laid.clone().or(a.text.as_deref().map(|t| fill(t, &run.vars, "?"))).unwrap_or_default();
                    let map = a.map.as_ref().map(|spec| self.map(run, spec));
                    let picture = a.picture.as_deref().map(|p| fill(p, &run.vars, "")).unwrap_or_default();
                    let picks = a.pick.as_ref().map(|list| picks(&run.vars, list)).unwrap_or_default();
                    self.notices
                        .push(self.store.notice_ask(&title, &text, &by, &run.id, &a.choices, map.as_ref(), &picture, &picks)?);
                    run.choices = a.choices.clone();
                    return Ok(format!("Told you: {title}"));
                }
                if let Some(name) = &a.show {
                    let mut card = self.card(run, a, name, laid.clone());
                    if let Some(names) = &a.sections {
                        card.sections = self.sections(w, run, names, a.with_sources);
                        if card.text.is_empty() {
                            card.text = plain(&card.sections);
                        }
                    }
                    self.store.card_put(&card)?;
                    if !a.choices.is_empty() {
                        run.choices = a.choices.clone();
                    }
                    return Ok(format!("Showed “{}” on your dashboard.", card.name));
                }
                if a.hide {
                    self.store.card_remove(&run.workflow_id)?;
                    return Ok("Took its card off your dashboard.".into());
                }
                if let Some(note) = &a.note {
                    let title = fill(note, &run.vars, "?");
                    let text = laid.clone().unwrap_or_else(|| fill(a.text.as_deref().unwrap_or(""), &run.vars, "?"));
                    self.store.note_create("note", &title, &text, &[], &by)?;
                    return Ok(format!("Wrote the note “{title}”."));
                }
                if let Some(set) = &a.set {
                    for (name, value) in set {
                        let value = match (value.get("from").and_then(Value::as_str), value.get("add").and_then(Value::as_str)) {
                            (Some(from), Some(by)) => {
                                // The length may come from a variable: "-{route.minutes}m".
                                let by = fill(by, &run.vars, "");
                                let by = by.as_str();
                                let base = run.vars.get(from).and_then(|v| parse_moment(&show(v), &self.moment())).unwrap_or(self.moment());
                                let (sign, span) = by.strip_prefix('-').map_or((1, by), |s| (-1, s));
                                // In the person's own zone, wherever the moment came from.
                                let shifted = add(base, span, sign).map_err(|e| anyhow!(e))?.with_timezone(&self.zone);
                                // For texts: "Leave at {leave.time}".
                                run.vars.insert(format!("{name}.time"), shifted.format("%H:%M").to_string().into());
                                run.vars.insert(format!("{name}.day"), shifted.format("%A %-d %B").to_string().into());
                                run.vars.insert(format!("{name}.day_short"), shifted.format("%a %-d").to_string().into());
                                // The same in every language, for a mail to somebody else.
                                run.vars.insert(format!("{name}.date"), shifted.format("%Y-%m-%d").to_string().into());
                                Value::String(iso(&shifted))
                            }
                            _ => match value {
                                Value::String(s) => Value::String(fill(s, &run.vars, "")),
                                other => other.clone(),
                            },
                        };
                        run.vars.insert(name.clone(), value);
                    }
                    return Ok(format!("Set {}.", set.keys().cloned().collect::<Vec<_>>().join(", ")));
                }
                if let Some(kind) = &a.record {
                    let Some(list) = &a.each else { return self.record(w, run, a, kind) };
                    let count = run.vars.get(&format!("{list}.count")).and_then(Value::as_u64).unwrap_or(0);
                    let mut said = Vec::new();
                    for n in 0..count {
                        one_of(&mut run.vars, &format!("{list}.{n}."), "each.");
                        said.push(self.record(w, run, a, kind));
                    }
                    run.vars.retain(|k, _| !k.starts_with("each."));
                    return Ok(said.into_iter().collect::<Result<Vec<_>>>()?.join("; "));
                }
                if let Some(id) = &a.done {
                    let id = fill(id, &run.vars, "");
                    let Some((kind, title, _, _)) = self.store.own(&id)? else {
                        bail!("there is nothing of the person's own with that id")
                    };
                    if !crate::store::OWN_EVENTS.contains(&kind.as_str()) {
                        bail!("only a reminder, a chore or a task can be marked done")
                    }
                    self.store.own_set(&id, &[("status", "done".to_string())], &by)?;
                    return Ok(format!("Marked done: {title}"));
                }
                if let Some(snooze) = &a.snooze {
                    let by = seconds(snooze).map_err(|e| anyhow!(e))?;
                    for timer in data.timers.iter_mut().filter(|t| !t.done && t.at > 0) {
                        timer.at = timer.at.max(self.now) + by;
                    }
                    return Ok(format!("Put the reminders off by {}.", sprite_flow::time::span_words(snooze)));
                }
                bail!("it is not something the box knows how to do")
            })();
            match result {
                Ok(text) => step(run, &text),
                Err(e) => step(run, &format!("Could not {}: {e}", words::action_short(a).unwrap_or_else(|| "do a step".into()))),
            }
        }
        true
    }

    /// The map an action asks for, with the run's variables filled in.
    fn map(&self, run: &WfRun, spec: &sprite_flow::MapSpec) -> sprite_proto::CardMap {
        let text_of = |name: &str| run.vars.get(name).map(show).filter(|v| !v.is_empty());
        let number_of = |name: &str| text_of(name).and_then(|v| v.parse::<f64>().ok());
        let filled = |t: &Option<String>| t.as_deref().map(|t| fill(t, &run.vars, "")).unwrap_or_default();
        let mut marks = Vec::new();
        for prefix in &spec.marks {
            // One place, or a list of them.
            let places = std::iter::once(prefix.clone()).chain((0..20).map(|i| format!("{prefix}.{i}")));
            for place in places {
                let (Some(lat), Some(lon)) = (number_of(&format!("{place}.lat")), number_of(&format!("{place}.lon"))) else {
                    continue;
                };
                let label = ["label", "where", "name", "kind"]
                    .iter()
                    .find_map(|f| text_of(&format!("{place}.{f}")))
                    .unwrap_or_default();
                marks.push(sprite_proto::CardMark {
                    lat,
                    lon,
                    label,
                    kind: text_of(&format!("{place}.kind")).unwrap_or_default(),
                });
            }
        }
        sprite_proto::CardMap {
            line: filled(&spec.line),
            precision: filled(&spec.precision).parse().unwrap_or(7),
            from: filled(&spec.from),
            to: filled(&spec.to),
            marks,
        }
    }

    /// The card an action shows, with the run's variables filled in.
    fn card(&self, run: &WfRun, a: &Action, name: &str, laid: Option<String>) -> sprite_proto::Card {
        let map = a.map.as_ref().map(|spec| self.map(run, spec));
        let until = a.until.as_deref().map(|t| fill(t, &run.vars, "")).map_or(0, |t| match seconds(&t) {
            Ok(span) => self.now + span,
            Err(_) => parse_moment(&t, &self.moment()).map_or(0, |m| m.timestamp().max(1) as u64),
        });
        sprite_proto::Card {
            workflow_id: run.workflow_id.clone(),
            name: fill(name, &run.vars, "?"),
            headline: a.headline.as_deref().map(|h| fill(h, &run.vars, "?")).unwrap_or_default(),
            text: laid.or(a.text.as_deref().map(|t| fill(t, &run.vars, "?"))).unwrap_or_default(),
            urgent: a.urgent,
            at: self.now,
            until,
            run: run.id.clone(),
            choices: a.choices.clone(),
            map,
            sections: Vec::new(),
        }
    }

    /// The parts of a card that is a page: the workflow's own, in the
    /// order asked for, then what the person's sources bring.
    fn sections(&mut self, w: &Workflow, run: &mut WfRun, names: &[String], with_sources: bool) -> Vec<sprite_proto::CardSection> {
        let line = |t: &str, vars: &Fields| fill(t, vars, "").trim().to_string();
        let rows = |vars: &Fields, list: &str, lead: &str, row: &str, detail: &str, figure: &str| -> Vec<sprite_proto::CardRow> {
            let each = |i: usize| format!("{list}.{i}.");
            let count = (0..).take_while(|i| vars.keys().any(|k| k.starts_with(&each(*i)))).count();
            (0..count)
                .map(|i| {
                    let prefix = each(i);
                    let mut inner = vars.clone();
                    for (k, v) in vars.iter().filter(|(k, _)| k.starts_with(&prefix)) {
                        inner.insert(k[prefix.len()..].to_string(), v.clone());
                    }
                    sprite_proto::CardRow {
                        lead: line(lead, &inner),
                        title: line(row, &inner),
                        detail: line(detail, &inner),
                        figure: line(figure, &inner),
                    }
                })
                .filter(|r| !r.title.is_empty())
                .collect()
        };
        let mut out = Vec::new();
        for s in names.iter().filter_map(|n| w.sections.get(n)) {
            let or = |t: &Option<String>| t.clone().unwrap_or_default();
            out.push(sprite_proto::CardSection {
                title: line(&s.title, &run.vars),
                rows: rows(&run.vars, &s.from, &or(&s.lead), &s.row, &or(&s.detail), &or(&s.figure)),
                empty: line(&or(&s.empty), &run.vars),
                source: String::new(),
            });
        }
        if with_sources {
            for (i, (source, s)) in self.brought.clone().into_iter().enumerate() {
                let c = json!({ "items": s.items, "where": s.where_, "from": s.from, "until": s.until, "limit": s.limit });
                let Ok(c) = serde_json::from_value::<sprite_flow::Connection>(c) else {
                    continue;
                };
                // Read under a name no workflow can give a connection.
                let name = format!("source-{i}");
                let mut scratch = run.clone();
                if let Err(e) = self.read_items(&mut scratch, &name, &c) {
                    step(run, &format!("Could not read {} from {source}: {e}", s.title));
                    continue;
                }
                out.push(sprite_proto::CardSection {
                    title: s.title.clone(),
                    rows: rows(&scratch.vars, &name, &s.lead, &s.row, &s.detail, &s.figure),
                    empty: s.empty.clone(),
                    source,
                });
            }
        }
        out.retain(|s| !s.rows.is_empty() || !s.empty.is_empty());
        out
    }

    /// Enter `target` and every state after it, until one waits or the
    /// run ends.
    fn enter(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data, target: &str) {
        let mut next = Some(target.to_string());
        for _ in 0..MAX_STEPS {
            let Some(name) = next.take() else { return };
            let Some(state) = w.states.get(&name) else {
                end(run, "failed", "It led to a state that is not there.");
                return;
            };
            run.state = name;
            run.question.clear();
            run.choices.clear();
            *data = Data {
                entered: self.now,
                item_id: std::mem::take(&mut data.item_id),
                calls: data.calls,
                missed: std::mem::take(&mut data.missed),
                ..Default::default()
            };
            if !self.act(w, run, data, &state.entry, Then::Entry) {
                return;
            }
            next = self.entered(w, run, data);
        }
        if next.is_some() {
            end(run, "failed", "It went round in a circle without waiting for anything.");
        }
    }

    /// What follows a state's entry actions. The next state, or None
    /// when the run waits here, has ended, or stopped to call a tool.
    fn entered(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data) -> Option<String> {
        let state = w.states.get(&run.state)?;
        if state.final_ {
            end(run, "done", "Done.");
            return None;
        }
        if let Some(branch) = state
            .always
            .iter()
            .find(|b| b.if_.as_ref().is_none_or(|c| c.holds(&self.seen(run), &run.vars, &self.moment())))
        {
            if let Some(c) = &branch.if_ {
                step(run, &format!("{}.", words::cap(&c.words())));
            }
            return Some(branch.target.clone());
        }
        if let Some(think) = &state.think {
            if !self.model {
                step(run, "There is no model on this box to ask.");
                return Some(think.unclear.clone());
            }
            // Exactly what the workflow says to send, and nothing else.
            let mut given = String::new();
            for name in &think.send {
                if name == "item" {
                    if let Ok(Some((kind, title, at, _, payload))) = self.store.item(&data.item_id) {
                        given += &Self::shown(&kind, &item_fields(&kind, &title, at, &payload, &self.zone));
                        given.push('\n');
                    }
                    continue;
                }
                let under = format!("{name}.");
                for (k, v) in run.vars.iter().filter(|(k, _)| *k == name || k.starts_with(&under)) {
                    given += &format!("{k}: {}\n", show(v));
                }
            }
            let answers: Vec<&String> = think.choices.keys().collect();
            let shape = json!({
                "type": "object",
                "properties": {
                    "answer": { "type": "string", "enum": answers },
                    "confidence": { "type": "number", "description": "How sure you are, from 0 to 1." },
                    "reason": { "type": "string", "description": "One short sentence, for the person." },
                },
                "required": ["answer", "confidence", "reason"],
                "additionalProperties": false,
            });
            let question = fill(&think.question, &run.vars, "?");
            self.ask_model(
                run,
                data,
                ModelAsk {
                    question: &question,
                    given: &given,
                    shape,
                    rest: &[],
                    then: Then::Think,
                    item: Fields::new(),
                },
            );
            step(run, &format!("Asked the model: {question}"));
            return None;
        }
        if let Some(ask) = &state.ask {
            let question = fill(&ask.question, &run.vars, "?");
            let choices = vec!["yes".to_string(), "no".to_string()];
            let by = format!("workflow:{}", run.workflow_id);
            let text = ask.text.as_deref().map(|t| fill(t, &run.vars, "?")).unwrap_or_default();
            match self.store.notice_ask(&question, &text, &by, &run.id, &choices, None, "", &[]) {
                Ok(seq) => self.notices.push(seq),
                Err(e) => step(run, &format!("Could not ask you: {e}")),
            }
            let within = seconds(ask.within.as_deref().unwrap_or(ASK_WITHIN)).unwrap_or(1800);
            data.ask_until = self.now + within;
            run.question = question.clone();
            run.choices = choices;
            step(run, &format!("Asked you: {question}"));
            self.wake(run, data);
            return None;
        }
        self.arm(w, run, data, true);
        if let Some(poll) = &state.poll {
            // The first look is at once; its checks follow the answer.
            self.call(
                run,
                data,
                ToolCall {
                    tool: &poll.tool,
                    args: poll.args.as_ref(),
                    save: &poll.save,
                    rest: &[],
                    then: Then::Poll,
                },
            );
            return None;
        }
        if let Some(check) = state.checks.iter().find(|c| c.if_.holds(&self.seen(run), &run.vars, &self.moment())) {
            step(run, &format!("{}.", words::cap(&check.if_.words())));
            if !self.act(w, run, data, &check.do_, Then::Go(Some(check.target.clone()))) {
                return None;
            }
            return Some(check.target.clone());
        }
        self.wake(run, data);
        None
    }

    /// Take an exit: say why, do what is done on the way, and go where
    /// it leads, or stay.
    fn go(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data, why: &str, actions: &[Action], target: Option<&str>) {
        step(run, why);
        if !self.act(w, run, data, actions, Then::Go(target.map(str::to_string))) {
            return;
        }
        match target {
            Some(target) => self.enter(w, run, data, target),
            None => self.settle(w, run, data),
        }
    }

    /// After what the run remembers may have changed: move the timers
    /// that hang on it, and take the first check that now holds.
    fn settle(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data) {
        if run.ended_at > 0 {
            return;
        }
        self.arm(w, run, data, false);
        let hit = w
            .states
            .get(&run.state)
            .and_then(|s| s.checks.iter().find(|c| c.if_.holds(&self.seen(run), &run.vars, &self.moment())));
        if let Some(check) = hit {
            self.go(w, run, data, &format!("{}.", words::cap(&check.if_.words())), &check.do_, Some(&check.target));
        } else {
            self.wake(run, data);
        }
    }

    /// Whether an item is the event, as far as a plain check can tell.
    /// If the event also has the model judge it, that comes after; a box
    /// without a model takes no such event.
    fn is_event(&self, event: &Event, kind: &str, fields: &Fields, vars: &Fields) -> bool {
        event.item.as_deref() == Some(kind)
            && (event.judge.is_none() || self.model)
            && event.ahead.is_none()
            && event.where_.as_ref().is_none_or(|c| c.holds(fields, vars, &self.moment()))
    }

    /// Offer a new item to a run. True if the run took it.
    #[allow(clippy::too_many_arguments)]
    /// One thing the person keeps, as an item: its kind, title, fields
    /// (with its `id`, and `status` open unless marked) and when it is due.
    fn own_item(&self, id: &str) -> Result<Option<(String, String, Fields, u64)>> {
        let Some((kind, title, text, fields)) = self.store.own(id)? else {
            return Ok(None);
        };
        let mut fields: Fields = serde_json::from_str(&fields).unwrap_or_default();
        let due = fields.get("due_at").map(show).unwrap_or_default();
        let now = self.moment();
        let at = day_moment(&due, &now)
            .or_else(|| parse_moment(&due, &now))
            .map_or(0, |m| m.timestamp().max(1) as u64);
        fields.insert("id".into(), id.into());
        fields.insert("title".into(), title.clone().into());
        fields.insert("kind".into(), kind.clone().into());
        fields.insert("text".into(), text.into());
        fields.entry("status").or_insert("open".into());
        if at > 0 {
            fields.insert("at".into(), iso(&moment(at, &self.zone)).into());
        }
        Ok(Some((kind, title, fields, at)))
    }

    /// Whether this coming due has not started a run of this workflow yet.
    fn due_once(&self, workflow: &str, event: &str, id: &str, at: u64) -> Result<bool> {
        let key = format!("wf_due:{workflow}:{event}:{id}");
        if self.store.meta(&key)?.as_deref() == Some(&at.to_string()) {
            return Ok(false);
        }
        self.store.set_meta(&key, &at.to_string())?;
        Ok(true)
    }

    /// Something of the person's own was marked done. If it repeats
    /// (`every`: a length such as 1w or 28d), it is open again and due
    /// the next time: counted from when it was due, or with `from_done`
    /// from now, as a haircut is. When it was done is kept.
    fn again(&self, id: &str, fields: &Fields, due: u64) -> Result<()> {
        let word = |k: &str| fields.get(k).map(show).unwrap_or_default();
        let now = iso(&self.moment());
        let every = word("every");
        if every.is_empty() || seconds(&every).is_err() {
            if word("done_at").is_empty() {
                self.done_kept(id, fields);
                self.store.own_set(id, &[("done_at", now)], "box")?;
            }
            return Ok(());
        }
        self.done_kept(id, fields);
        let from_done = word("from_done") == "true" || due == 0;
        let mut next = if from_done { self.moment() } else { moment(due, &self.zone) };
        for _ in 0..1000 {
            next = add(next, &every, 1).map_err(|e| anyhow!(e))?;
            if next.timestamp() as u64 > self.now {
                break;
            }
        }
        let times = word("times").parse::<u64>().unwrap_or(0) + 1;
        self.store.own_set(
            id,
            &[
                ("status", "open".to_string()),
                ("due_at", iso(&next)),
                ("done_at", now),
                ("times", times.to_string()),
            ],
            "box",
        )?;
        Ok(())
    }

    /// Each time something is done is kept as a row of the table `done`,
    /// so that it can be counted: a goal of doing a chore three times a
    /// week asks there.
    fn done_kept(&self, id: &str, fields: &Fields) {
        let column = |name: &str| crate::store::TableColumn {
            name: name.into(),
            kind: "text".into(),
        };
        let about = "Each time a reminder, chore or task was done: `title` is its title, `at` when, `what` its type, `thing` its id.";
        let Ok(table) = self.store.table_define("done", about, &[column("what"), column("thing")], "box") else {
            return;
        };
        let word = |k: &str| fields.get(k).map(show).unwrap_or_default();
        let at = iso(&self.moment());
        let row = json!({ "key": format!("{id} {at}"), "title": word("title"), "at": at, "what": word("kind"), "thing": id });
        let _ = crate::mcp::put_rows(self.store, &table, &[row]);
    }

    /// Whether an item is one an event looks ahead for.
    fn is_ahead(&self, event: &Event, kind: &str, fields: &Fields) -> bool {
        event.item.as_deref() == Some(kind) && event.where_.as_ref().is_none_or(|c| c.holds(fields, &Fields::new(), &self.moment()))
    }

    fn on_item(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data, item: &IncomingItem<'_>) -> bool {
        let IncomingItem { id, kind, title, fields } = *item;
        // What started a run is not news to it, unless it is something of
        // the person's own that has changed since.
        if data.item_id == id && !crate::store::OWN_EVENTS.contains(&kind) {
            return false;
        }
        if data.calling.is_some() {
            let meant = w.events.values().any(|e| e.item.as_deref() == Some(kind));
            let new = meant && data.missed.len() < MISSED && !data.missed.iter().any(|m| m == id);
            if new {
                data.missed.push(id.to_string());
            }
            return new;
        }
        data.calls = 0;
        let Some(state) = w.states.get(&run.state) else { return false };
        let seen = self.seen(run);
        let hit = state.on.iter().find(|t| {
            w.events.get(&t.event).is_some_and(|e| self.is_event(e, kind, fields, &run.vars))
                && t.where_.as_ref().is_none_or(|c| c.holds(fields, &run.vars, &self.moment()))
                && t.if_.as_ref().is_none_or(|c| c.holds(&seen, &run.vars, &self.moment()))
        });
        let Some(t) = hit else { return false };
        let keep: Fields = t
            .capture
            .iter()
            .filter_map(|(name, field)| Some((name.clone(), fields.get(field)?.clone())))
            .collect();
        if let Some(question) = w.events.get(&t.event).and_then(|e| e.judge.as_deref()) {
            let then = Then::Judge {
                target: t.target.clone(),
                keep,
                title: title.to_string(),
            };
            let question = format!("Does this item fit: {}", fill(question, &run.vars, "?"));
            self.ask_model(
                run,
                data,
                ModelAsk {
                    question: &question,
                    given: &Self::shown(kind, fields),
                    shape: fits_shape(&[]),
                    rest: &t.do_,
                    then,
                    item: Fields::new(),
                },
            );
            return true;
        }
        run.vars.extend(keep);
        self.go(w, run, data, &format!("Came in: {title}"), &t.do_, t.target.as_deref());
        true
    }

    /// What came of a request for the person's yes; none while it waits.
    fn approved(&self, id: &str, asked: u64) -> Option<std::result::Result<String, String>> {
        let Ok(Some(row)) = self.store.approval(id) else {
            return Some(Err("the request is gone".into()));
        };
        match row.state.as_str() {
            "done" => Some(Ok(row.result)),
            "failed" => Some(Err(row.result)),
            "declined" => Some(Err("you said no".into())),
            "waiting" if asked + YES_SECS <= self.now => {
                // Said yes to later, it would be done behind the run's back.
                let back = self
                    .store
                    .approval_move(id, "waiting", "declined", "It was not answered in time.")
                    .unwrap_or(false);
                back.then(|| Err("you did not answer in time".into()))
            }
            _ => None,
        }
    }

    /// What time has brought a run: an answer that did not come, a
    /// timer, the clock, a check, or going stale. True if anything happened.
    fn on_time(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data) -> bool {
        if let Some(calling) = &data.calling {
            if !calling.approval.is_empty() {
                let Some(result) = self.approved(&calling.approval, calling.started) else {
                    return false;
                };
                self.called(w, run, data, result);
                return true;
            }
            if calling.started > 0 && calling.started + CALL_SECS <= self.now {
                self.called(w, run, data, Err("no answer came".into()));
                return true;
            }
            return false;
        }
        let Some(state) = w.states.get(&run.state) else {
            end(run, "failed", "Its state is not in the workflow any more.");
            return true;
        };
        data.calls = 0;
        if let Some(ask) = &state.ask {
            if data.ask_until > 0 && data.ask_until <= self.now {
                self.go(w, run, data, "You did not answer in time.", &[], Some(&ask.no_answer));
                return true;
            }
            return false;
        }
        let mut happened = false;
        // Timers, earliest first; one that leaves the state ends the round.
        loop {
            let due = data
                .timers
                .iter()
                .enumerate()
                .filter(|(_, t)| !t.done && t.at > 0 && t.at <= self.now)
                .min_by_key(|(_, t)| t.at)
                .map(|(i, _)| i);
            let Some(i) = due else { break };
            happened = true;
            let after = &state.after[data.timers[i].index];
            let timer = &mut data.timers[i];
            timer.fired += 1;
            if timer.first == 0 {
                timer.first = timer.at;
            }
            match &after.repeat {
                Some(r) => {
                    let every = seconds(&r.every).unwrap_or(86_400) as f64;
                    let mut gap = every * r.factor.unwrap_or(1.0).powi(timer.fired as i32 - 1);
                    if let Some(max) = r.max.as_deref().and_then(|m| seconds(m).ok()) {
                        gap = gap.min(max as f64);
                    }
                    timer.at = self.now + gap as u64;
                    let over =
                        r.times.is_some_and(|n| timer.fired > n) || r.for_.as_deref().and_then(|f| seconds(f).ok()).is_some_and(|f| timer.at > timer.first + f);
                    timer.done = over;
                }
                None => timer.done = true,
            }
            let why = format!("Still here {}.", words::delay_words(&after.delay));
            self.go(w, run, data, &why, &after.do_, after.target.as_deref());
            if after.target.is_some() || run.ended_at > 0 || data.calling.is_some() {
                return true;
            }
        }
        // The clock: a time event happens when its condition becomes true.
        let clock = time_fields(&self.moment());
        for t in &state.on {
            let Some(Event { time: Some(cond), .. }) = w.events.get(&t.event) else {
                continue;
            };
            let holds = cond.holds(&clock, &run.vars, &self.moment());
            let before = data.truth.insert(t.event.clone(), holds).unwrap_or(false);
            if holds && !before && t.if_.as_ref().is_none_or(|c| c.holds(&self.seen(run), &run.vars, &self.moment())) {
                self.go(w, run, data, &format!("{}.", words::cap(&cond.words())), &t.do_, t.target.as_deref());
                if t.target.is_some() || run.ended_at > 0 || data.calling.is_some() {
                    return true;
                }
                happened = true;
            }
        }
        if let Some(check) = state.checks.iter().find(|c| c.if_.holds(&self.seen(run), &run.vars, &self.moment())) {
            self.go(w, run, data, &format!("{}.", words::cap(&check.if_.words())), &check.do_, Some(&check.target));
            return true;
        }
        if let (Some(stale), true) = (&state.stale, data.stale_at > 0 && data.stale_at <= self.now) {
            self.go(w, run, data, "Nothing happened for too long; giving up here.", &[], Some(&stale.target));
            return true;
        }
        if let (Some(poll), true) = (&state.poll, data.poll_at > 0 && data.poll_at <= self.now) {
            data.poll_at = 0;
            self.call(
                run,
                data,
                ToolCall {
                    tool: &poll.tool,
                    args: poll.args.as_ref(),
                    save: &poll.save,
                    rest: &[],
                    then: Then::Poll,
                },
            );
            return true;
        }
        if happened {
            self.wake(run, data);
        }
        happened
    }

    /// The person's answer to a run.
    fn reply(&mut self, w: &Workflow, run: &mut WfRun, data: &mut Data, word: &str, picked: &[String]) -> Result<()> {
        let state = w.states.get(&run.state).ok_or_else(|| anyhow!("this run is not waiting for an answer"))?;
        if data.calling.is_some() {
            bail!("this run is busy for a moment; answer again shortly");
        }
        data.calls = 0;
        if let Some(ask) = &state.ask {
            let target = match word {
                "yes" => &ask.yes,
                "no" => &ask.no,
                _ => bail!("answer yes or no"),
            };
            self.go(w, run, data, &format!("You said {word}."), &[], Some(target));
            return Ok(());
        }
        let seen = self.seen(run);
        let hit = state.on.iter().find(|t| {
            w.events.get(&t.event).is_some_and(|e| e.reply.as_deref() == Some(word)) && t.if_.as_ref().is_none_or(|c| c.holds(&seen, &run.vars, &self.moment()))
        });
        let Some(t) = hit else { bail!("this run is not waiting for “{word}”") };
        let mut said = format!("You answered “{word}”.");
        if let Some(list) = state.entry.iter().find_map(|a| a.pick.as_ref()).filter(|_| word == "picked") {
            let chosen: Vec<_> = picks(&run.vars, list).into_iter().filter(|p| picked.contains(&p.id)).collect();
            if chosen.is_empty() {
                bail!("pick at least one");
            }
            run.vars.retain(|k, _| !k.starts_with("picked."));
            for (n, pick) in chosen.iter().enumerate() {
                one_of(&mut run.vars, &format!("{list}.{}.", pick.id), &format!("picked.{n}."));
            }
            run.vars.insert("picked.count".into(), chosen.len().into());
            said = format!("You picked {}.", chosen.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", "));
        }
        self.go(w, run, data, &said, &t.do_, t.target.as_deref());
        Ok(())
    }

    /// What a run remembers from the start: `event`, `started` and what
    /// the workflow captures. None if its `require` does not hold.
    /// `read` is what the model read out of the item, once it has.
    fn capture(&self, w: &Workflow, title: &str, item: &Fields, read: Option<&Fields>) -> Option<Fields> {
        let mut vars = Fields::new();
        vars.insert("event".into(), title.into());
        vars.insert("started".into(), iso(&self.moment()).into());
        for (name, c) in &w.capture {
            let found = if let (Some(from), Some(by)) = (&c.from, &c.add) {
                let (sign, span) = by.strip_prefix('-').map_or((1, by.as_str()), |s| (-1, s));
                vars.get(from)
                    .and_then(|v| parse_moment(&show(v), &self.moment()))
                    .and_then(|t| add(t, span, sign).ok())
                    .map(|t| Value::String(iso(&t)))
            } else if let (Some(field), Some(pattern)) = (&c.field, &c.pattern) {
                let text = item.get(field).map(show).unwrap_or_default();
                regex::Regex::new(pattern).ok().and_then(|re| {
                    let found = re.captures(&text)?;
                    Some(Value::String(found.get(1).or(found.get(0))?.as_str().to_string()))
                })
            } else if let Some(field) = &c.field {
                item.get(field).filter(|v| !v.is_null()).cloned()
            } else if c.extract.is_some() {
                read.and_then(|r| r.get(name)).filter(|v| !v.is_null() && v.as_str() != Some("")).cloned()
            } else {
                None
            };
            if let Some(value) = found.or_else(|| c.default.clone()) {
                vars.insert(name.clone(), value);
            }
        }
        let mut seen = time_fields(&self.moment());
        seen.extend(vars.clone());
        w.start.require.as_ref().is_none_or(|c| c.holds(&seen, &vars, &self.moment())).then_some(vars)
    }

    /// Start a run of a workflow.
    fn start(&mut self, info: &WorkflowInfo, w: &Workflow, title: &str, item_id: &str, item: &Fields) -> Result<()> {
        if w.start.mode.as_deref() == Some("single") && self.store.runs_active()?.iter().any(|(r, _)| r.workflow_id == info.id) {
            return Ok(());
        }
        // What the model is to say of the item before the run goes anywhere.
        let kind = item.get("kind").map(show).unwrap_or_default();
        let judge = w
            .start
            .on
            .iter()
            .filter_map(|name| w.events.get(name))
            .find(|e| self.is_event(e, &kind, item, &Fields::new()))
            .and_then(|e| e.judge.clone());
        let reads: Vec<(&String, &sprite_flow::Capture)> = w.capture.iter().filter(|(_, c)| c.extract.is_some()).collect();
        if !item_id.is_empty() && (judge.is_some() || !reads.is_empty()) {
            if !self.model {
                return Ok(());
            }
            let mut run = WfRun {
                id: new_id("run"),
                workflow_id: info.id.clone(),
                started_by: title.to_string(),
                started_at: self.now,
                version: info.version,
                ..Default::default()
            };
            let mut data = Data {
                item_id: item_id.to_string(),
                ..Default::default()
            };
            step(&mut run, &format!("Started: {title}"));
            let mut question = String::new();
            if let Some(judge) = &judge {
                question += &format!("Does this item fit: {judge}\n");
            }
            if !reads.is_empty() {
                question += "Read these out of the item:\n";
                for (name, c) in &reads {
                    question += &format!("- {name}: {}\n", c.extract.as_deref().unwrap_or(""));
                }
            }
            // What is already kept, for the model to say which of it the item is about.
            for name in &w.start.with {
                let Some(c) = w.connections.get(name).filter(|c| c.items.is_some()) else {
                    continue;
                };
                let found = self.read_items(&mut run, name, c).unwrap_or(0);
                question += &format!("\nAlready kept, as `{name}` ({found}):\n");
                for n in 0..found {
                    let start = format!("{name}.{n}.");
                    let one: serde_json::Map<String, Value> = run
                        .vars
                        .iter()
                        .filter_map(|(k, v)| Some((k.strip_prefix(&start)?.to_string(), v.clone())))
                        // The model needs what tells them apart, not the whole of each.
                        .filter(|(k, v)| !matches!(k.as_str(), "id" | "kind" | "text" | "mail" | "time" | "day" | "day_short") && !v.is_null())
                        .collect();
                    question += &format!("- {}\n", Value::Object(one));
                }
                if found == 0 {
                    question += "(none)\n";
                }
            }
            // They were for the model: the run's variables are what it reads out.
            run.vars.clear();
            let then = Then::Start { judged: judge.is_some() };
            self.ask_model(
                &mut run,
                &mut data,
                ModelAsk {
                    question: question.trim_end(),
                    given: &Self::shown(&kind, &Self::cut(item, w.start.text_most)),
                    shape: fits_shape(&reads),
                    rest: &[],
                    then,
                    item: item.clone(),
                },
            );
            step(&mut run, "Asked the model to read it.");
            self.save(&run, &data)?;
            self.store.runs_trim(&info.id);
            return Ok(());
        }
        let Some(vars) = self.capture(w, title, item, None) else { return Ok(()) };
        let mut run = WfRun {
            id: new_id("run"),
            workflow_id: info.id.clone(),
            started_by: title.to_string(),
            started_at: self.now,
            version: info.version,
            vars,
            ..Default::default()
        };
        let mut data = Data {
            item_id: item_id.to_string(),
            ..Default::default()
        };
        step(&mut run, &format!("Started: {title}"));
        self.enter(w, &mut run, &mut data, &w.initial);
        self.save(&run, &data)?;
        self.store.runs_trim(&info.id);
        Ok(())
    }

    /// Take in what arrived since the last pass and what time has brought.
    fn pass(&mut self) -> Result<()> {
        let Some(mut seq) = self.store.meta("workflow_seq")?.and_then(|s| s.parse::<u64>().ok()) else {
            return Ok(());
        };
        let on: Vec<(WorkflowInfo, Workflow)> = self
            .store
            .workflows()?
            .into_iter()
            .filter(|w| w.enabled)
            .filter_map(|info| parse(&info.def).ok().map(|w| (info, w)))
            .collect();
        let live = |id: &str| on.iter().any(|(info, _)| info.id == id);

        // New items: first to the runs under way, then to what they may start.
        loop {
            let (changes, upto) = self.store.changes_since(seq)?;
            for change in changes.iter().filter(|c| c.op == "create" && c.by.starts_with("source:")) {
                let Some((kind, title, at, _, payload)) = self.store.item(&change.id)? else {
                    continue;
                };
                let fields = item_fields(&kind, &title, at, &payload, &self.zone);
                for (mut run, data) in self.store.runs_active()? {
                    let (true, Some(w)) = (live(&run.workflow_id), self.def(&run.workflow_id, run.version)) else {
                        continue;
                    };
                    let mut data: Data = serde_json::from_str(&data).unwrap_or_default();
                    if self.on_item(
                        &w,
                        &mut run,
                        &mut data,
                        &IncomingItem {
                            id: &change.id,
                            kind: &kind,
                            title: &title,
                            fields: &fields,
                        },
                    ) {
                        self.save(&run, &data)?;
                    }
                }
                for (info, w) in &on {
                    // An old item starts nothing, unless the workflow takes older ones.
                    let fresh = w
                        .start
                        .fresh
                        .as_deref()
                        .and_then(|f| seconds(f).ok())
                        .map_or(FRESH_SECS, |s| s.min(sprite_flow::def::MOST_FRESH_SECS));
                    if at > 0 && at + fresh < self.now {
                        continue;
                    }
                    let mut starts = w
                        .start
                        .on
                        .iter()
                        .filter_map(|name| w.events.get(name))
                        .any(|e| self.is_event(e, &kind, &fields, &Fields::new()));
                    // Brought in when its time is already nearer than the
                    // event looks ahead: the look ahead has passed it by.
                    for name in &w.start.on {
                        let Some(event) = w.events.get(name).filter(|e| e.ahead.is_some()) else {
                            continue;
                        };
                        let looked = self.store.meta(&format!("wf_ahead:{}:{name}", info.id))?.and_then(|t| t.parse::<u64>().ok());
                        starts |= looked.is_some_and(|looked| at > self.now && at < looked) && self.is_ahead(event, &kind, &fields);
                    }
                    if starts {
                        self.start(info, w, &title, &change.id, &fields)?;
                    }
                }
            }
            // What the person keeps themselves, made or changed by anyone.
            let mut seen: Vec<&str> = Vec::new();
            for change in changes.iter().filter(|c| c.op == "put" && crate::store::OWN_EVENTS.contains(&c.kind.as_str())) {
                // Many small edits to one thing are one change to look at.
                if seen.contains(&change.id.as_str()) {
                    continue;
                }
                seen.push(&change.id);
                let Some((kind, title, fields, at)) = self.own_item(&change.id)? else {
                    continue;
                };
                for (mut run, data) in self.store.runs_active()? {
                    let (true, Some(w)) = (live(&run.workflow_id), self.def(&run.workflow_id, run.version)) else {
                        continue;
                    };
                    let mut data: Data = serde_json::from_str(&data).unwrap_or_default();
                    if self.on_item(
                        &w,
                        &mut run,
                        &mut data,
                        &IncomingItem {
                            id: &change.id,
                            kind: &kind,
                            title: &title,
                            fields: &fields,
                        },
                    ) {
                        self.save(&run, &data)?;
                    }
                }
                for (info, w) in &on {
                    for name in &w.start.on {
                        let Some(event) = w.events.get(name).filter(|e| e.item.as_deref() == Some(kind.as_str())) else {
                            continue;
                        };
                        if event.ahead.is_some() {
                            // Its time was moved to inside what the look ahead has passed by.
                            let looked = self.store.meta(&format!("wf_ahead:{}:{name}", info.id))?.and_then(|t| t.parse::<u64>().ok());
                            if looked.is_some_and(|looked| at > self.now && at <= looked)
                                && self.due_once(&info.id, name, &change.id, at)?
                                && open(&fields)
                                && self.is_ahead(event, &kind, &fields)
                            {
                                self.start(info, w, &title, &change.id, &fields)?;
                            }
                            continue;
                        }
                        // The event is its becoming so: made, or changed to what the event asks.
                        let holds = self.is_event(event, &kind, &fields, &Fields::new());
                        let key = format!("wf_own:{}:{name}:{}", info.id, change.id);
                        let before = self.store.meta(&key)?;
                        if before.as_deref() != Some(if holds { "1" } else { "0" }) {
                            self.store.set_meta(&key, if holds { "1" } else { "0" })?;
                            if holds {
                                self.start(info, w, &title, &change.id, &fields)?;
                            }
                        }
                    }
                }
                // Done, and it repeats: it comes due again.
                if fields.get("status").map(show).as_deref() == Some("done") {
                    self.again(&change.id, &fields, at)?;
                }
            }
            let done = changes.is_empty();
            seq = upto;
            self.store.set_meta("workflow_seq", &seq.to_string())?;
            if done {
                break;
            }
        }

        // Starts the clock brings: a schedule, a moment, a time event.
        for (info, w) in &on {
            let key = |what: &str| format!("wf_{what}:{}", info.id);
            if let Some(every) = &w.start.every {
                let next = self.store.meta(&key("next"))?.and_then(|t| t.parse::<u64>().ok());
                match next {
                    Some(next) if next <= self.now => {
                        // One run for the time that came, however many were missed while locked.
                        let after = every.after_run(&moment(next, &self.zone)).max(every.next(&self.moment()));
                        self.store.set_meta(&key("next"), &after.timestamp().to_string())?;
                        self.start(info, w, &words::cap(&words::every_words(every)), "", &Fields::new())?;
                    }
                    Some(next) => self.soon(next),
                    None => self.store.set_meta(&key("next"), &every.next(&self.moment()).timestamp().to_string())?,
                }
            }
            // The person asked for a run now. A schedule stays as it was.
            if self.store.meta(&key("run"))?.as_deref() == Some("1") {
                self.store.set_meta(&key("run"), "")?;
                self.start(info, w, "You asked for it", "", &Fields::new())?;
            }
            if let Some(at) = w.start.at.as_deref().and_then(|t| parse_moment(t, &self.moment())) {
                self.soon(at.timestamp() as u64);
                if at.timestamp() as u64 <= self.now && self.store.meta(&key("at"))?.as_deref() != Some(&info.version.to_string()) {
                    self.store.set_meta(&key("at"), &info.version.to_string())?;
                    self.start(info, w, "The set time came", "", &Fields::new())?;
                }
            }
            if w.start.now && self.store.meta(&key("now"))?.as_deref() != Some(&info.version.to_string()) {
                self.store.set_meta(&key("now"), &info.version.to_string())?;
                self.start(info, w, "You switched it on", "", &Fields::new())?;
            }
            // Items whose own time has come within what an event looks ahead.
            for name in &w.start.on {
                let Some(event) = w.events.get(name) else { continue };
                let Some(ahead) = event.ahead.as_deref().and_then(|a| seconds(a).ok()) else {
                    continue;
                };
                let key = format!("wf_ahead:{}:{name}", info.id);
                // Switched on, it takes what is still to come within its look ahead.
                let looked = self.store.meta(&key)?.and_then(|t| t.parse::<u64>().ok()).unwrap_or(self.now);
                let upto = self.now + ahead;
                let kind = event.item.clone().unwrap_or_default();
                if crate::store::OWN_EVENTS.contains(&kind.as_str()) {
                    // The person's own: dated by `due_at`, and only while open.
                    for (id, ..) in self.store.notes_of(&kind)? {
                        let Some((kind, title, fields, at)) = self.own_item(&id)? else { continue };
                        if at > 0 {
                            self.soon(at.saturating_sub(ahead));
                        }
                        if at > looked && at <= upto && open(&fields) && self.due_once(&info.id, name, &id, at)? && self.is_ahead(event, &kind, &fields) {
                            self.start(info, w, &title, &id, &fields)?;
                        }
                    }
                    self.store.set_meta(&key, &upto.to_string())?;
                    continue;
                }
                for hit in self.store.items_search("", std::slice::from_ref(&kind), looked.max(self.now), upto, 200)? {
                    let Some((kind, title, at, _, payload)) = self.store.item(&hit.id)? else {
                        continue;
                    };
                    let fields = item_fields(&kind, &title, at, &payload, &self.zone);
                    if self.is_ahead(event, &kind, &fields) {
                        self.start(info, w, &title, &hit.id, &fields)?;
                    }
                }
                self.store.set_meta(&key, &upto.to_string())?;
            }
            let clock = time_fields(&self.moment());
            for name in &w.start.on {
                let Some(Event { time: Some(cond), .. }) = w.events.get(name) else { continue };
                let holds = cond.holds(&clock, &Fields::new(), &self.moment());
                let key = format!("wf_truth:{}:{name}", info.id);
                let before = self.store.meta(&key)?;
                if before.as_deref() != Some(if holds { "1" } else { "0" }) {
                    self.store.set_meta(&key, if holds { "1" } else { "0" })?;
                    // The first look only notes how things stand.
                    if holds && before.is_some() {
                        self.start(info, w, &words::cap(&cond.words()), "", &Fields::new())?;
                    }
                }
            }
        }

        // What came in while a run waited for an answer it now has.
        for (mut run, data) in self.store.runs_active()? {
            let mut data: Data = serde_json::from_str(&data).unwrap_or_default();
            if data.missed.is_empty() || data.calling.is_some() || !live(&run.workflow_id) {
                continue;
            }
            let Some(w) = self.def(&run.workflow_id, run.version) else { continue };
            while !data.missed.is_empty() && data.calling.is_none() && run.ended_at == 0 {
                let id = data.missed.remove(0);
                let own = self.own_item(&id)?.map(|(kind, title, fields, _)| (kind, title, fields));
                let found = match own {
                    Some(own) => Some(own),
                    None => self.store.item(&id)?.map(|(kind, title, at, _, payload)| {
                        let fields = item_fields(&kind, &title, at, &payload, &self.zone);
                        (kind, title, fields)
                    }),
                };
                if let Some((kind, title, fields)) = found {
                    let item = IncomingItem {
                        id: &id,
                        kind: &kind,
                        title: &title,
                        fields: &fields,
                    };
                    self.on_item(&w, &mut run, &mut data, &item);
                }
            }
            self.save(&run, &data)?;
        }

        // What time has brought the runs under way.
        for (mut run, data) in self.store.runs_active()? {
            let (true, Some(w)) = (live(&run.workflow_id), self.def(&run.workflow_id, run.version)) else {
                continue;
            };
            let mut data: Data = serde_json::from_str(&data).unwrap_or_default();
            if self.on_time(&w, &mut run, &mut data) {
                self.save(&run, &data)?;
            }
        }

        // Tools the runs stopped for and nobody has asked yet.
        for (run, data) in self.store.runs_active()? {
            let mut data: Data = serde_json::from_str(&data).unwrap_or_default();
            let Some(calling) = data.calling.as_mut().filter(|c| c.started == 0 && c.not_before <= self.now) else {
                continue;
            };
            calling.started = self.now;
            self.calls.push(Call {
                run: run.id.clone(),
                tool: calling.tool.clone(),
                input: calling.input.clone(),
                started: self.now,
            });
            self.store.run_save(&run, &serde_json::to_string(&data)?)?;
        }
        Ok(())
    }
}

const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;

/// The kinds of item a workflow may read and still be simple: the
/// person's own reminders, chores, tasks, list items and goals, which
/// they wrote for Sprite to show back to them, and their calendar, which
/// the dashboard shows already. Everything else is off the list, among it
/// mail (bodies), notes, bills, payments and balances (money), positions
/// and visits (location history), and whatever a plugin brings in.
pub const LOW_EXPOSURE: [&str; 6] = ["reminder", "chore", "task", "list_item", "goal", "event"];
/// A simple workflow starts by the clock within these hours of the day:
/// earlier or later is somebody's waking or bedtime, and the person does
/// not live alone.
pub const SIMPLE_HOURS: std::ops::Range<u32> = 7..21;

/// Why a workflow is not simple and low-exposure, each reason as the end
/// of a sentence that begins "It waits because"; empty when it is. Only
/// such a workflow may the box switch on by itself. This is stricter
/// than what lets an assistant's workflow go on without a yes: no model,
/// no tool of a plugin at all (each reaches outside the box), nothing
/// read beyond `LOW_EXPOSURE`, started by the clock at most once a day
/// and in the daytime, replacing nothing, running straight through
/// without waiting, and showing at most one card or one notice in all.
pub fn not_simple(w: &Workflow, replaces: &str) -> Vec<String> {
    let mut why: Vec<String> = Vec::new();
    if !replaces.is_empty() {
        why.push("it takes the place of another workflow".into());
    }
    if !w.needs_model().is_empty() {
        why.push("it has the model read things".into());
    }
    let tools = w.tools();
    if !tools.is_empty() {
        why.push(format!("it uses tools of plugins, which reach outside the box ({})", tools.join(", ")));
    }
    // Once a day at most, by the clock: what comes in can come in often,
    // and tells of where somebody is.
    match &w.start.every {
        Some(every) if w.start.on.is_empty() && w.start.at.is_none() && !w.start.now => {
            use chrono::Timelike;
            if !every.time().is_ok_and(|t| SIMPLE_HOURS.contains(&t.hour())) {
                why.push(format!(
                    "it starts outside {:02}:00 to {:02}:00, when it would go by somebody's waking or bedtime",
                    SIMPLE_HOURS.start, SIMPLE_HOURS.end
                ));
            }
        }
        _ => why.push("it does not start by a daily, weekly, monthly or yearly time".into()),
    }
    if !w.events.is_empty() || !w.capture.is_empty() || !w.start.with.is_empty() {
        why.push("it listens for what comes in".into());
    }
    let mut kinds: Vec<&str> = w
        .connections
        .values()
        .filter_map(|c| c.items.as_deref())
        .filter(|k| !LOW_EXPOSURE.contains(k))
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    if !kinds.is_empty() {
        why.push(format!(
            "it reads more than reminders, chores, tasks, lists, goals and the calendar ({})",
            kinds.join(", ")
        ));
    }
    let (mut tells, mut shows) = (0, 0);
    for (name, s) in &w.states {
        let waits = !s.on.is_empty() || !s.after.is_empty() || !s.checks.is_empty() || s.stale.is_some();
        if waits || s.poll.is_some() || s.ask.is_some() || s.think.is_some() {
            why.push(format!("it waits or asks in {name} and does not run straight through"));
        }
        for a in &s.entry {
            tells += a.tell.is_some() as u32;
            shows += a.show.is_some() as u32;
            let more = [
                (a.note.is_some(), "writes notes"),
                (a.record.is_some(), "keeps records"),
                (a.done.is_some(), "marks things done"),
                (a.call.is_some(), "calls a tool"),
                (a.snooze.is_some(), "puts timers off"),
                (a.map.is_some(), "shows a map"),
                (a.picture.is_some(), "shows a picture"),
                (a.with_sources, "shows what the connected sources bring, such as a bank's"),
                (!a.choices.is_empty(), "asks for an answer"),
                (a.urgent, "marks its card as urgent"),
            ];
            for (_, what) in more.iter().filter(|(does, _)| *does) {
                let reason = format!("it {what}");
                if !why.contains(&reason) {
                    why.push(reason);
                }
            }
        }
    }
    if tells + shows > 1 {
        why.push("it shows more than one card or notice".into());
    }
    why
}

/// How the reasons to wait for a yes begin that are told apart by it.
const ACTS: &str = "it does things outside the box";
const OFTEN: &str = "it would have started";

/// Whether the box's own model wrote this workflow, in a conversation or
/// by itself.
pub fn own(store: &Store, w: &WorkflowInfo) -> bool {
    match w.made_by.as_str() {
        "sprite" => true,
        "assistant" => w.written_by == crate::model::name(store) || crate::model::MODELS.contains(&w.written_by.as_str()),
        _ => false,
    }
}

/// Whether a workflow does what it does once and is over: it starts at a
/// moment or right away, and nothing in it happens again and again.
fn one_off(w: &Workflow) -> bool {
    w.start.on.is_empty()
        && w.start.every.is_none()
        && (w.start.at.is_some() || w.start.now)
        && w.states.values().all(|s| s.poll.is_none() && s.after.iter().all(|a| a.repeat.is_none()))
}

/// Each use of a tool that changes something, with what it is given.
fn acts(hub: &Hub, w: &Workflow) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<(String, String)>) {
        match v {
            Value::Object(o) => {
                if let Some(tool) = o.get("call").and_then(Value::as_str) {
                    out.push((tool.to_string(), o.get("args").unwrap_or(&Value::Null).to_string()));
                }
                o.values().for_each(|v| walk(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut all = Vec::new();
    walk(&serde_json::to_value(&w.states).unwrap_or_default(), &mut all);
    all.retain(|(tool, _)| tool_of(hub, tool).is_none_or(|(_, action)| action.approval != "never"));
    all.into_iter().map(|(tool, args)| format!("{tool} {args}")).collect()
}

/// Whether a rewritten workflow reaches no further than the one before:
/// it does nothing outside the box that one did not do just so, uses no
/// other tools, reads no other kinds of things, has the model read
/// nothing new, and is not started by more.
pub fn no_wider(hub: &Hub, before: &Workflow, after: &Workflow) -> bool {
    let within = |new: Vec<String>, old: Vec<String>| new.iter().all(|n| old.contains(n));
    let kinds = |w: &Workflow| -> Vec<String> {
        let read = w.connections.values().filter_map(|c| c.items.clone());
        read.chain(w.events.values().filter_map(|e| e.item.clone())).collect()
    };
    within(acts(hub, after), acts(hub, before))
        && within(after.tools(), before.tools())
        && within(kinds(after), kinds(before))
        && within(after.needs_model(), before.needs_model())
        && within(after.start.with.clone(), before.start.with.clone())
        && (after.start.on.is_empty() || !before.start.on.is_empty())
        && (after.start.every.is_none() || after.start.every.as_ref().map(|e| &e.freq) == before.start.every.as_ref().map(|e| &e.freq))
}

/// The key the time of the last switch-on by the box itself is kept under.
const BY_ITSELF_AT: &str = "wf_by_itself_at";

impl Hub {
    /// A workflow with everything a person needs to judge it: in words,
    /// as a diagram, its latest runs, and what lately would have started it.
    pub fn workflow_info(&self, store: &Store, id: &str) -> Result<Option<WorkflowInfo>> {
        let Some(mut info) = store.workflows()?.into_iter().find(|w| w.id == id) else {
            return Ok(None);
        };
        info.recent = store.runs_of(id, 20)?;
        let Ok(w) = parse(&info.def) else { return Ok(Some(info)) };
        let mut live: HashMap<String, u32> = HashMap::new();
        for run in info.recent.iter().filter(|r| r.ended_at == 0) {
            *live.entry(run.state.clone()).or_default() += 1;
        }
        info.lines = words::lines(&w)
            .into_iter()
            .map(|l| WfLine {
                kind: l.kind,
                text: l.text,
                depth: l.depth,
            })
            .collect();
        // First of all: who made it and when, and for Sprite's own, why.
        info.lines.insert(
            0,
            WfLine {
                kind: "made".into(),
                text: made_line(&info, &zone(store)),
                depth: 0,
            },
        );
        info.graph = serde_json::to_value(sprite_flow::graph(&w, &live))?;
        info.needs_model = w.needs_model();
        info.on_demand = on_demand(&w);
        // What lately would have started it: the person's check on a
        // workflow someone else wrote, before they switch it on.
        let engine = Engine::new(store);
        let events: Vec<&Event> = w.start.on.iter().filter_map(|n| w.events.get(n)).filter(|e| e.item.is_some()).collect();
        let kinds: Vec<String> = events.iter().filter_map(|e| e.item.clone()).collect();
        // How many of those were in the last week, and how much of that
        // week the items looked at cover.
        let now = crate::now();
        let (mut lately, mut oldest) = (0u64, now);
        if !kinds.is_empty() {
            for hit in store.items_search("", &kinds, 0, 0, 200)? {
                let Some((kind, title, at, _, payload)) = store.item(&hit.id)? else {
                    continue;
                };
                let fields = item_fields(&kind, &title, at, &payload, &engine.zone);
                info.looked_at += 1;
                oldest = oldest.min(at);
                if events.iter().any(|e| engine.is_event(e, &kind, &fields, &Fields::new())) && engine.capture(&w, &title, &fields, None).is_some() {
                    info.would_start_count += 1;
                    if at + WEEK >= now {
                        lately += 1;
                    }
                    if info.would_start.len() < 5 {
                        info.would_start.push(title);
                    }
                }
            }
        }
        if info.waiting {
            // What an assistant wrote runs without the person's yes,
            // unless it is one of these.
            let acting: Vec<String> = w
                .tools()
                .into_iter()
                .filter(|t| tool_of(self, t).is_some_and(|(_, action)| action.approval != "never"))
                .collect();
            if !acting.is_empty() {
                info.needs_yes.push(format!("{ACTS} ({})", acting.join(", ")));
            }
            if !info.needs_model.is_empty() {
                info.needs_yes.push("it has the model read what comes in".into());
            }
            if !info.replaces.is_empty() {
                let name = store
                    .workflows()?
                    .into_iter()
                    .find(|o| o.id == info.replaces)
                    .map(|o| o.name)
                    .unwrap_or_default();
                info.needs_yes.push(format!("it takes the place of “{name}”"));
            }
            // More than once a day, over the days the items cover.
            let days = if info.looked_at >= 200 {
                (now.saturating_sub(oldest) / DAY).clamp(1, 7)
            } else {
                7
            };
            if lately > days {
                info.needs_yes.push(format!(
                    "{OFTEN} {lately} times in the last {}",
                    if days == 1 { "day".into() } else { format!("{days} days") }
                ));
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

    /// Read a workflow as it was written, put approval gates where it
    /// changes things, and check it against what this box has.
    pub fn workflow_read(&self, store: &Store, def: &Value) -> Result<Workflow> {
        let mut w = parse(def)?;
        let catalog = BoxCatalog(self, store);
        w.add_gates(&catalog);
        let problems = w.problems(&catalog);
        if !problems.is_empty() {
            bail!("the workflow needs changes:\n- {}", problems.join("\n- "));
        }
        Ok(w)
    }

    fn workflow_keep(&self, store: &Store, all: &[WorkflowInfo]) -> Result<()> {
        if all.len() >= MAX_WORKFLOWS {
            bail!("that is the most workflows a person can have");
        }
        // Nothing that came in before now starts a run.
        if store.meta("workflow_seq")?.is_none() {
            store.set_meta("workflow_seq", &store.last_seq()?.to_string())?;
        }
        Ok(())
    }

    /// An assistant wrote a workflow. It is on at once, unless something
    /// in it calls for the person's yes: it does things outside the box,
    /// has the model read things, takes another workflow's place, or
    /// would start more than once a day. Then it is kept switched off
    /// until the person reads it in the app and says yes.
    pub fn workflow_propose(&self, person_id: &str, store: &Store, def: &Value, by: &str, replaces: &str) -> Result<WorkflowInfo> {
        self.workflow_propose_as(person_id, store, def, &Made::assistant(by), replaces)
    }

    /// The same for whoever made it other than the person: an assistant,
    /// or Sprite after the person's yes to a suggestion.
    pub fn workflow_propose_as(&self, person_id: &str, store: &Store, def: &Value, made: &Made, replaces: &str) -> Result<WorkflowInfo> {
        let by = made.name;
        let w = self.workflow_read(store, def)?;
        let all = store.workflows()?;
        if all.iter().filter(|w| w.waiting).count() >= 10 {
            bail!("too many workflows are waiting for the person already; ask them to look at those first");
        }
        // An assistant may put right what it wrote before the person has
        // said yes: the earlier one goes, and this one waits in its place,
        // for whatever that one was to replace.
        let mut replaces = replaces.to_string();
        if let Some(earlier) = all.iter().find(|w| w.id == replaces && w.waiting) {
            if earlier.written_by != by {
                bail!("{replaces} is waiting for the person and is not yours to change");
            }
            store.workflow_remove(&earlier.id)?;
            replaces = earlier.replaces.clone();
        } else if !replaces.is_empty() && !all.iter().any(|w| w.id == replaces) {
            bail!("there is no workflow {replaces} to replace");
        }
        let replaces = replaces.as_str();
        self.workflow_keep(store, &all)?;
        let id = new_id("wf");
        store.workflow_propose(&id, &serde_json::to_string(&w)?, made, replaces)?;
        let info = self.workflow_info(store, &id)?.ok_or_else(|| anyhow!("the workflow was not kept"))?;
        // One of Sprite's own, put right without reaching any further:
        // it is rewritten where it is, and the version before is kept.
        if made.own
            && !info.needs_yes.iter().any(|why| why.starts_with(OFTEN))
            && let Some(earlier) = all.iter().find(|o| o.id == replaces && !o.waiting && own(store, o))
            && let Ok(before) = parse(&earlier.def)
            && no_wider(self, &before, &w)
        {
            store.workflow_remove(&id)?;
            return self.workflow_rewrite(person_id, store, earlier, &before, &w, made.reason);
        }
        // What the person told Sprite to do once needs no second yes.
        // What the plugin itself asks about, such as a lock, still asks
        // when its time comes.
        let told = made.ordered
            && one_off(&w)
            && info.needs_yes.iter().all(|why| why.starts_with(ACTS))
            && w.tools()
                .iter()
                .all(|t| tool_of(self, t).is_some_and(|(_, action)| matches!(action.approval.as_str(), "never" | "some")));
        if info.needs_yes.is_empty() || told {
            // Nothing in it calls for the person's yes: it is on at once,
            // and they hear of it.
            let _ = store.set_meta(&format!("wf_next:{id}"), "");
            store.workflow_enable(&id, true)?;
            self.tell(
                person_id,
                store,
                &format!("{by} started a workflow for you"),
                &format!("“{}” is on. Switch it off under Workflows if you do not want it.", w.name),
                &format!("agent:{by}"),
            )?;
            return self.workflow_info(store, &id)?.ok_or_else(|| anyhow!("the workflow was not kept"));
        }
        let what = if replaces.is_empty() {
            "wrote a workflow for you"
        } else {
            "wants to change a workflow"
        };
        self.tell(
            person_id,
            store,
            &format!("{by} {what}"),
            &format!(
                "“{}” does nothing until you read it and switch it on, under Workflows. It waits because {}.",
                w.name,
                info.needs_yes.join(", and ")
            ),
            &format!("agent:{by}"),
        )?;
        Ok(info)
    }

    /// Put a new version in a workflow's place, and tell the person. What
    /// is under way goes on as it began, unless it was to happen once: then
    /// the new one is instead of it.
    fn workflow_rewrite(&self, person_id: &str, store: &Store, info: &WorkflowInfo, before: &Workflow, w: &Workflow, reason: &str) -> Result<WorkflowInfo> {
        if one_off(before) {
            for (mut run, data) in store.runs_active()?.into_iter().filter(|(r, _)| r.workflow_id == info.id) {
                end(&mut run, "stopped", "The workflow was written anew.");
                take_back(store, &data)?;
                store.run_save(&run, &data)?;
            }
        }
        store.workflow_put(&info.id, &serde_json::to_string(w)?)?;
        let _ = store.set_meta(&format!("wf_next:{}", info.id), "");
        let why = match reason.trim().trim_end_matches('.') {
            "" => String::new(),
            why => format!(" {why}."),
        };
        self.tell(
            person_id,
            store,
            "Sprite changed a workflow of its own",
            &format!(
                "“{}” works differently now.{why} Tell Sprite to put it back if you liked it better before.",
                w.name
            ),
            "sprite",
        )?;
        self.workflow_info(store, &info.id)?.ok_or_else(|| anyhow!("the workflow was not kept"))
    }

    /// Put a workflow of Sprite's own back to the version before this one,
    /// on the person's word.
    pub fn workflow_back(&self, store: &Store, id: &str) -> Result<WorkflowInfo> {
        let info = store
            .workflows()?
            .into_iter()
            .find(|w| w.id == id)
            .ok_or_else(|| anyhow!("there is no workflow {id}"))?;
        if !own(store, &info) {
            bail!("this one is not yours to change");
        }
        let before = match info.version {
            0 | 1 => None,
            v => store.workflow_version(id, v - 1)?,
        };
        let Some(before) = before else { bail!("there is no version before this one") };
        // A time that has passed would start it again at once.
        if parse(&serde_json::from_str(&before)?).is_ok_and(|w| one_off(&w)) {
            bail!("it was to happen once, so there is nothing to go back to; write a new one");
        }
        store.workflow_put(id, &before)?;
        let _ = store.set_meta(&format!("wf_next:{id}"), "");
        self.bump();
        self.workflow_info(store, id)?.ok_or_else(|| anyhow!("the workflow was not kept"))
    }

    /// The box switches a suggested workflow on by itself, without the
    /// person's yes, when it is simple and low-exposure (`not_simple`),
    /// suggestions are on, no workflow of that name is there, and it did
    /// not do so in the last day. The person is told in a notice, the log
    /// of what the box did by itself has it, and it waits for their review
    /// (`workflows_to_review`). None: it is not one of those, and goes the
    /// way of every other suggestion, a card with yes and no.
    pub fn workflow_by_itself(&self, person_id: &str, store: &Store, def: &Value, made: &Made) -> Result<Option<WorkflowInfo>> {
        if made.by != "sprite" || !crate::rounds::settings(store).suggests() {
            return Ok(None);
        }
        let last: u64 = store.meta(BY_ITSELF_AT)?.and_then(|t| t.parse().ok()).unwrap_or(0);
        if last > 0 && now() < last + DAY {
            return Ok(None);
        }
        let w = self.workflow_read(store, def)?;
        let all = store.workflows()?;
        if !not_simple(&w, "").is_empty() || all.iter().any(|o| o.name.eq_ignore_ascii_case(&w.name)) {
            return Ok(None);
        }
        self.workflow_keep(store, &all)?;
        let id = new_id("wf");
        store.workflow_propose(&id, &serde_json::to_string(&w)?, made, "")?;
        let _ = store.set_meta(&format!("wf_next:{id}"), "");
        store.workflow_by_itself(&id)?;
        store.set_meta(BY_ITSELF_AT, &now().to_string())?;
        let reason = made.reason.trim_end_matches('.');
        let said = format!("Sprite switched on “{}”, because {reason}; review it under Workflows.", w.name);
        self.tell(person_id, store, "Sprite switched on a workflow", &said, "sprite")?;
        let _ = store.decision_add("switched_on", &format!("Workflow: {}", w.name), &said, &[], "", "", 0);
        self.workflow_info(store, &id)
    }

    /// The workflows somebody other than the person made that the person
    /// has not looked at yet, oldest first: those an assistant wrote,
    /// waiting or on, and those Sprite made.
    pub fn workflows_to_review(&self, store: &Store) -> Result<Vec<WorkflowInfo>> {
        let mut all = store.workflows()?;
        all.retain(|w| w.made_by != "person" && w.reviewed_at == 0);
        Ok(all)
    }

    /// The person has looked at a workflow somebody else made: it is
    /// marked reviewed, and with `off` switched off as well. None: there
    /// is no such workflow.
    pub fn workflow_review(&self, store: &Store, id: &str, off: bool) -> Result<Option<WorkflowInfo>> {
        let Some(before) = store.workflows()?.into_iter().find(|w| w.id == id) else {
            return Ok(None);
        };
        if before.made_by == "person" {
            bail!("you made this one yourself; there is nothing to review");
        }
        if off {
            let change = WorkflowChange {
                enabled: Some(false),
                ..WorkflowChange::default()
            };
            self.workflow_change(store, id, &change)?;
        }
        store.workflow_reviewed(id)?;
        let said = if off {
            "You looked at it and switched it off."
        } else {
            "You marked it reviewed."
        };
        let _ = store.decision_add("review", &format!("Workflow: {}", before.name), said, &[], "", "", 0);
        self.bump();
        self.workflow_info(store, id)
    }

    /// The person adds a workflow themselves: it is on at once.
    pub fn workflow_add(&self, store: &Store, def: &Value) -> Result<WorkflowInfo> {
        let w = self.workflow_read(store, def)?;
        Self::runs_here(store, &w)?;
        self.workflow_keep(store, &store.workflows()?)?;
        let id = new_id("wf");
        store.workflow_put(&id, &serde_json::to_string(&w)?)?;
        self.bump();
        self.workflow_info(store, &id)?.ok_or_else(|| anyhow!("the workflow was not kept"))
    }

    /// Whether this box can run all of the workflow.
    fn runs_here(store: &Store, w: &Workflow) -> Result<()> {
        let needs = w.needs_model();
        if !needs.is_empty() && !crate::model::has(store) {
            bail!(
                "this workflow needs a model, and this box has no model key yet. Add one under Box, Model. It needs it for {}",
                needs.join("; ")
            );
        }
        Ok(())
    }

    /// Switch a workflow on or off, or rewrite it. Runs under way carry
    /// on under the version they started with; switching it off stops them.
    pub fn workflow_change(&self, store: &Store, id: &str, change: &WorkflowChange) -> Result<Option<WorkflowInfo>> {
        let Some(before) = store.workflows()?.into_iter().find(|w| w.id == id) else {
            return Ok(None);
        };
        if let Some(def) = &change.def {
            let w = self.workflow_read(store, def)?;
            Self::runs_here(store, &w)?;
            store.workflow_put(id, &serde_json::to_string(&w)?)?;
        }
        if let Some(enabled) = change.enabled {
            if enabled {
                Self::runs_here(store, &parse(&before.def)?)?;
                // A schedule counts from now, not from when it was last on.
                let _ = store.set_meta(&format!("wf_next:{id}"), "");
            }
            // Saying yes to a workflow written to take another's place.
            if before.waiting && enabled && !before.replaces.is_empty() {
                store.workflow_remove(&before.replaces)?;
            }
            store.workflow_enable(id, enabled)?;
        }
        if change.run == Some(true) {
            let w = parse(&before.def)?;
            if before.waiting || !(before.enabled || change.enabled == Some(true)) {
                bail!("switch it on first");
            }
            if !on_demand(&w) {
                bail!("this one starts when something comes in; there is nothing to run it on");
            }
            if w.start.every.is_none() && store.runs_active()?.iter().any(|(r, _)| r.workflow_id == id) {
                bail!("it is still running");
            }
            // The next pass starts it, like a start the clock brings.
            store.set_meta(&format!("wf_run:{id}"), "1")?;
        }
        if change.enabled == Some(false) {
            for (mut run, data) in store.runs_active()?.into_iter().filter(|(r, _)| r.workflow_id == id) {
                end(&mut run, "stopped", "The workflow was switched off.");
                take_back(store, &data)?;
                store.run_save(&run, &data)?;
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

    /// Ask a plugin's tool for a run and give the run its answer.
    async fn workflow_call(self: Arc<Self>, person_id: String, store: Arc<Store>, call: Call) {
        let result = match tool_of(&self, &call.tool) {
            None if call.tool == MODEL => {
                let ask: Value = serde_json::from_str(&call.input).unwrap_or_default();
                let word = |name: &str| ask[name].as_str().unwrap_or("").to_string();
                let (by, step, run) = (word("by"), word("step"), word("run"));
                let asked = crate::model::Asked {
                    task: &by,
                    step: &step,
                    run: &run,
                };
                self.model_ask(&store, &asked, &word("system"), &word("prompt"), &ask["schema"])
                    .await
                    .map(|answer| answer.to_string())
            }
            None => Err("no plugin on this box has that tool any more".to_string()),
            Some((plugin, action)) => match store.sources().unwrap_or_default().into_iter().find(|s| s.connector == plugin.id && !s.paused) {
                None => Err(format!("{} is not set up, or is paused", plugin.name)),
                Some(source) if action.approval == "some" => {
                    let input: Value = serde_json::from_str(&call.input).unwrap_or_default();
                    match self.action_do(&store, &plugin, &source, &action, &input, "a workflow").await {
                        Ok(crate::sources::Did::Done(answer)) => Ok(answer),
                        Ok(crate::sources::Did::Waiting { id, why }) => {
                            if let Err(e) = self.workflow_waits(&store, &call, &id, &why) {
                                eprintln!("sprited: a workflow could not wait for a yes: {e:#}");
                            }
                            return;
                        }
                        Err(said) => Err(said),
                    }
                }
                Some(source) => self.source_act(&store, &plugin, &source, &action.name, &call.input).await,
            },
        };
        let (hub, run) = (self.clone(), call.run.clone());
        let done = tokio::task::spawn_blocking(move || hub.workflow_called(&person_id, &store, &run, call.started, result)).await;
        if let Ok(Err(e)) = done {
            eprintln!("sprited: a workflow's tool answered, and its run could not carry on: {e:#}");
        }
    }

    /// What a run asked for needs the person's yes: the run waits for it.
    fn workflow_waits(&self, store: &Store, call: &Call, approval: &str, why: &str) -> Result<()> {
        let found = store
            .run(&call.run)?
            .map(|(run, data)| (run, serde_json::from_str::<Data>(&data).unwrap_or_default()));
        let waits = found.filter(|(run, data)| run.ended_at == 0 && data.calling.as_ref().is_some_and(|c| c.started == call.started));
        let Some((mut run, mut data)) = waits else {
            // The run went on or was stopped: nobody needs to say yes any more.
            store.approval_move(approval, "waiting", "declined", "The workflow no longer needs it.")?;
            self.bump();
            return Ok(());
        };
        if let Some(c) = data.calling.as_mut() {
            c.approval = approval.to_string();
        }
        step(
            &mut run,
            &format!("Waits for your yes{}", if why.is_empty() { ".".into() } else { format!(": {why}") }),
        );
        store.run_save(&run, &serde_json::to_string(&data)?)?;
        self.bump();
        Ok(())
    }

    /// A tool a run stopped for has answered.
    fn workflow_called(&self, person_id: &str, store: &Store, run_id: &str, started: u64, result: std::result::Result<String, String>) -> Result<()> {
        let Some((mut run, data)) = store.run(run_id)? else { return Ok(()) };
        if run.ended_at > 0 {
            return Ok(());
        }
        let mut engine = Engine::new(store).with_sources(self);
        let w = engine.def(&run.workflow_id, run.version).ok_or_else(|| anyhow!("its workflow is gone"))?;
        let mut data: Data = serde_json::from_str(&data).unwrap_or_default();
        // Too late: the run went on without it, and may wait for another.
        if data.calling.as_ref().is_none_or(|c| c.started != started) {
            return Ok(());
        }
        engine.called(&w, &mut run, &mut data, result);
        engine.save(&run, &data)?;
        let mut news = self.news.lock().unwrap();
        news.extend(engine.notices.iter().map(|seq| (person_id.to_string(), *seq)));
        drop(news);
        self.bump();
        Ok(())
    }

    /// The person answers a run: yes or no to a question, or one of the
    /// words a message offered.
    pub fn workflow_reply(&self, person_id: &str, store: &Store, run_id: &str, word: &str, picked: &[String]) -> Result<WfRun> {
        let Some((mut run, data)) = store.run(run_id)? else { bail!("no such run") };
        if run.ended_at > 0 {
            bail!("this run has ended");
        }
        let mut engine = Engine::new(store).with_sources(self);
        let w = engine.def(&run.workflow_id, run.version).ok_or_else(|| anyhow!("its workflow is gone"))?;
        let mut data: Data = serde_json::from_str(&data).unwrap_or_default();
        engine.reply(&w, &mut run, &mut data, word.trim().to_lowercase().as_str(), picked)?;
        // Looked up before the run is saved: once it has ended, what it
        // asked is listed without its choices.
        let asked = store
            .notices_all(500)?
            .into_iter()
            .find(|(n, done)| !done && n.run == run.id && !n.choices.is_empty());
        engine.save(&run, &data)?;
        if let Some((n, _)) = asked {
            let names: Vec<&str> = n.picks.iter().filter(|p| picked.contains(&p.id)).map(|p| p.name.as_str()).collect();
            let word = if names.is_empty() { word.trim().to_string() } else { names.join(", ") };
            store.answered_add(&run.id, &n.title, &word, "", false)?;
        }
        // Answered: what the run said before is done with.
        store.notices_done_for(&run.id, false, &engine.notices)?;
        let mut news = self.news.lock().unwrap();
        news.extend(engine.notices.iter().map(|seq| (person_id.to_string(), *seq)));
        drop(news);
        self.bump();
        Ok(run)
    }
}

/// Who made a workflow and when, in one line; for Sprite's own, also
/// why, and the suggestion it came from.
pub fn made_line(info: &WorkflowInfo, zone: &FixedOffset) -> String {
    let day = zone
        .timestamp_opt(info.created_at as i64, 0)
        .single()
        .map(|t| t.format("%-d %B %Y").to_string())
        .unwrap_or_default();
    let mut line = match info.made_by.as_str() {
        "builtin" => format!("Built in, here since {day}"),
        "person" | "" => format!("Made by you on {day}"),
        _ => format!("Made by {} on {day}", info.maker),
    };
    if info.by_itself {
        line.push_str(", and switched on without asking you");
    }
    if !info.reason.is_empty() {
        line.push_str(&format!(", because {}", info.reason.trim_end_matches('.')));
    }
    if !info.suggestion_title.is_empty() {
        line.push_str(&format!("; from the suggestion “{}”", info.suggestion_title));
    }
    line.push('.');
    line
}

/// Whether the person can start a run of this workflow whenever they
/// like: one that starts by a schedule or when switched on needs
/// nothing to start on.
pub fn on_demand(w: &Workflow) -> bool {
    w.start.every.is_some() || w.start.now
}

/// Run everyone's workflows for as long as the box is up: whenever
/// something is written, and every little while for what the clock brings.
pub fn spawn(hub: Arc<Hub>) {
    tokio::spawn(async move {
        let mut feed = hub.feed.subscribe();
        loop {
            feed.borrow_and_update();
            let mut wake = now() + 20;
            for (person_id, store) in hub.open_people() {
                let mut engine = Engine::new(&store).with_sources(&hub);
                if let Err(e) = engine.pass() {
                    eprintln!("sprited: a pass over workflows failed: {e:#}");
                }
                let (notices, changed) = (std::mem::take(&mut engine.notices), engine.changed);
                for call in std::mem::take(&mut engine.calls) {
                    tokio::spawn(hub.clone().workflow_call(person_id.clone(), store.clone(), call));
                }
                if engine.wake > 0 {
                    wake = wake.min(engine.wake);
                }
                drop(engine);
                if let Ok(active) = store.runs_active() {
                    wake = active.iter().map(|(r, _)| r.wake_at).filter(|t| *t > 0).fold(wake, u64::min);
                }
                if changed {
                    hub.bump();
                }
                for notice in notices {
                    crate::push::news(&hub, &person_id, notice).await;
                }
            }
            let waiting: Vec<(String, u64)> = std::mem::take(&mut *hub.news.lock().unwrap());
            for (person_id, notice) in waiting {
                crate::push::news(&hub, &person_id, notice).await;
            }
            let pause = Duration::from_secs(wake.saturating_sub(now()).clamp(1, 20));
            tokio::select! {
                _ = feed.changed() => {}
                _ = tokio::time::sleep(pause) => {}
            }
        }
    });
}

/// A run that was stopped needs no yes any more to what it asked for.
fn take_back(store: &Store, data: &str) -> Result<()> {
    let data: Data = serde_json::from_str(data).unwrap_or_default();
    if let Some(c) = data.calling.filter(|c| !c.approval.is_empty()) {
        store.approval_move(&c.approval, "waiting", "declined", "The workflow was switched off.")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A box with a workflow that has the model read a mail, then waits
    /// for a payment; and the mail has come in.
    fn waiting() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("p.db"), &[7; 32], true).unwrap();
        store.set_meta("model_key", "a-key").unwrap();
        store.set_meta("workflow_seq", "0").unwrap();
        let def = json!({ "name": "Paid?", "events": { "mail": { "item": "email" }, "money": { "item": "transaction" } },
            "start": { "on": ["mail"] }, "capture": { "who": { "extract": "who it is from" } }, "initial": "WAIT", "states": {
                "WAIT": { "on": [{ "event": "money", "target": "DONE" }], "stale": { "after": "30d", "target": "DONE" } },
                "DONE": { "final": true } } });
        store.workflow_put("wf", &def.to_string()).unwrap();
        store.workflow_enable("wf", true).unwrap();
        store.item_put("src", "", "email", "m1", now(), "A bill", "", "{}").unwrap();
        (dir, store)
    }

    fn pass(store: &Store, later: u64) -> Vec<Call> {
        let mut engine = Engine::new(store);
        engine.now += later;
        engine.pass().unwrap();
        engine.calls
    }

    fn answer(store: &Store, result: std::result::Result<String, String>) {
        let (mut run, data) = store.runs_active().unwrap().remove(0);
        let mut data: Data = serde_json::from_str(&data).unwrap();
        let mut engine = Engine::new(store);
        let w = engine.def(&run.workflow_id, run.version).unwrap();
        engine.called(&w, &mut run, &mut data, result);
        engine.save(&run, &data).unwrap();
    }

    #[test]
    fn what_comes_in_while_a_run_waits_for_an_answer_reaches_it_after() {
        let (_dir, store) = waiting();
        assert_eq!(pass(&store, 0).len(), 1);
        store.item_put("src", "", "transaction", "t1", now(), "Paid", "", "{}").unwrap();
        pass(&store, 0);
        assert_eq!(store.runs_active().unwrap()[0].0.state, "", "it waits for the model");
        answer(&store, Ok(r#"{"who":"Water"}"#.into()));
        assert_eq!(store.runs_active().unwrap()[0].0.state, "WAIT");
        pass(&store, 0);
        let run = &store.runs_of("wf", 5).unwrap()[0];
        assert!(run.ended_at > 0 && run.outcome == "done", "{run:?}");
    }

    #[test]
    fn an_item_is_read_later_when_the_model_was_out_of_reach() {
        let (_dir, store) = waiting();
        assert_eq!(pass(&store, 0).len(), 1);
        answer(&store, Err("the model's service is busy or down for now".into()));
        assert!(pass(&store, 0).is_empty(), "not at once");
        assert_eq!(pass(&store, READ_AGAIN_SECS + 5).len(), 1);
        answer(&store, Ok(r#"{"who":"Water"}"#.into()));
        assert_eq!(store.runs_active().unwrap()[0].0.vars["who"], "Water");
    }

    #[test]
    fn a_run_waits_for_the_persons_yes_and_hears_the_answer() {
        for (state, result, said) in [
            ("done", "{}", "Used home light."),
            ("declined", "", "Could not use home light: you said no"),
            ("", "", "Could not use home light: you did not answer in time"),
        ] {
            let (_dir, store) = waiting();
            pass(&store, 0);
            answer(&store, Ok(r#"{"who":"Water"}"#.into()));
            store.approval_add("ask_1", "src", "light", "{}", "a workflow").unwrap();
            let (run, data) = store.runs_active().unwrap().remove(0);
            let mut data: Data = serde_json::from_str(&data).unwrap();
            data.calling = Some(Calling {
                tool: "home.light".into(),
                started: now(),
                approval: "ask_1".into(),
                ..Calling::default()
            });
            store.run_save(&run, &serde_json::to_string(&data).unwrap()).unwrap();
            // Longer than a tool may take, the person may still think about it.
            pass(&store, CALL_SECS + 60);
            assert_eq!(store.runs_active().unwrap()[0].0.steps.len(), run.steps.len());
            if state.is_empty() {
                pass(&store, YES_SECS + 60);
                assert_eq!(store.approval("ask_1").unwrap().unwrap().state, "declined");
            } else {
                store.approval_move("ask_1", "waiting", state, result).unwrap();
                pass(&store, 0);
            }
            assert_eq!(store.runs_of("wf", 1).unwrap()[0].steps.last().unwrap().text, said);
        }
    }

    #[test]
    fn a_question_that_would_go_the_same_way_again_ends_it() {
        let (_dir, store) = waiting();
        pass(&store, 0);
        answer(&store, Err("the model declined to answer this".into()));
        assert!(store.runs_active().unwrap().is_empty());
    }
}
