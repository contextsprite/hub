//! The definition of a workflow, and what makes one valid.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cond::{Cond, Fields, TIME_FIELDS};
use crate::time::{Every, Moment, add, parse_moment, seconds, span};

pub const MAX_STATES: usize = 40;
pub const MAX_THINK: usize = 2;
pub const POLL_FLOOR_SECS: u64 = 300;
pub const ASK_WITHIN: &str = "30m";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub name: String,
    /// The inputs the workflow names, to start on and to wait for.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub events: IndexMap<String, Event>,
    pub start: Start,
    /// Variables read when a run starts.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub capture: IndexMap<String, Capture>,
    /// What the workflow reads when a `read` action asks: items a source
    /// brought in, or a tool of a plugin that only reads. By name.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub connections: IndexMap<String, Connection>,
    /// Texts to lay out what was read, by name. `{name}` stands for a
    /// variable; `{#list}…{/list}` repeats for each thing a connection
    /// read, and `{^list}…{/list}` shows when it read none.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub templates: IndexMap<String, String>,
    /// Parts of a card that is a page, by name: a heading and one line
    /// for each thing a connection read. `show` lists the ones it wants.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub sections: IndexMap<String, Section>,
    pub initial: String,
    pub states: IndexMap<String, State>,
}

/// A part of a card: a heading, and a line for each thing in a list.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub title: String,
    /// The list it has a line for each of: a connection's name, or a
    /// list in a tool's answer such as `weather.days`.
    pub from: String,
    /// What stands in front of a line, such as "{time}".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<String>,
    /// The line itself, such as "{title}".
    pub row: String,
    /// A smaller line under it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What stands at the end, such as "€{amount}".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub figure: Option<String>,
    /// What to say when the list is empty. Without it the part is left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty: Option<String>,
}

/// Something a workflow reads. Exactly one of `items` and `tool`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    /// The kind of item, as its source names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<String>,
    /// What must hold for an item's fields.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_: Option<Cond>,
    /// Items dated from here on: `now`, `today` or `tomorrow` (the start
    /// of the day), each with ` + 3d` or ` - 12h` if wanted, or a moment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Items dated before here, written the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// At most this many; 20 unless said, never over 50.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// A moment: the items dated nearest to it come first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near: Option<String>,
    /// A tool of a plugin that only reads, as `plugin.tool`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Fields>,
    /// The workflow does without it on a box that does not have the plugin,
    /// or on which nothing brings in such items. Reading a tool then leaves
    /// only `name.error`, and reading items finds none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// An input: an item a source brings in, a word the person replies with,
/// or the clock. Exactly one of `item`, `reply` and `time`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    /// The kind of item, as its source names it: `email`, `location`, …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// A word the person answers with, such as `done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// A condition on the clock; the event happens when it becomes true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<Cond>,
    /// What must hold for the item's fields.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_: Option<Cond>,
    /// A question for the model about the item, answered yes or no.
    /// Needs a model on the box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge: Option<String>,
    /// A length of time, for an item with a time of its own such as a
    /// calendar event: the event happens that long before the item's
    /// time, not when the item is brought in. Only to start a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead: Option<String>,
}

/// How a run starts. Exactly one of `on`, `at`, `every` and `now`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<Every>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub now: bool,
    /// `each`: a run for everything that starts it (the default).
    /// `single`: nothing starts it while a run is under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Checked on the captured variables; a run that fails it never starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require: Option<Cond>,
    /// How long ago an item may be dated and still start a run, such as
    /// `3d`; an hour unless said. For a workflow that only keeps what it
    /// reads: one that tells the person would tell them old news.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh: Option<String>,
    /// Connections of items shown to the model beside the item that
    /// starts the run, so it can say which of them the item is about.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
    /// The most characters of the starting item's text the model is
    /// shown, for a workflow that needs only its beginning; all of it
    /// unless said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_most: Option<u32>,
}

/// The longest `start.fresh` may be.
pub const MOST_FRESH_SECS: u64 = 7 * 86_400;

/// Where a variable comes from. One of: `field` of the starting item,
/// `pattern` found in a field, `from` another variable plus `add`, or
/// `extract` by the model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// A pattern; its first group, or all of what it found, is the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add: Option<String>,
    /// What to read out of the item, in words. Needs a model on the box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract: Option<String>,
    /// For `extract`: `text`, `number`, `date` or `choice`.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Done on entering the state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry: Vec<Action>,
    /// Exits on an event.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<OnEvent>,
    /// Timers: things done, or exits taken, if the run is still here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<After>,
    /// Give up: where the run goes if it is still here after this long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<Stale>,
    /// Branches taken at once on entering; the last has no `if`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always: Vec<Branch>,
    /// Exits on the run's variables and the clock, looked at whenever
    /// either changes; the first that holds is taken.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<Check>,
    /// The state asks a tool of a plugin every so often and saves the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll: Option<Poll>,
    /// The state asks the person and waits for yes or no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    /// The state asks the model. Needs a model on the box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub think: Option<Think>,
    /// The run ends here.
    #[serde(default, rename = "final", skip_serializing_if = "std::ops::Not::not")]
    pub final_: bool,
}

