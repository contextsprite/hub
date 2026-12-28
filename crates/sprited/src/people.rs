//! A page for each person, shop or company the person deals with: what is
//! still open with them, orders, bills, money and mail, drawn fresh from
//! what the box holds, and one note in words. The note is of the kind
//! Sprite remembers in (see `memory`): what the person said about someone
//! is written in it, and what the person writes there is theirs.
//!
//! Who there is comes from `graph`. A shop that mails and the same shop on
//! the bank account are one here when their names agree but for spaces.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use serde_json::Value;
use sprite_proto::{PersonPage, PersonRow, PersonSection, PersonThing};

use crate::memory::{self, Written};
use crate::store::Store;

/// So many are listed, and so many rows a part of a page has.
const LISTED: usize = 200;
const ROWS: usize = 10;

fn squash(name: &str) -> String {
    crate::money::payee(name).split_whitespace().collect()
}

struct Who {
    ids: Vec<i64>,
    kind: String,
    name: String,
    key: String,
    /// The most any one of its names was seen.
    seen: i64,
    paid: i64,
    mails: i64,
    at: i64,
}

struct Record {
    kind: String,
    who: String,
    mail: String,
    at: i64,
    fields: Value,
}

impl Record {
    fn word(&self, key: &str) -> String {
        match &self.fields[key] {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        }
    }

    fn open(&self) -> bool {
        match self.kind.as_str() {
            "parcel" => self.word("delivered") != "yes" && self.word("received") != "yes",
            "bill" => self.word("paid") != "yes" && self.word("collected") != "yes",
            "return" => ["open", "sent"].contains(&self.word("status").as_str()),
            _ => !["done", "gone"].contains(&self.word("status").as_str()),
        }
    }

    fn thing(&self) -> PersonThing {
        let money = format!("{} {}", self.word("amount"), self.word("currency")).trim().to_string();
        let (title, detail) = match self.kind.as_str() {
            "parcel" => {
                let item = self.word("item");
                let when = self.word("window");
                let state = if !self.open() {
                    "Delivered".to_string()
                } else if !when.is_empty() {
                    when
                } else {
                    self.word("status")
                };
                (if item.is_empty() { "A parcel".into() } else { item }, state)
            }
            "bill" => {
                let state = if self.word("paid") == "yes" {
                    "Paid"
                } else if self.word("collected") == "yes" {
                    "Collected by itself"
                } else {
                    "To pay"
                };
                (format!("Bill of {money}"), state.to_string())
            }
            "return" => {
                let state = match self.word("status").as_str() {
                    "open" => "To send back",
                    "sent" => "Sent back, no money yet",
                    "money promised" => "Sent back, money promised",
                    "paid back" => "Paid back",
                    "kept" => "Not sent back",
                    _ => "No money seen",
                };
                (self.word("item"), state.to_string())
            }
            _ => {
                let state = match self.word("status").as_str() {
                    "done" => "Received",
                    "gone" => "No longer expected",
                    "late" => "Late",
                    "reminded" => "Late, a reminder was sent",
                    _ => "On its way to you",
                };
                let about = self.word("about");
                (if about.is_empty() { money.clone() } else { format!("{money}, {about}") }, state.to_string())
            }
        };
        PersonThing {
            title,
            detail,
            at: self.at.max(0) as u64,
        }
    }
}

