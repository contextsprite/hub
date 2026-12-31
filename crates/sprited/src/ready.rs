//! The workflows that come with the box. None is on by itself: the box
//! offers those the person does not have, says what each still needs,
//! and switches one on when they ask. One they have in another version is
//! offered too; theirs is replaced only when they ask.

use std::collections::BTreeSet;

use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use sprite_proto::{ReadyWorkflow, WorkflowChange, WorkflowInfo};

use crate::hub::Hub;
use crate::store::Store;

struct Shipped {
    id: &'static str,
    /// What it does for the person, in one line.
    about: &'static str,
    /// The kinds it reads that a source or another workflow brings, or
    /// `source:` and a plugin, each with what to do when it is not there.
    needs: &'static [(&'static str, &'static str)],
    def: &'static str,
}

const SHIPPED: &[Shipped] = &[
    Shipped {
        id: "front-door",
        about: "Asks whether your parcel came when someone rings, with the picture from your doorbell.",
        needs: &[("doorbell_ring", "Connect Home Assistant, with your doorbell in it")],
        def: include_str!("../../../workflows/front-door.json"),
    },
    Shipped {
        id: "house-check",
        about: "Tells you when something at home seems off, such as a leak or a freezer that warms up.",
        needs: &[("house_alert", "Connect Home Assistant")],
        def: include_str!("../../../workflows/house-check.json"),
    },
    Shipped {
        id: "new-device",
        about: "Asks whether it is yours when a device joins your home network for the first time.",
        needs: &[("network_device", "Connect NetAlertX")],
        def: include_str!("../../../workflows/new-device.json"),
    },
    Shipped {
        id: "card-statement",
        about: "Asks for your credit card statement when the bill leaves your account.",
        needs: &[("transaction", "Connect your bank")],
        def: include_str!("../../../workflows/card-statement.json"),
    },
    Shipped {
        id: "missing-invoices",
        about: "Notices when an invoice you paid did not come by mail like the earlier ones, and offers to ask the company for it.",
        needs: &[
            ("transaction", "Connect your bank"),
            ("email", "Connect your mail"),
            ("bill", "Turn on Bills from mail"),
        ],
        def: include_str!("../../../workflows/missing-invoices.json"),
    },
    Shipped {
        id: "around-you",
        about: "Tells you what is about to happen near your places, such as a market or a closed street.",
        needs: &[
            ("source:around-nl", "Connect Around you in the Netherlands"),
            ("place", "Save a place, such as home"),
        ],
        def: include_str!("../../../workflows/around-you.json"),
    },
    Shipped {
        id: "parcels-from-mail",
        about: "Finds the parcels you are waiting for in your mail.",
        needs: &[("email", "Connect your mail")],
        def: include_str!("../../../workflows/parcels-from-mail.json"),
    },
    Shipped {
        id: "parcel-tracking",
        about: "Follows each parcel to your door and asks if it is not there.",
        needs: &[("parcel", "Turn on Parcels from mail")],
        def: include_str!("../../../workflows/parcel-tracking.json"),
    },
    Shipped {
        id: "bills-from-mail",
        about: "Finds the bills in your mail, with what they cost and when they are due.",
        needs: &[("email", "Connect your mail")],
        def: include_str!("../../../workflows/bills-from-mail.json"),
    },
    Shipped {
        id: "bill-reminders",
        about: "Reminds you before a bill is due.",
        needs: &[("bill", "Turn on Bills from mail")],
        def: include_str!("../../../workflows/bill-reminders.json"),
    },
    Shipped {
        id: "money-on-its-way",
        about: "Watches for a refund or payment you were promised, and offers to send a reminder when it is late.",
        needs: &[("email", "Connect your mail"), ("transaction", "Connect your bank")],
        def: include_str!("../../../workflows/money-on-its-way.json"),
    },
    Shipped {
        id: "returns",
        about: "Reminds you to send back what you are returning, and makes sure the money comes.",
        needs: &[
            ("email", "Connect your mail"),
            ("transaction", "Connect your bank"),
            ("waiting", "Turn on Money on its way"),
        ],
        def: include_str!("../../../workflows/returns.json"),
    },
    Shipped {
        id: "dates-from-mail",
        about: "Puts the appointments and deadlines from your mail in your calendar.",
        needs: &[("email", "Connect your mail")],
        def: include_str!("../../../workflows/dates-from-mail.json"),
    },
    Shipped {
        id: "inbox-triage",
        about: "Tells you about mail that waits for your answer.",
        needs: &[("email", "Connect your mail")],
        def: include_str!("../../../workflows/inbox-triage.json"),
    },
    Shipped {
        id: "leave-on-time",
        about: "Tells you when to leave for an appointment, by car or public transport.",
        needs: &[("event", "Connect your calendar"), ("location", "Share your location")],
        def: include_str!("../../../workflows/leave-on-time.json"),
    },
    Shipped {
        id: "morning-report",
        about: "Shows your day each morning: calendar, weather, what is due and new mail.",
        needs: &[("event", "Connect your calendar")],
        def: include_str!("../../../workflows/morning-report.json"),
    },
    Shipped {
        id: "weekly-review",
        about: "Looks back on your goals and what is still to do, on Sunday evening.",
        needs: &[],
        def: include_str!("../../../workflows/weekly-review.json"),
    },
];