/// A map on a card: the line of a route, and marks along it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapSpec {
    /// The route's line, encoded, usually a variable such as `{route.line}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    /// How finely the line is encoded; 7 if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision: Option<String>,
    /// What to call the line's two ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Variables that hold places to mark: `name` for one with `name.lat`
    /// and `name.lon`, or a list `name.0.lat`, `name.1.lat` and so on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<String>,
}

/// One thing done. Exactly one of `tell`, `note`, `show`, `hide`, `set`, `snooze`, `call`, `read`, `record`, `done`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    /// Tell the person: a notice on their devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tell: Option<String>,
    /// With `tell`: a longer text under the first line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// With `tell`: reply words offered as buttons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// With `tell`: the person can pick one or more of what this
    /// connection read. The reply event `picked` follows, and what they
    /// picked is kept as `picked.count` and `picked.0.field`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<String>,
    /// Keep a note, under this title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Set variables: a value, or `{"from": variable, "add": "14d"}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<IndexMap<String, Value>>,
    /// Put this state's pending timers off by this long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze: Option<String>,
    /// Call a tool of a plugin, as `plugin.tool`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Fields>,
    /// With `call`: keep the answer as variables `name.field`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<String>,
    /// Read these connections now; each is kept under its own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<Vec<String>>,
    /// With `tell`, `note` or `show`: the text is this template, filled in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Show a card on the person's dashboard, under this name. A workflow
    /// has one card: showing again replaces it. Takes `text` or
    /// `template`, and `choices`, as `tell` does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
    /// With `show`: the card's main line, such as "Leave in 13 minutes".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headline: Option<String>,
    /// With `show`: a map on the card. With `tell`: a map in the notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<MapSpec>,
    /// With `tell`: a picture in the notice, as the id of a photo kept on
    /// the box, usually a variable such as `{shot.picture}`. The notice
    /// goes out without one when it comes out empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    /// With `show`: when the card goes away by itself; a length of time
    /// from now, or a moment. Without it the card stays until replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// With `show`: the card is about something that needs the person now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
    /// Take this workflow's card off the dashboard.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide: bool,
    /// With `show`: the card is a page made of these sections, in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<String>>,
    /// With `show` and `sections`: after them, the sections that the
    /// person's connected sources bring, such as a bank's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_sources: bool,
    /// Keep a record of this kind on the box, such as `bill`. Records
    /// are items: connections read them, and a new one can start a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    /// Mark one of the person's own things done, a reminder, a chore or
    /// a task: its id, such as "{id}" captured from the item that
    /// started the run. One that repeats comes due again by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<String>,
    /// With `record`: one record for each thing in this list, a
    /// connection's or `picked`; `{each.field}` stands for its fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub each: Option<String>,
    /// With `record`: what makes it this record and not another, such as
    /// "{reference}". Recording the same key again adds to that record:
    /// fields given are replaced, the others stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// With `record`: its one line in a list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// With `record`: its fields. One that comes out empty is left as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Fields>,
    /// With `record`: the moment it is about, such as when a bill is due;
    /// a connection's `from` and `until` go by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnEvent {
    pub event: String,
    /// On the item's fields, with the run's variables for `{name}`.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_: Option<Cond>,
    /// On the run's variables.
    #[serde(default, rename = "if", skip_serializing_if = "Option::is_none")]
    pub if_: Option<Cond>,
    /// Variables to take from the item: name to field.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub capture: IndexMap<String, String>,
    #[serde(default, rename = "do", skip_serializing_if = "Vec::is_empty")]
    pub do_: Vec<Action>,
    /// Where the run goes; without it the run stays and only `do` happens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// When a timer fires: a length of time after entering the state, a
/// moment, or a length of time before a moment kept in a variable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Delay {
    Text(String),
    Before { before: String, by: String },
}

impl Delay {
    pub fn check(&self) -> Result<(), String> {
        match self {
            Delay::Before { by, .. } => span(by).map(|_| ()),
            Delay::Text(t) if t.starts_with("20") && t.contains('-') => Ok(()),
            Delay::Text(t) => span(t).map(|_| ()),
        }
    }