/// What the workflows keep that names a shop, a company or a person.
fn records(store: &Store) -> anyhow::Result<Vec<Record>> {
    let db = store.db();
    let mut stmt = db.prepare(
        "SELECT type, occurred_at, payload FROM items WHERE type IN ('parcel', 'bill', 'waiting', 'return') AND deleted = 0 ORDER BY occurred_at DESC LIMIT 1000",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?;
    let mut out = Vec::new();
    for (kind, at, payload) in rows.flatten() {
        let fields: Value = serde_json::from_str(&payload).unwrap_or_default();
        let named = match kind.as_str() {
            "parcel" => "shop",
            "bill" => "payee",
            _ => "who",
        };
        let mut one = Record {
            who: String::new(),
            mail: String::new(),
            kind,
            at,
            fields,
        };
        one.who = one.word(named);
        one.mail = one.word("mail");
        // What a parcel is called when nobody knows whose it is.
        if one.who.is_empty() || one.who == "A parcel" || crate::money::intermediary(&one.who) {
            continue;
        }
        out.push(one);
    }
    Ok(out)
}

fn everyone(store: &Store, records: &[Record]) -> anyhow::Result<Vec<Who>> {
    let db = store.db();
    let read = |db: &rusqlite::Connection| -> rusqlite::Result<Vec<Who>> {
        let mut stmt = db.prepare(
            "SELECT e.id, e.kind, e.name, e.key, count(l.item), coalesce(sum(l.kind = 'transaction'), 0),
                    coalesce(sum(l.kind = 'email' AND l.role = 'from'), 0), coalesce(max(l.at), 0)
             FROM graph_entity e LEFT JOIN graph_link l ON l.entity = e.id WHERE e.kind != 'place' GROUP BY e.id ORDER BY 5 DESC, e.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Who {
                ids: vec![r.get(0)?],
                kind: r.get(1)?,
                name: r.get(2)?,
                key: r.get(3)?,
                seen: r.get(4)?,
                paid: r.get(5)?,
                mails: r.get(6)?,
                at: r.get(7)?,
            })
        })?;
        rows.collect()
    };
    let mut all = read(&db)?;
    // A shop only a record names has a page too.
    let known: std::collections::HashSet<String> = all.iter().flat_map(|w| [squash(&w.name), squash(&w.key[2..])]).collect();
    let mut new = false;
    for r in records.iter().filter(|r| !known.contains(&squash(&r.who))) {
        let key = format!("o:{}", crate::money::payee(&r.who));
        new |= db.execute("INSERT OR IGNORE INTO graph_entity (kind, name, key) VALUES ('org', ?1, ?2)", [&r.who, &key])? > 0;
    }
    if new {
        all = read(&db)?;
    }
    let mut out: Vec<Who> = Vec::new();
    let mut orgs: HashMap<String, usize> = HashMap::new();
    for w in all {
        if w.kind == "org" {
            let key = squash(&w.key[2..]);
            if let Some(i) = orgs.get(&key) {
                let one = &mut out[*i];
                one.ids.extend(w.ids);
                (one.paid, one.mails, one.at) = (one.paid + w.paid, one.mails + w.mails, one.at.max(w.at));
                continue;
            }
            orgs.insert(key, out.len());
        }
        out.push(w);
    }
    Ok(out)
}

/// The records about this one: by name, or by the mail they came from.
fn theirs<'a>(who: &Who, records: &'a [Record], mails: &HashMap<String, Vec<i64>>) -> Vec<&'a Record> {
    let names = [squash(&who.name), squash(&who.key[2..])];
    records
        .iter()
        .filter(|r| names.contains(&squash(&r.who)) || (who.kind == "org" && mails.get(&r.mail).is_some_and(|ids| ids.iter().any(|id| who.ids.contains(id)))))
        .collect()
}