/// The kinds there are on this box: brought by a source that is on, kept
/// by a workflow that is on, or there already.
fn has(hub: &Hub, store: &Store, need: &str) -> bool {
    let sources = store.sources().unwrap_or_default();
    if let Some(plugin) = need.strip_prefix("source:") {
        return sources.iter().any(|s| s.connector == plugin && !s.paused);
    }
    let on: BTreeSet<String> = sources.into_iter().filter(|s| !s.paused).map(|s| s.connector).collect();
    let brought = hub.connectors.list().iter().any(|p| on.contains(&p.id) && p.writes.iter().any(|k| k == need));
    let kept = || {
        store.workflows().unwrap_or_default().iter().any(|w| {
            let writes = |v: &Value| v["record"].as_str() == Some(need);
            w.enabled && any(&w.def, &writes)
        })
    };
    brought || kept() || store.items_of(need, 1).is_ok_and(|i| !i.is_empty())
}

/// Whether anything in a definition is what `is` looks for.
fn any(v: &Value, is: &dyn Fn(&Value) -> bool) -> bool {
    is(v)
        || match v {
            Value::Object(o) => o.values().any(|v| any(v, is)),
            Value::Array(a) => a.iter().any(|v| any(v, is)),
            _ => false,
        }
}

impl Hub {
    /// What the box can offer this person now.
    pub fn workflows_ready(&self, store: &Store) -> Result<Vec<ReadyWorkflow>> {
        let mine = store.workflows()?;
        let mut out = Vec::new();
        for s in SHIPPED {
            let def: Value = serde_json::from_str(s.def)?;
            let name = def["name"].as_str().unwrap_or(s.id).to_string();
            let read = self.workflow_read(store, &def);
            let theirs = mine.iter().find(|w| w.name.eq_ignore_ascii_case(&name));
            if let (Some(theirs), Ok(read)) = (theirs, &read)
                && theirs.def == serde_json::to_value(read)?
            {
                continue;
            }
            let lacks = s.needs.iter().find(|(need, _)| !has(self, store, need)).map(|(_, todo)| todo.to_string());
            let missing = match (&lacks, &read) {
                (Some(todo), _) => todo.clone(),
                (None, Err(_)) => "A plugin it uses is not installed".into(),
                (None, Ok(w)) if !w.needs_model().is_empty() && !crate::model::has(store) => "Add a model key".into(),
                _ => String::new(),
            };
            out.push(ReadyWorkflow {
                id: s.id.into(),
                name,
                about: s.about.into(),
                missing,
                replaces: theirs.map(|w| w.id.clone()).unwrap_or_default(),
            });
        }
        // What can be switched on now comes first.
        out.sort_by_key(|r| !r.missing.is_empty());
        Ok(out)
    }

    /// The person wants one of them on.
    pub fn workflow_ready_on(&self, store: &Store, id: &str) -> Result<WorkflowInfo> {
        let offered = self
            .workflows_ready(store)?
            .into_iter()
            .find(|r| r.id == id)
            .ok_or_else(|| anyhow!("you have this one already"))?;
        if !offered.missing.is_empty() {
            bail!("{} first", offered.missing);
        }
        let shipped = SHIPPED.iter().find(|s| s.id == id).ok_or_else(|| anyhow!("no such workflow"))?;
        let def: Value = serde_json::from_str(shipped.def)?;
        if offered.replaces.is_empty() {
            return self.workflow_add(store, &def);
        }
        let change = WorkflowChange {
            def: Some(def),
            enabled: Some(true),
            ..WorkflowChange::default()
        };
        self.workflow_change(store, &offered.replaces, &change)?
            .ok_or_else(|| anyhow!("the workflow is gone"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_workflow_in_the_folder_is_offered() {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workflows");
        let mut there: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .filter_map(|f| f.unwrap().file_name().to_str()?.strip_suffix(".json").map(str::to_string))
            .collect();
        let mut offered: Vec<String> = SHIPPED.iter().map(|s| s.id.to_string()).collect();
        there.sort();
        offered.sort();
        assert_eq!(there, offered);
    }
}