    /// The moment it fires for a run that entered the state at `entered`.
    pub fn at(&self, entered: &Moment, vars: &Fields) -> Option<Moment> {
        match self {
            Delay::Before { before, by } => {
                let base = parse_moment(&crate::cond::show(vars.get(before)?), entered)?;
                add(base, by, -1).ok()
            }
            Delay::Text(t) if t.starts_with("20") && t.contains('-') => parse_moment(t, entered),
            Delay::Text(t) => add(*entered, t, 1).ok(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct After {
    pub delay: Delay,
    #[serde(default, rename = "do", skip_serializing_if = "Vec::is_empty")]
    pub do_: Vec<Action>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<Repeat>,
}

/// Fire again: every so long, the gap growing by `factor` up to `max`,
/// at most `times` times or for `for` in all.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repeat {
    pub every: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factor: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times: Option<u32>,
    #[serde(default, rename = "for", skip_serializing_if = "Option::is_none")]
    pub for_: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stale {
    pub after: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Branch {
    #[serde(default, rename = "if", skip_serializing_if = "Option::is_none")]
    pub if_: Option<Cond>,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    #[serde(rename = "if")]
    pub if_: Cond,
    #[serde(default, rename = "do", skip_serializing_if = "Vec::is_empty")]
    pub do_: Vec<Action>,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Poll {
    /// A tool of a plugin that only reads, as `plugin.tool`.
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Fields>,
    /// How often; no more often than every 5 minutes. Default 15m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
    /// The answer is kept as variables `name.field`.
    pub save: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    pub question: String,
    /// What they need to see to answer, such as the mail that would go out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub yes: String,
    pub no: String,
    /// How long to wait for an answer. Default 30m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    pub no_answer: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Think {
    pub question: String,
    /// Exactly what is sent to the model: names of variables, and `item`
    /// for the item that started the run. Nothing else leaves the box.
    #[serde(default)]
    pub send: Vec<String>,
    /// The answers the model may give, each leading to a state.
    pub choices: IndexMap<String, String>,
    /// Where the run goes when the model is not sure enough.
    pub unclear: String,
    /// Why this cannot be a plain check.
    pub why: String,
    /// How sure the model must be, 0.6 to 0.99. Default 0.8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// Keep the model's reason in this variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<String>,
}

/// What the box has, for checking a workflow against it.
pub trait Catalog {
    /// The fields of a kind of item, or None if no source brings it in.
    fn fields(&self, kind: &str) -> Option<Vec<String>>;
    /// Whether the tool exists, and if so whether it changes anything
    /// outside the box (`Some(true)`) or only reads (`Some(false)`).
    fn tool(&self, name: &str) -> Option<bool>;
    /// Whether a workflow on the box keeps records of this kind.
    fn records(&self, _kind: &str) -> bool {
        false
    }
    /// Whether it is a kind the person writes themselves, such as a
    /// reminder. A connection can read those; they start nothing.
    fn own(&self, _kind: &str) -> bool {
        false
    }
}

/// A catalog that knows nothing: any kind and any tool passes, and every
/// tool is taken to change things.
pub struct Anything;

impl Catalog for Anything {
    fn fields(&self, _: &str) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn tool(&self, _: &str) -> Option<bool> {
        Some(true)
    }
}

fn word(s: &str) -> bool {
    !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl Workflow {
    /// Every state a state can lead to, with a word on how.
    pub fn exits(&self, name: &str) -> Vec<(&'static str, &str)> {
        let Some(s) = self.states.get(name) else { return Vec::new() };
        let mut out: Vec<(&'static str, &str)> = Vec::new();
        out.extend(s.always.iter().map(|b| ("always", b.target.as_str())));
        out.extend(s.on.iter().filter_map(|t| t.target.as_deref().map(|x| ("on", x))));
        out.extend(s.after.iter().filter_map(|t| t.target.as_deref().map(|x| ("after", x))));
        out.extend(s.checks.iter().map(|c| ("check", c.target.as_str())));
        if let Some(a) = &s.ask {
            out.extend([("yes", a.yes.as_str()), ("no", a.no.as_str()), ("no_answer", a.no_answer.as_str())]);
        }
        if let Some(t) = &s.think {
            out.extend(t.choices.values().map(|x| ("think", x.as_str())));
            out.push(("unclear", t.unclear.as_str()));
        }
        if let Some(st) = &s.stale {
            out.push(("stale", st.target.as_str()));
        }
        out
    }

    /// What in the workflow needs a model on the box, in words; empty
    /// when plain code runs all of it.
    pub fn needs_model(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, c) in &self.capture {
            if c.extract.is_some() {
                out.push(format!("reading “{}” out of what starts it", crate::cond::var_words(name)));
            }
        }
        for (name, e) in &self.events {
            if let Some(q) = &e.judge {
                out.push(format!("checking {}: “{q}”", name.to_lowercase()));
            }
        }
        for s in self.states.values() {
            if let Some(t) = &s.think {
                out.push(format!("deciding: “{}”", t.question));
            }
        }
        out
    }

    /// The tools of plugins the workflow uses, each once.
    pub fn tools(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for s in self.states.values() {
            let lists = [&s.entry]
                .into_iter()
                .chain(s.on.iter().map(|t| &t.do_))
                .chain(s.after.iter().map(|t| &t.do_))
                .chain(s.checks.iter().map(|c| &c.do_));
            let called = lists.flat_map(|l| l.iter()).filter_map(|a| a.call.clone());
            for tool in called.chain(s.poll.iter().map(|p| p.tool.clone())) {
                if !out.contains(&tool) {
                    out.push(tool);
                }
            }
        }
        for tool in self.connections.values().filter_map(|c| c.tool.clone()) {
            if !out.contains(&tool) {
                out.push(tool);
            }
        }
        out
    }

    /// Put an approval gate in front of every state that changes
    /// something outside the box and is not already behind one.
    pub fn add_gates(&mut self, catalog: &dyn Catalog) {
        let acting: Vec<String> = self
            .states
            .iter()
            .filter(|(_, s)| s.entry.iter().any(|a| a.call.as_deref().is_some_and(|t| catalog.tool(t) == Some(true))))
            .map(|(n, _)| n.clone())
            .collect();
        for name in acting {
            let gated = self.states.iter().all(|(from, s)| {
                let leads = self.exits(from).iter().any(|(_, t)| *t == name);
                !leads
                    || s.ask
                        .as_ref()
                        .is_some_and(|a| a.yes == name && self.exits(from).iter().filter(|(_, t)| *t == name).count() == 1)
            }) && self.initial != name;
            if gated {
                continue;
            }
            let gate = format!("ASK_{name}");
            let what: Vec<String> = self.states[&name].entry.iter().filter_map(crate::words::action_short).collect();
            let end = self
                .states
                .iter()
                .find(|(_, s)| s.final_)
                .map(|(n, _)| n.clone())
                .unwrap_or_else(|| "END".into());
            for s in self.states.values_mut() {
                let swap = |t: &mut String| {
                    if *t == name {
                        *t = gate.clone()
                    }
                };
                s.always.iter_mut().for_each(|b| swap(&mut b.target));
                s.on.iter_mut().filter_map(|t| t.target.as_mut()).for_each(swap);
                s.after.iter_mut().filter_map(|t| t.target.as_mut()).for_each(swap);
                s.checks.iter_mut().for_each(|c| swap(&mut c.target));
                if let Some(a) = &mut s.ask {
                    swap(&mut a.no);
                    swap(&mut a.no_answer);
                }
                if let Some(t) = &mut s.think {
                    t.choices.values_mut().for_each(swap);
                    swap(&mut t.unclear);
                }
                if let Some(st) = &mut s.stale {
                    swap(&mut st.target);
                }
            }
            if self.initial == name {
                self.initial = gate.clone();
            }
            self.states.entry(end.clone()).or_insert_with(|| State {
                final_: true,
                ..Default::default()
            });
            self.states.insert(
                gate,
                State {
                    ask: Some(Ask {
                        question: format!("OK to {}?", what.join(" and ")),
                        text: None,
                        yes: name.clone(),
                        no: end.clone(),
                        within: None,
                        no_answer: end,
                    }),
                    ..Default::default()
                },
            );
        }
    }

    /// The kinds of record the workflow keeps, each once.
    pub fn records(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for s in self.states.values() {
            let lists = [&s.entry]
                .into_iter()
                .chain(s.on.iter().map(|t| &t.do_))
                .chain(s.after.iter().map(|t| &t.do_))
                .chain(s.checks.iter().map(|c| &c.do_));
            for kind in lists.flat_map(|l| l.iter()).filter_map(|a| a.record.clone()) {
                if !out.contains(&kind) {
                    out.push(kind);
                }
            }
        }
        out
    }

    /// Whether the box has items of this kind: a source brings them in,
    /// or a workflow keeps them as records.
    fn known(&self, kind: &str, catalog: &dyn Catalog) -> bool {
        catalog.fields(kind).is_some() || catalog.records(kind) || self.records().iter().any(|k| k == kind)
    }

    /// Everything wrong with the workflow; empty when it can run.
    pub fn problems(&self, catalog: &dyn Catalog) -> Vec<String> {
        let mut out = Vec::new();
        for (name, c) in &self.connections {
            let at = format!("connection {name}");
            if !word(name) {
                out.push(format!("{at}: a connection's name is a word; what it reads is kept under it"));
            }
            match (&c.items, &c.tool) {
                (Some(kind), None) => {
                    if !c.optional && !self.known(kind, catalog) && !catalog.own(kind) {
                        out.push(format!(
                            "{at}: no source on this box brings in \"{kind}\", and no workflow keeps it as a record"
                        ));
                    }
                    if c.args.is_some() {
                        out.push(format!("{at}: args go with a tool"));
                    }
                    if c.limit.is_some_and(|n| n == 0 || n > 50) {
                        out.push(format!("{at}: limit is 1 to 50"));
                    }
                    for (which, text) in [("from", &c.from), ("until", &c.until)] {
                        if text
                            .as_deref()
                            .is_some_and(|t| !t.contains('{') && crate::time::day_moment(t, &Moment::default()).is_none())
                        {
                            out.push(format!("{at}: {which} is now, today or tomorrow, with + 3d or - 12h if wanted, or a moment"));
                        }
                    }
                }
                (None, Some(tool)) => {
                    match catalog.tool(tool) {
                        None if c.optional => {}
                        None => out.push(format!("{at}: no plugin on this box has the tool \"{tool}\"")),
                        Some(true) => out.push(format!("{at}: \"{tool}\" changes things; a connection only reads")),
                        Some(false) => {}
                    }
                    if c.where_.is_some() || c.from.is_some() || c.until.is_some() || c.limit.is_some() || c.near.is_some() {
                        out.push(format!("{at}: where, from, until, limit and near go with items"));
                    }
                }
                _ => out.push(format!("{at}: a connection reads either items or a tool")),
            }
        }
        for (name, s) in &self.sections {
            let at = format!("section {name}");
            if !word(name) {
                out.push(format!("{at}: a section's name is a word"));
            }
            if s.title.trim().is_empty() || s.row.trim().is_empty() {
                out.push(format!("{at}: a section has a title and a row"));
            }
            let list = s.from.split('.').next().unwrap_or_default();
            if !self.connections.contains_key(list) {
                out.push(format!(
                    "{at}: from names a connection, or a list in what one read; there is no connection \"{list}\""
                ));
            }
        }
        for (name, text) in &self.templates {
            if !word(name) {
                out.push(format!("template {name}: a template's name is a word"));
            }
            if text.len() > 8000 {
                out.push(format!("template {name}: keep a template under 8000 characters"));
            }
            if let Err(e) = crate::cond::render_check(text) {
                out.push(format!("template {name}: {e}"));
            }
        }
        if self.name.trim().is_empty() || self.name.len() > 80 {
            out.push("name: give the workflow a short name".into());
        }
        if self.states.is_empty() || self.states.len() > MAX_STATES {
            out.push(format!("states: a workflow has 1 to {MAX_STATES} states"));
        }
        if !self.states.contains_key(&self.initial) {
            out.push(format!("initial: there is no state \"{}\"", self.initial));
        }
        // Events.
        for (name, e) in &self.events {
            let at = format!("event {name}");
            if !word(name) {
                out.push(format!("{at}: an event's name is letters, digits and _"));
            }
            match (&e.item, &e.reply, &e.time) {
                (Some(kind), None, None) => match catalog.fields(kind).or_else(|| self.known(kind, catalog).then(Vec::new)) {
                    None => out.push(format!("{at}: no source on this box brings in \"{kind}\"")),
                    Some(fields) => {
                        let mut allowed: Vec<&str> = fields.iter().map(String::as_str).collect();
                        allowed.extend(TIME_FIELDS);
                        let known = (!fields.is_empty()).then_some(allowed.as_slice());
                        if let Some(c) = &e.where_ {
                            c.problems(known, &format!("{at} where"), &mut out);
                        }
                    }
                },
                (None, Some(reply), None) => {
                    if e.ahead.is_some() {
                        out.push(format!("{at}: only an item can be ahead"));
                    }
                    if !word(reply) || reply.chars().any(|c| c.is_ascii_uppercase()) {
                        out.push(format!("{at}: a reply is one lower-case word, such as done"));
                    }
                    if e.where_.is_some() || e.judge.is_some() {
                        out.push(format!("{at}: a reply has no where or judge"));
                    }
                }
                (None, None, Some(c)) => {
                    if e.ahead.is_some() {
                        out.push(format!("{at}: only an item can be ahead"));
                    }
                    c.problems(Some(&TIME_FIELDS), &format!("{at} time"), &mut out);
                    if e.where_.is_some() || e.judge.is_some() {
                        out.push(format!("{at}: a time event has no where or judge"));
                    }
                }
                _ => out.push(format!("{at}: give exactly one of item, reply and time")),
            }
            if let Some(ahead) = &e.ahead {
                if let Err(e) = crate::time::seconds(ahead) {
                    out.push(format!("{at} ahead: {e}"));
                }
                if e.judge.is_some() {
                    out.push(format!("{at}: an event that is ahead has no judge"));
                }
                if !self.start.on.contains(name) || self.states.values().any(|s| s.on.iter().any(|t| &t.event == name)) {
                    out.push(format!("{at}: an event that is ahead only starts a run; name it in start.on and nowhere else"));
                }
            }
        }
        // Start.
        let st = &self.start;
        let ways = [!st.on.is_empty(), st.at.is_some(), st.every.is_some(), st.now].iter().filter(|x| **x).count();
        if ways != 1 {
            out.push("start: give exactly one of on, at, every and now".into());
        }
        for name in &st.on {
            match self.events.get(name) {
                None => out.push(format!("start: there is no event \"{name}\"")),
                Some(e) if e.reply.is_some() => out.push(format!("start: a reply ({name}) cannot start a run; replies answer a run that is under way")),
                _ => {}
            }
        }
        if let Some(e) = &st.every
            && let Err(e) = e.check()
        {
            out.push(format!("start every: {e}"));
        }
        if let Some(at) = &st.at
            && (!at.contains(':') || crate::time::parse_moment(at, &chrono::DateTime::UNIX_EPOCH.fixed_offset()).is_none())
        {
            // Without a zone it is the person's own.
            out.push("start at: write a day and a time, such as 2027-01-05T09:00:00 for the person's own time, or 2027-01-05T09:00:00+01:00".into());
        }
        if st.mode.as_deref().is_some_and(|m| m != "each" && m != "single") {
            out.push("start mode: each or single".into());
        }
        if let Some(c) = &st.require {
            c.problems(None, "start require", &mut out);
        }
        if st.text_most.is_some_and(|n| !(200..=20_000).contains(&n)) {
            out.push("start text_most: from 200 to 20000 characters".into());
        }
        if let Some(fresh) = &st.fresh {
            match crate::time::seconds(fresh) {
                Ok(secs) if (1..=MOST_FRESH_SECS).contains(&secs) => {}
                Ok(_) => out.push("start fresh: at most 7d".into()),
                Err(e) => out.push(format!("start fresh: {e}")),
            }
            if st.on.is_empty() {
                out.push("start fresh: only for a workflow that starts on an item".into());
            }
        }
        for name in &st.with {
            match self.connections.get(name) {
                None => out.push(format!("start with: there is no connection \"{name}\"")),
                Some(c) if c.items.is_none() => out.push(format!("start with: {name} must be a connection of items, not a tool")),
                _ => {}
            }
        }
        if !st.with.is_empty()
            && !self.capture.values().any(|c| c.extract.is_some())
            && !st.on.iter().filter_map(|n| self.events.get(n)).any(|e| e.judge.is_some())
        {
            out.push("start with: only the model is shown these, so give a capture with `extract` or an event with `judge`".into());
        }
        // Capture.
        for (name, c) in &self.capture {
            let at = format!("capture {name}");
            if !word(name) {
                out.push(format!("{at}: a variable's name is letters, digits and _"));
            }
            let ways = [
                c.field.is_some() && c.pattern.is_none(),
                c.pattern.is_some(),
                c.from.is_some(),
                c.extract.is_some(),
            ]
            .iter()
            .filter(|x| **x)
            .count();
            if ways != 1 {
                out.push(format!("{at}: give one of field, pattern (with field), from (with add), or extract"));
            }
            if c.pattern.is_some() && c.field.is_none() {
                out.push(format!("{at}: pattern needs the field to look in"));
            }
            if let Some(p) = &c.pattern
                && let Err(e) = regex::Regex::new(p)
            {
                out.push(format!("{at}: bad pattern: {e}"));
            }
            if c.from.is_some() != c.add.is_some() {
                out.push(format!("{at}: from and add go together"));
            }
            if let Some(a) = &c.add
                && let Err(e) = span(a.trim_start_matches('-'))
            {
                out.push(format!("{at}: {e}"));
            }
            if c.extract.is_some() {
                let t = c.type_.as_deref().unwrap_or("text");
                if !["text", "number", "date", "choice"].contains(&t) {
                    out.push(format!("{at}: type is text, number, date or choice"));
                }
                if t == "choice" && c.choices.len() < 2 {
                    out.push(format!("{at}: a choice needs its choices"));
                }
            }
        }
        if (!self.capture.is_empty() || st.require.is_some()) && st.on.is_empty() && self.capture.values().any(|c| c.field.is_some() || c.extract.is_some()) {
            out.push("capture: only a run started by an event has an item to read from".into());
        }
        // States.
        let target = |out: &mut Vec<String>, at: &str, from: &str, t: &str| {
            if !self.states.contains_key(t) {
                out.push(format!("{at}: there is no state \"{t}\""));
            } else if t == from {
                out.push(format!(
                    "{at}: a state cannot lead back into itself; leave out the target to stay, or use snooze to put its timers off"
                ));
            }
        };
        let mut thinks = 0;
        for (name, s) in &self.states {
            let at = format!("state {name}");
            if !word(name) {
                out.push(format!("{at}: a state's name is letters, digits and _"));
            }
            let exits = self.exits(name);
            if s.final_ {
                if !exits.is_empty() || s.poll.is_some() {
                    out.push(format!("{at}: a final state has no exits"));
                }
            } else if exits.is_empty() {
                out.push(format!("{at}: nothing leads out of it; give it an exit, a stale, or mark it final"));
            }
            for (how, t) in &exits {
                target(&mut out, &format!("{at} {how}"), name, t);
            }
            if [s.poll.is_some(), s.ask.is_some(), s.think.is_some(), !s.always.is_empty()]
                .iter()
                .filter(|x| **x)
                .count()
                > 1
            {
                out.push(format!("{at}: a state is one of poll, ask, think or always"));
            }
            if (s.ask.is_some() || s.think.is_some() || !s.always.is_empty())
                && (!s.on.is_empty() || !s.after.is_empty() || !s.checks.is_empty() || s.stale.is_some())
            {
                // What comes in may settle a question before it is answered:
                // money that arrives while a reminder waits for a yes.
                let came_in = |t: &OnEvent| self.events.get(&t.event).is_some_and(|e| e.item.is_some()) && t.target.is_some();
                let settled = s.ask.is_some() && s.on.iter().all(came_in) && s.after.is_empty() && s.checks.is_empty() && s.stale.is_none();
                if !settled {
                    out.push(format!(
                        "{at}: an ask, think or always state has no other exits or timers; an ask may have an `on` for an item that settles it"
                    ));
                }
            }
            for a in &s.entry {
                self.action_problems(a, &format!("{at} entry"), true, catalog, &mut out);
            }
            for t in &s.on {
                let at = format!("{at} on {}", t.event);
                match self.events.get(&t.event) {
                    None => out.push(format!("{at}: there is no such event")),
                    Some(e) => {
                        if let Some(c) = &t.where_ {
                            let fields = e.item.as_deref().and_then(|k| catalog.fields(k)).unwrap_or_default();
                            let mut allowed: Vec<&str> = fields.iter().map(String::as_str).collect();
                            allowed.extend(TIME_FIELDS);
                            c.problems((!fields.is_empty()).then_some(allowed.as_slice()), &format!("{at} where"), &mut out);
                            if e.item.is_none() {
                                out.push(format!("{at}: only an item has fields for where"));
                            }
                        }
                    }
                }
                if let Some(c) = &t.if_ {
                    c.problems(None, &format!("{at} if"), &mut out);
                }
                if t.target.is_none() && t.do_.is_empty() && t.capture.is_empty() {
                    out.push(format!("{at}: it neither goes anywhere nor does anything"));
                }
                for a in &t.do_ {
                    self.action_problems(a, &at, false, catalog, &mut out);
                }
            }
            for t in &s.after {
                if let Err(e) = t.delay.check() {
                    out.push(format!("{at} after: {e}"));
                }
                if t.target.is_none() && t.do_.is_empty() {
                    out.push(format!("{at} after: it neither goes anywhere nor does anything"));
                }
                if let Some(r) = &t.repeat {
                    if t.target.is_some() {
                        out.push(format!("{at} after: a timer that leaves the state cannot repeat"));
                    }
                    if seconds(&r.every).is_ok_and(|s| s < 60) || span(&r.every).is_err() {
                        out.push(format!("{at} after: repeat every is a length of time, a minute or more"));
                    }
                    if r.factor.is_some_and(|f| !(1.0..=10.0).contains(&f)) {
                        out.push(format!("{at} after: repeat factor is 1 to 10"));
                    }
                    for x in [&r.max, &r.for_].into_iter().flatten() {
                        if let Err(e) = span(x) {
                            out.push(format!("{at} after: {e}"));
                        }
                    }
                    if r.times.is_none() && r.for_.is_none() && s.stale.is_none() {
                        out.push(format!("{at} after: a repeat needs an end: times, for, or a stale on the state"));
                    }
                }
                for a in &t.do_ {
                    self.action_problems(a, &format!("{at} after"), false, catalog, &mut out);
                }
            }
            if let Some(st) = &s.stale
                && let Err(e) = span(&st.after)
            {
                out.push(format!("{at} stale: {e}"));
            }
            if let Some((last, rest)) = s.always.split_last() {
                if last.if_.is_some() || rest.iter().any(|b| b.if_.is_none()) {
                    out.push(format!("{at} always: every branch but the last has an if, and the last has none"));
                }
                for b in rest {
                    if let Some(c) = &b.if_ {
                        c.problems(None, &format!("{at} always"), &mut out);
                    }
                }
            }
            for c in &s.checks {
                c.if_.problems(None, &format!("{at} checks"), &mut out);
                for a in &c.do_ {
                    self.action_problems(a, &format!("{at} checks"), false, catalog, &mut out);
                }
            }
            if let Some(p) = &s.poll {
                match catalog.tool(&p.tool) {
                    None => out.push(format!("{at} poll: no plugin on this box has the tool \"{}\"", p.tool)),
                    Some(true) => out.push(format!("{at} poll: \"{}\" changes things; a poll only reads", p.tool)),
                    Some(false) => {}
                }
                match seconds(p.every.as_deref().unwrap_or("15m")) {
                    Ok(s) if s >= POLL_FLOOR_SECS => {}
                    Ok(_) => out.push(format!("{at} poll: no more often than every 5m")),
                    Err(e) => out.push(format!("{at} poll: {e}")),
                }
                if !word(&p.save) {
                    out.push(format!("{at} poll: save is the name the answer is kept under"));
                }
                if s.checks.is_empty() {
                    out.push(format!("{at} poll: give it checks on what it saves, or it polls for nothing"));
                }
                if s.stale.is_none() && !s.after.iter().any(|a| a.target.is_some()) {
                    out.push(format!("{at} poll: give it a stale, so it does not poll for ever"));
                }
            }
            if let Some(a) = &s.ask {
                if a.question.trim().is_empty() {
                    out.push(format!("{at} ask: what is the question?"));
                }
                if let Err(e) = span(a.within.as_deref().unwrap_or(ASK_WITHIN)) {
                    out.push(format!("{at} ask: {e}"));
                }
            }
            if let Some(t) = &s.think {
                thinks += 1;
                if t.choices.len() < 2 || t.choices.keys().any(|k| !word(k)) {
                    out.push(format!("{at} think: give two or more one-word answers, each leading to a state"));
                }
                if t.why.trim().len() < 15 {
                    out.push(format!("{at} think: say in why what a plain check cannot decide here"));
                }
                if t.confidence.is_some_and(|c| !(0.6..=0.99).contains(&c)) {
                    out.push(format!("{at} think: confidence is 0.6 to 0.99"));
                }
                if t.send.is_empty() {
                    out.push(format!("{at} think: list in send exactly what the model is given"));
                }
            }
        }
        if thinks > MAX_THINK {
            out.push(format!("think: at most {MAX_THINK} states ask the model; use checks where a rule will do"));
        }
        // Every state can be reached.
        let mut seen = vec![self.initial.as_str()];
        let mut i = 0;
        while i < seen.len() {
            for (_, t) in self.exits(seen[i]) {
                if !seen.contains(&t) {
                    seen.push(t);
                }
            }
            i += 1;
        }
        for name in self.states.keys() {
            if !seen.contains(&name.as_str()) {
                out.push(format!("state {name}: nothing leads to it"));
            }
        }
        out
    }

    fn action_problems(&self, a: &Action, at: &str, entry: bool, catalog: &dyn Catalog, out: &mut Vec<String>) {
        let ways = [
            a.tell.is_some(),
            a.note.is_some(),
            a.set.is_some(),
            a.snooze.is_some(),
            a.call.is_some(),
            a.read.is_some(),
            a.show.is_some(),
            a.hide,
            a.record.is_some(),
            a.done.is_some(),
        ]
        .iter()
        .filter(|x| **x)
        .count();
        if ways != 1 {
            out.push(format!(
                "{at}: an action is exactly one of tell, note, show, hide, set, snooze, call, read and record"
            ));
            return;
        }
        if let Some(kind) = &a.record {
            if !word(kind) || kind == "note" || catalog.fields(kind).is_some() {
                out.push(format!("{at}: \"{kind}\" cannot be a kind of record: give a word no source on this box uses"));
            }
            // Without a title it adds to the record of that key, which keeps the title it has.
            if a.key.as_deref().is_none_or(str::is_empty) {
                out.push(format!("{at}: a record needs a key, which makes it this record and not another"));
            }
        } else if a.key.is_some() || a.title.is_some() || a.fields.is_some() || a.at.is_some() {
            out.push(format!("{at}: key, title, fields and at go with record"));
        }
        if a.show.is_none() && (a.headline.is_some() || a.until.is_some() || a.urgent) {
            out.push(format!("{at}: headline, until and urgent go with show"));
        }
        if a.show.is_none() && a.tell.is_none() && a.map.is_some() {
            out.push(format!("{at}: a map goes with show or tell"));
        }
        if a.each.is_some() && a.record.is_none() {
            out.push(format!("{at}: each goes with record"));
        }
        if let Some(list) = a.each.as_ref().filter(|l| *l != "picked" && !self.connections.contains_key(*l)) {
            out.push(format!("{at}: there is no connection \"{list}\" to go through"));
        }
        if let Some(list) = &a.pick {
            if a.tell.is_none() {
                out.push(format!("{at}: pick goes with tell"));
            }
            if self.connections.get(list).is_none_or(|c| c.items.is_none()) {
                out.push(format!("{at}: there is no connection \"{list}\" that reads items to pick from"));
            }
            if !self.events.values().any(|e| e.reply.as_deref() == Some("picked")) {
                out.push(format!("{at}: pick needs an event with the reply \"picked\""));
            }
        }
        if a.tell.is_none() && a.picture.is_some() {
            out.push(format!("{at}: a picture goes with tell"));
        }
        if (a.sections.is_some() || a.with_sources) && a.show.is_none() {
            out.push(format!("{at}: sections go with show"));
        }
        if a.with_sources && a.sections.is_none() {
            out.push(format!("{at}: with_sources adds to sections; list them, or give an empty list"));
        }
        for name in a.sections.iter().flatten() {
            if !self.sections.contains_key(name) {
                out.push(format!("{at}: there is no section \"{name}\""));
            }
        }
        for name in a.read.iter().flatten() {
            if !self.connections.contains_key(name) {
                out.push(format!("{at}: there is no connection \"{name}\" to read"));
            }
        }
        if let Some(t) = &a.template {
            if a.tell.is_none() && a.note.is_none() && a.show.is_none() {
                out.push(format!("{at}: a template goes with tell, note or show"));
            }
            if a.text.is_some() {
                out.push(format!("{at}: give text or a template, not both"));
            }
            if !self.templates.contains_key(t) {
                out.push(format!("{at}: there is no template \"{t}\""));
            }
        }
        for c in &a.choices {
            if !self.events.values().any(|e| e.reply.as_deref() == Some(c)) {
                out.push(format!("{at}: the choice \"{c}\" is not a reply event of this workflow"));
            }
        }
        if a.tell.is_none() && a.show.is_none() && !a.choices.is_empty() {
            out.push(format!("{at}: choices go with tell or show"));
        }
        if a.note.is_some() && a.text.is_none() && a.template.is_none() {
            out.push(format!("{at}: a note needs its text"));
        }
        if let Some(s) = &a.snooze
            && let Err(e) = span(s)
        {
            out.push(format!("{at}: {e}"));
        }
        if let Some(tool) = &a.call {
            match catalog.tool(tool) {
                None => out.push(format!("{at}: no plugin on this box has the tool \"{tool}\"")),
                Some(true) if !entry => out.push(format!(
                    "{at}: \"{tool}\" changes things, so it goes in the entry of a state; the box puts your yes in front of it"
                )),
                _ => {}
            }
            if a.save.as_deref().is_some_and(|s| !word(s)) {
                out.push(format!("{at}: save is the name the answer is kept under"));
            }
        }
    }
}

#[cfg(test)]
mod start_at {
    use super::*;

    #[test]
    fn a_start_may_be_in_the_persons_own_time() {
        let problems = |at: &str| {
            let def = serde_json::json!({ "name": "Once", "start": { "at": at }, "initial": "DONE", "states": { "DONE": { "final": true } } });
            serde_json::from_value::<Workflow>(def).unwrap().problems(&Anything)
        };
        for good in ["2027-01-05T09:00:00+01:00", "2027-01-05T09:00:00Z", "2027-01-05T09:00:00", "2027-01-05T09:00"] {
            assert_eq!(problems(good), Vec::<String>::new(), "{good}");
        }
        for bad in ["2027-01-05", "09:00", "2027-01-05T09:00:00 local", "tomorrow"] {
            assert!(problems(bad).iter().any(|p| p.starts_with("start at")), "{bad}");
        }
    }
}