/// Which organisations sent the mails the records came from.
fn senders(store: &Store, records: &[Record]) -> anyhow::Result<HashMap<String, Vec<i64>>> {
    let db = store.db();
    let mut stmt =
        db.prepare("SELECT l.entity FROM graph_link l JOIN graph_entity e ON e.id = l.entity WHERE l.item = ?1 AND l.role = 'from' AND e.kind = 'org'")?;
    let mut out = HashMap::new();
    for mail in records.iter().map(|r| &r.mail).filter(|m| !m.is_empty()) {
        let ids: Vec<i64> = stmt.query_map([mail], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        out.insert(mail.clone(), ids);
    }
    Ok(out)
}

fn row(who: &Who, about: &[&Record]) -> PersonRow {
    let open: Vec<&&Record> = about.iter().filter(|r| r.open()).collect();
    let line = open
        .first()
        .map(|r| r.thing())
        .map(|t| if t.detail.is_empty() { t.title } else { format!("{}: {}", t.title, t.detail) })
        .unwrap_or_default();
    PersonRow {
        id: who.ids[0].to_string(),
        kind: if who.kind == "org" { "organisation" } else { "person" }.into(),
        name: who.name.clone(),
        line,
        open: open.len() as u32,
        // A date still to come is not when they were last heard of.
        at: about.iter().map(|r| r.at).filter(|at| *at <= crate::now() as i64).fold(who.at, i64::max).max(0) as u64,
    }
}

/// Those worth a page: with something kept about them, paid more than
/// once, or in touch. With `find`, whoever goes by it.
pub fn list(store: &Store, find: &str) -> anyhow::Result<Vec<PersonRow>> {
    crate::graph::grow(store, 2000)?;
    let records = records(store)?;
    let all = everyone(store, &records)?;
    let mails = senders(store, &records)?;
    let spoken: std::collections::HashSet<i64> = {
        let db = store.db();
        let mut stmt = db.prepare("SELECT subject FROM graph_fact UNION SELECT subject FROM graph_note")?;
        stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let find = find.trim().to_lowercase();
    let mut out: Vec<PersonRow> = Vec::new();
    for who in &all {
        let about = theirs(who, &records, &mails);
        let kept = !about.is_empty() || who.ids.iter().any(|id| spoken.contains(id));
        let shown = if !find.is_empty() {
            who.name.to_lowercase().contains(&find) && (kept || who.seen > 0)
        } else if who.kind == "org" {
            kept || who.paid >= 2
        } else {
            kept || (who.key.starts_with("c:") && who.mails > 0) || who.mails >= 3
        };
        if shown {
            out.push(row(who, &about));
        }
    }
    out.sort_by_key(|p| (p.open == 0, std::cmp::Reverse(p.at)));
    out.truncate(LISTED);
    Ok(out)
}

/// One page, or none when nobody has that id.
pub fn page(store: &Store, id: &str) -> anyhow::Result<Option<PersonPage>> {
    let Ok(id) = id.parse::<i64>() else { return Ok(None) };
    let records = records(store)?;
    let all = everyone(store, &records)?;
    let Some(who) = all.iter().find(|w| w.ids.contains(&id)) else {
        return Ok(None);
    };
    let about = theirs(who, &records, &senders(store, &records)?);
    let part = |title: &str, things: Vec<PersonThing>| PersonSection { title: title.into(), things };
    let of = |kind: &str| {
        about
            .iter()
            .filter(|r| r.kind == kind && !r.open())
            .take(ROWS)
            .map(|r| r.thing())
            .collect::<Vec<_>>()
    };
    let mut sections = vec![
        part("Still open", about.iter().filter(|r| r.open()).map(|r| r.thing()).collect()),
        part("Orders", of("parcel")),
        part("Returns", of("return")),
        part("Bills", of("bill")),
        part("Money back", of("waiting")),
    ];

    let (mut paid, mut mail) = (Vec::new(), Vec::new());
    let mut ways: Vec<String> = Vec::new();
    let mut year: std::collections::BTreeMap<String, f64> = Default::default();
    {
        let db = store.db();
        let ids = who.ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        let mut stmt = db.prepare(&format!(
            "SELECT DISTINCT i.id, i.type, i.title, i.occurred_at, i.payload, l.role FROM graph_link l JOIN items i ON i.id = l.item
             WHERE l.entity IN ({ids}) AND i.deleted = 0 AND i.type IN ('transaction', 'email') ORDER BY i.occurred_at DESC LIMIT 2000"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let since = crate::now() as i64 - 365 * 86_400;
        for (kind, title, at, payload, role) in rows.flatten() {
            let f: Value = serde_json::from_str(&payload).unwrap_or_default();
            let when = at.max(0) as u64;
            if kind == "transaction" {
                let amount = f["amount"].as_f64().or_else(|| f["amount"].as_str()?.parse().ok()).unwrap_or(0.0);
                let currency = f["currency"].as_str().unwrap_or("").to_string();
                if at >= since && amount < 0.0 {
                    *year.entry(currency.clone()).or_default() -= amount;
                }
                if paid.len() < ROWS {
                    let detail = if amount < 0.0 { "You paid" } else { "They paid you" };
                    paid.push(PersonThing {
                        title: format!("{:.2} {currency}", amount.abs()).trim().to_string(),
                        detail: detail.into(),
                        at: when,
                    });
                }
                continue;
            }
            let from = f["from"][0]["address"].as_str().unwrap_or("").to_lowercase();
            if role == "from" && !from.is_empty() && !from.contains("reply") && ways.len() < 3 && !ways.contains(&from) {
                ways.push(from);
            }
            if mail.len() < ROWS {
                let detail = if role == "from" { "" } else { "You wrote" };
                mail.push(PersonThing {
                    title,
                    detail: detail.into(),
                    at: when,
                });
            }
        }
        if let Some(address) = who.key.strip_prefix("e:").filter(|a| !ways.iter().any(|w| w == a)) {
            ways.insert(0, address.to_string());
        }
        if let Some(name) = who.key.strip_prefix("c:") {
            let mut stmt = db.prepare("SELECT substr(w.way, 3) FROM contact_ways w JOIN contacts c ON c.id = w.contact WHERE c.name = ?1 COLLATE NOCASE")?;
            for way in stmt.query_map([name], |r| r.get::<_, String>(0))?.flatten() {
                if !ways.contains(&way) {
                    ways.push(way);
                }
            }
        }
    }
    let total: Vec<String> = year.iter().map(|(c, sum)| format!("{sum:.2} {c}").trim().to_string()).collect();
    if paid.len() > 1 && !total.is_empty() {
        paid.insert(
            0,
            PersonThing {
                title: total.join(", "),
                detail: "Paid in the past year".into(),
                at: 0,
            },
        );
    }
    sections.push(part("Payments", paid));
    sections.push(part("Mail", mail));
    sections.retain(|s| !s.things.is_empty());
    let (note, text) = match written(store, &who.ids)? {
        Some((_, w)) => {
            let open = memory::read(store, &w).map_err(anyhow::Error::msg)?;
            open.map(|o| (w.note, o.text)).unwrap_or_default()
        }
        None => Default::default(),
    };
    Ok(Some(PersonPage {
        row: row(who, &about),
        ways,
        sections,
        note,
        text,
    }))
}

// ---- the note ----

fn written(store: &Store, ids: &[i64]) -> anyhow::Result<Option<(i64, Written)>> {
    let db = store.db();
    for id in ids {
        let raw: Option<String> = db
            .query_row("SELECT written FROM graph_note WHERE subject = ?1", [id], |r| r.get(0))
            .optional()?;
        if let Some(w) = raw.and_then(|r| serde_json::from_str(&r).ok()) {
            return Ok(Some((*id, w)));
        }
    }
    Ok(None)
}

/// What the note says, if there is one.
pub fn said(store: &Store, id: i64) -> Option<String> {
    let page = page(store, &id.to_string()).ok()??;
    (!page.note.is_empty()).then_some(page.text)
}

/// What is still open with them, a line each.
pub fn open(store: &Store, id: i64) -> Vec<String> {
    let Ok(Some(page)) = page(store, &id.to_string()) else { return Vec::new() };
    let still = page.sections.into_iter().find(|s| s.title == "Still open");
    still.into_iter().flat_map(|s| s.things).map(|t| format!("{}: {}", t.title, t.detail)).collect()
}

/// Write what the person said about them into their note, which is made if
/// there is none. `again` was just said: it is written even if a line that
/// read so was once taken out.
pub fn note(store: &Store, id: i64, again: &str) -> anyhow::Result<()> {
    let records = records(store)?;
    let all = everyone(store, &records)?;
    // A place has no page.
    let Some(who) = all.iter().find(|w| w.ids.contains(&id)) else { return Ok(()) };
    let (subject, mut w) = written(store, &who.ids)?.unwrap_or((who.ids[0], Written::default()));
    let lines: Vec<String> = {
        let db = store.db();
        let ids = who.ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        let mut stmt = db.prepare(&format!("SELECT relation, value FROM graph_fact WHERE subject IN ({ids}) ORDER BY at, id"))?;
        stmt.query_map([], |r| Ok(sentence(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    w.gone.retain(|g| g != again);
    let text: String = lines.iter().map(|l| format!("- {l}\n")).collect();
    memory::write(store, &mut w, &who.name, &text).map_err(anyhow::Error::msg)?;
    store.db().execute(
        "INSERT INTO graph_note (subject, written) VALUES (?1, ?2) ON CONFLICT (subject) DO UPDATE SET written = ?2",
        rusqlite::params![subject, serde_json::to_string(&w)?],
    )?;
    Ok(())
}

/// "is my" and "sister" as a line of the note.
pub fn sentence(relation: &str, value: &str) -> String {
    let line = format!("{} {}", relation.trim(), value.trim());
    let mut letters = line.trim().chars();
    letters.next().map(|c| c.to_uppercase().chain(letters).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("p.db"), &[7; 32], true).unwrap();
        (dir, store)
    }

    #[test]
    fn a_shop_has_one_page_with_what_is_open_first() {
        let (_dir, store) = store();
        let put = |kind: &str, id: &str, title: &str, fields: Value| {
            store.item_put("src", "", kind, id, 1_800_000_000, title, "", &fields.to_string()).unwrap();
        };
        put(
            "email",
            "m1",
            "Your order",
            json!({ "from": [{ "name": "Example", "address": "service@example.com" }] }),
        );
        put(
            "transaction",
            "t1",
            "Example",
            json!({ "counterparty": "Example B.V.", "amount": -40.0, "currency": "EUR" }),
        );
        put(
            "transaction",
            "t2",
            "Example",
            json!({ "counterparty": "Example B.V.", "amount": -2.5, "currency": "EUR" }),
        );
        put("parcel", "p1", "", json!({ "shop": "Example", "item": "A lamp", "status": "On its way" }));
        put("parcel", "p2", "", json!({ "shop": "Example", "item": "A bulb", "delivered": "yes" }));
        put(
            "waiting",
            "w1",
            "",
            json!({ "who": "Vase shop", "amount": 64, "currency": "EUR", "status": "late" }),
        );
        put("return", "r1", "", json!({ "who": "Vase shop", "item": "A vase", "status": "sent" }));
        put("parcel", "p3", "", json!({ "shop": "A parcel", "status": "On its way" }));

        let all = list(&store, "").unwrap();
        let names: Vec<_> = all.iter().map(|p| (p.name.as_str(), p.open)).collect();
        assert_eq!(names.len(), 2, "{all:?}");
        assert!(names.contains(&("Vase shop", 2)), "{names:?}");
        let lamp = all.iter().find(|p| p.name.starts_with("Example")).unwrap();
        assert_eq!(lamp.line, "A lamp: On its way");

        let page = page(&store, &lamp.id).unwrap().unwrap();
        let titles: Vec<_> = page.sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Still open", "Orders", "Payments", "Mail"]);
        assert_eq!(page.sections[2].things.len(), 3, "{page:?}");
        assert_eq!(page.ways, ["service@example.com"]);
        assert_eq!(list(&store, "vase").unwrap().len(), 1);
        assert!(super::page(&store, "999").unwrap().is_none() && super::page(&store, "x").unwrap().is_none());
    }

    #[test]
    fn what_was_said_is_in_the_note_and_stays_when_contacts_change() {
        let (_dir, store) = store();
        let from = json!({ "from": [{ "name": "Anna", "address": "anna@example.com" }] });
        store
            .item_put("src", "", "email", "m1", 1_800_000_000, "Lunch?", "", &from.to_string())
            .unwrap();
        crate::graph::grow(&store, 100).unwrap();
        crate::graph::fact(&store, "Anna", "person", "is my", "sister").unwrap();
        crate::graph::fact(&store, "Anna", "person", "likes", "tea").unwrap();
        let id = list(&store, "anna").unwrap()[0].id.clone();
        let before = page(&store, &id).unwrap().unwrap();
        assert!(before.text.contains("Is my sister") && before.text.contains("Likes tea"), "{before:?}");
        let found = crate::graph::about(&store, "anna").unwrap();
        assert!(found["found"][0]["note"].as_str().unwrap().contains("Is my sister"), "{found}");
        crate::graph::fact(&store, "Anna", "person", "likes", "").unwrap();
        assert!(!page(&store, &id).unwrap().unwrap().text.contains("tea"));

        // She is now in the contacts, under her full name: still one page.
        store
            .db()
            .execute_batch("INSERT INTO contacts (id, name, org) VALUES (1, 'Anna de Vries', ''); INSERT INTO contact_ways VALUES ('e:anna@example.com', 1);")
            .unwrap();
        store.set_meta("contacts_at", "2").unwrap();
        let all = list(&store, "anna").unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].name, "Anna de Vries");
        assert!(page(&store, &all[0].id).unwrap().unwrap().text.contains("Is my sister"));
    }
}
