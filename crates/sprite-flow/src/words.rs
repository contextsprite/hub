//! A workflow in words, for a person to read before saying yes.

use crate::cond::{show, text_words, var_words};
use crate::def::*;
use crate::time::span_words;

pub fn short(text: &str, n: usize) -> String {
    if text.chars().count() <= n {
        text.to_string()
    } else {
        text.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// `WAIT_PAID` is "Wait paid".
pub fn title(id: &str) -> String {
    let s = id.replace('_', " ").to_lowercase();
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// The text with its first letter a capital.
pub fn cap(text: &str) -> String {
    let mut c = text.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// `home.turn_on` with `{"entity": "hall light"}` is "turn on hall light (home)".
fn call_words(tool: &str, a: &Action) -> String {
    let (plugin, name) = tool.split_once('.').unwrap_or(("", tool));
    let args: Vec<String> = a
        .args
        .iter()
        .flat_map(|m| m.values())
        .map(|v| text_words(&show(v)))
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = name.replace('_', " ");
    if !args.is_empty() {
        out += &format!(" {}", args.join(", "));
    }
    if !plugin.is_empty() {
        out += &format!(" ({plugin})");
    }
    out
}

/// A few words for an action that is worth showing on an arrow or in a
/// gate's question; None for a plain message.
pub fn action_short(a: &Action) -> Option<String> {
    if let Some(tool) = &a.call {
        return Some(call_words(tool, a));
    }
    if let Some(set) = &a.set {
        return Some(format!("set {}", set.keys().map(|k| var_words(k)).collect::<Vec<_>>().join(", ")));
    }
    a.snooze.as_ref().map(|s| format!("snooze {}", span_words(s)))
}

pub fn action_words(a: &Action) -> String {
    if let Some(names) = &a.read {
        return format!("read {}", names.iter().map(|n| var_words(n)).collect::<Vec<_>>().join(", "));
    }
    if let Some(t) = &a.tell {
        let laid = a.template.as_ref().map(|x| format!(" — laid out as {}", var_words(x)));
        let more = laid.or(a.text.as_ref().map(|x| format!(" — {}", text_words(x)))).unwrap_or_default();
        let choices = if a.choices.is_empty() {
            String::new()
        } else {
            format!(" · you can answer {}", a.choices.join(", "))
        };
        let map = if a.map.is_some() { ", with a map" } else { "" };
        let picture = if a.picture.is_some() { ", with a picture" } else { "" };
        let pick = if a.pick.is_some() { " · you can pick which" } else { "" };
        return format!("tell you: “{}{more}”{map}{picture}{pick}{choices}", text_words(t));
    }
    if let Some(name) = &a.show {
        let main = a.headline.as_ref().map(|h| format!(": “{}”", text_words(h))).unwrap_or_default();
        let map = if a.map.is_some() { ", with a map" } else { "" };
        let until = a.until.as_ref().map(|u| format!(", until {}", text_words(u))).unwrap_or_default();
        let choices = if a.choices.is_empty() {
            String::new()
        } else {
            format!(" · you can answer {}", a.choices.join(", "))
        };
        return format!("show “{}” on your dashboard{main}{map}{until}{choices}", text_words(name));
    }
    if a.hide {
        return "take its card off your dashboard".into();
    }
    if let Some(n) = &a.note {
        let laid = a.template.as_ref().map(|x| format!(", laid out as {}", var_words(x))).unwrap_or_default();
        return format!("keep a note “{}”{laid}", text_words(n));
    }
    if let Some(s) = &a.snooze {
        return format!("put this step's reminders off by {}", span_words(s));
    }
    if a.done.is_some() {
        return "mark it done".to_string();
    }
    if let Some(kind) = &a.record {
        let fields = a
            .fields
            .as_ref()
            .map(|f| f.keys().map(|k| var_words(k)).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        let with = if fields.is_empty() { String::new() } else { format!(", with {fields}") };
        return match a.title.as_deref().filter(|t| !t.is_empty()) {
            Some(title) => format!("keep a {} record “{}”{with}", var_words(kind), text_words(title)),
            None => format!(
                "add to the {} record known by {}{with}",
                var_words(kind),
                text_words(a.key.as_deref().unwrap_or(""))
            ),
        };
    }
    if let (Some(tool), Some(save)) = (&a.call, &a.save) {
        return format!("{}, kept as {}", call_words(tool, a), var_words(save));
    }
    action_short(a).unwrap_or_default()
}

pub fn every_words(e: &crate::time::Every) -> String {
    let n = e.interval.unwrap_or(1);
    let unit = |one: &str| if n > 1 { format!("every {n} {one}s") } else { format!("every {one}") };
    let when = match e.freq.as_str() {
        "daily" => unit("day"),
        "weekly" => match (&e.weekday, n) {
            (Some(d), 1) => format!("every {}", title(d)),
            (Some(d), _) => format!("{} on {}", unit("week"), title(d)),
            _ => unit("week"),
        },
        "monthly" => format!("{} on day {}", unit("month"), e.day.unwrap_or(1)),
        _ => format!("{} on {}/{}", unit("year"), e.day.unwrap_or(1), e.month.unwrap_or(1)),
    };
    format!("{when} at {}", e.at.as_deref().unwrap_or("09:00"))
}

/// An event in words: "an email where from contains “energy”".
pub fn event_words(e: &Event) -> String {
    if let Some(r) = &e.reply {
        return format!("you answer “{r}”");
    }
    if let Some(c) = &e.time {
        return c.words();
    }
    let kind = e.item.as_deref().unwrap_or("?");
    let mut out = match kind {
        "email" => "an email".to_string(),
        k if k.starts_with(['a', 'e', 'i', 'o', 'u']) => format!("an {} item", k.replace('_', " ")),
        k => format!("a {} item", k.replace('_', " ")),
    };
    if let Some(c) = &e.where_ {
        out += &format!(" where {}", c.words());
    }
    if let Some(j) = &e.judge {
        out += &format!(" (the model checks: {j})");
    }
    if let Some(ahead) = &e.ahead {
        out = format!("{} before the time of {out}", crate::time::span_words(ahead));
    }
    out
}

pub fn start_words(w: &Workflow) -> String {
    let st = &w.start;
    if let Some(e) = &st.every {
        return every_words(e);
    }
    if let Some(at) = &st.at {
        return format!("once, at {}", at.replace('T', " "));
    }
    if st.now {
        return "as soon as you say yes".into();
    }
    let events: Vec<String> = st.on.iter().filter_map(|n| w.events.get(n)).map(event_words).collect();
    let mode = if st.mode.as_deref() == Some("single") {
        "one run at a time"
    } else {
        "a run each time"
    };
    let mut out = format!("when {} comes in — {mode}", events.join(", or "));
    if let Some(c) = &st.require {
        out += &format!(", only if {}", c.words());
    }
    if let Some(most) = st.text_most {
        out += &format!(", reading the first {most} characters of its text");
    }
    if let Some(fresh) = &st.fresh {
        out += &format!(", also for one up to {} old", span_words(fresh));
    }
    if !st.with.is_empty() {
        let names: Vec<String> = st.with.iter().map(|n| n.replace('_', " ")).collect();
        out += &format!(" (the model is shown {} beside it)", names.join(" and "));
    }
    out
}

pub fn delay_words(d: &Delay) -> String {
    match d {
        Delay::Before { before, by } => format!("{} before {}", span_words(by), var_words(before)),
        Delay::Text(t) if t.starts_with("20") && t.contains('-') => format!("at {}", t.replace('T', " ")),
        Delay::Text(t) => format!("after {}", span_words(t)),
    }
}

pub fn repeat_words(r: &Repeat) -> String {
    let mut out = format!("then every {}", span_words(&r.every));
    if r.factor.is_some_and(|f| f > 1.0) {
        out += ", less and less often";
    }
    if let Some(t) = r.times {
        out += &format!(", {t} times at most");
    }
    if let Some(f) = &r.for_ {
        out += &format!(", for {}", span_words(f));
    }
    out
}

pub fn capture_words(name: &str, c: &Capture) -> String {
    let name = var_words(name);
    if let Some(x) = &c.extract {
        return format!("{name}: the model reads “{x}” from it");
    }
    if let (Some(from), Some(add)) = (&c.from, &c.add) {
        return match add.strip_prefix('-') {
            Some(back) => format!("{name}: {} before {}", span_words(back), var_words(from)),
            None => format!("{name}: {} after {}", span_words(add), var_words(from)),
        };
    }
    match (&c.field, &c.pattern) {
        (Some(f), Some(p)) => format!("{name}: what matches /{p}/ in its {}", var_words(f)),
        (Some(f), None) => format!("{name}: its {}", var_words(f)),
        _ => name,
    }
}

/// One line of the workflow in words. `kind` picks its picture.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Line {
    pub kind: String,
    pub text: String,
    /// How deep it sits under its state: 0 for a state, 1 for what belongs to it.
    pub depth: u8,
}

/// The whole workflow in words, state by state.
pub fn lines(w: &Workflow) -> Vec<Line> {
    let mut out = Vec::new();
    let mut line = |kind: &str, depth: u8, text: String| {
        out.push(Line {
            kind: kind.into(),
            text,
            depth,
        })
    };
    line("start", 0, format!("Starts {}", start_words(w)));
    for (name, c) in &w.capture {
        line(
            if c.extract.is_some() { "think" } else { "set" },
            1,
            format!("Remembers {}", capture_words(name, c)),
        );
    }
    for (name, c) in &w.connections {
        let what = match (&c.items, &c.tool) {
            (Some(kind), _) => {
                let which = c.where_.as_ref().map(|x| format!(" where {}", x.words())).unwrap_or_default();
                let from = c.from.as_ref().map(|t| format!(" from {t}")).unwrap_or_default();
                let until = c.until.as_ref().map(|t| format!(" until {t}")).unwrap_or_default();
                format!("{} items{which}{from}{until}", kind.replace('_', " "))
            }
            (_, Some(tool)) => tool.replace(['.', '_'], " "),
            _ => String::new(),
        };
        line("call", 1, format!("Can read {}: {what}", var_words(name)));
    }
    let to = |t: &str| format!("→ {}", title(t));
    let did = |acts: &[Action]| {
        if acts.is_empty() {
            String::new()
        } else {
            format!("{}, ", acts.iter().map(action_words).collect::<Vec<_>>().join(", "))
        }
    };
    for (id, s) in &w.states {
        let kind = crate::graph::state_kind(s);
        line(kind, 0, title(id));
        for a in &s.entry {
            line("action", 1, cap(&action_words(a)));
        }
        if let Some(p) = &s.poll {
            let asks = call_words(
                &p.tool,
                &Action {
                    args: p.args.clone(),
                    ..Default::default()
                },
            );
            line(
                "poll",
                1,
                format!(
                    "Every {} looks up {asks}, kept as {}",
                    span_words(p.every.as_deref().unwrap_or("15m")),
                    var_words(&p.save)
                ),
            );
        }
        if let Some(a) = &s.ask {
            line("gate", 1, format!("Asks you: “{}”", text_words(&a.question)));
            line("yes", 1, format!("Yes {}", to(&a.yes)));
            line("no", 1, format!("No {}", to(&a.no)));
            line(
                "stale",
                1,
                format!("No answer in {} {}", span_words(a.within.as_deref().unwrap_or(ASK_WITHIN)), to(&a.no_answer)),
            );
        }
        if let Some(t) = &s.think {
            line(
                "think",
                1,
                format!(
                    "Asks the model: “{}” (it is sent: {})",
                    text_words(&t.question),
                    t.send.iter().map(|x| var_words(x)).collect::<Vec<_>>().join(", ")
                ),
            );
            for (answer, target) in &t.choices {
                line("think", 1, format!("If it says {answer} {}", to(target)));
            }
            line("stale", 1, format!("If it isn't sure {}", to(&t.unclear)));
        }
        for b in &s.always {
            line(
                "always",
                1,
                match &b.if_ {
                    Some(c) => format!("If {} {}", c.words(), to(&b.target)),
                    None if s.always.len() == 1 => format!("Then {}", to(&b.target)),
                    None => format!("Otherwise {}", to(&b.target)),
                },
            );
        }
        for t in &s.on {
            let Some(e) = w.events.get(&t.event) else { continue };
            let mut when = format!("When {}", event_words(e));
            for c in [&t.where_, &t.if_].into_iter().flatten() {
                when += &format!(", and {}", c.words());
            }
            let goes = t.target.as_deref().map(to).unwrap_or_else(|| "and stays here".into());
            line(
                if e.reply.is_some() {
                    "reply"
                } else if e.time.is_some() {
                    "time"
                } else {
                    "item"
                },
                1,
                format!("{when}: {}{goes}", did(&t.do_)),
            );
        }
        for c in &s.checks {
            line("check", 1, format!("As soon as {}: {}{}", c.if_.words(), did(&c.do_), to(&c.target)));
        }
        for t in &s.after {
            let again = t.repeat.as_ref().map(|r| format!(" ({})", repeat_words(r))).unwrap_or_default();
            let goes = t.target.as_deref().map(to).unwrap_or_default();
            line(
                "timer",
                1,
                format!("If still here {}{again}: {}{goes}", delay_words(&t.delay), did(&t.do_))
                    .trim_end_matches([' ', ','])
                    .to_string(),
            );
        }
        if let Some(st) = &s.stale {
            line("stale", 1, format!("Gives up after {} {}", span_words(&st.after), to(&st.target)));
        }
    }
    out
}

/// The workflow as plain text, for an assistant that cannot show the picture.
pub fn text(w: &Workflow) -> String {
    let mut out = format!("{}\n", w.name);
    for l in lines(w) {
        out += &format!("{}{}\n", if l.depth == 0 { "\n" } else { "  - " }, l.text);
    }
    out
}
