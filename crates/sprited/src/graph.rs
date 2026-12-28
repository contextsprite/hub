//! What the box knows about who and what the person deals with: people,
//! organisations and places, drawn from what the sources bring in, each
//! linked to the items that mention it, with facts the person tells.
//!
//! Drawn by fixed rules, no model:
//! - a mail's sender and those it went to are people, by their address;
//!   an address that is plainly a machine's (noreply, info, billing) is
//!   no person. The sender's domain is an organisation, unless it is a
//!   mail provider's;
//! - who a bank transaction was with is an organisation, by the same
//!   name the money rules use, so the shop that mails and the shop that
//!   charges are one when their names agree;
//! - where a calendar event is, is a place.
//!
//! Someone in the person's contacts carries the name the contacts give.
//! Only the box's own model asks here, one name at a time (`about`); the
//! graph is no type an assistant reads.

use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};

use crate::store::Store;

const SEQ: &str = "graph_seq";
const MARK: &str = "graph_mark";
const KINDS: [&str; 3] = ["email", "transaction", "event"];
/// Addresses at these belong to whoever writes, not to an organisation.
const PROVIDERS: [&str; 22] = [
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "live.nl",
    "hotmail.nl",
    "icloud.com",
    "me.com",
    "mac.com",
    "yahoo.com",
    "proton.me",
    "protonmail.com",
    "pm.me",
    "fastmail.com",
    "hey.com",
    "ziggo.nl",
    "kpnmail.nl",
    "xs4all.nl",
    "home.nl",
    "planet.nl",
    "gmx.net",
];
const MACHINES: [&str; 24] = [
    "noreply",
    "no-reply",
    "no_reply",
    "donotreply",
    "do-not-reply",
    "info",
    "news",
    "newsletter",
    "notification",
    "notifications",
    "support",
    "billing",
    "service",
    "mailer",
    "hello",
    "team",
    "account",
    "accounts",
    "orders",
    "order",
    "updates",
    "invoice",
    "invoices",
    "bounce",
];

/// The name an organisation goes by, from a mail domain: `mail.shop.co.uk` is `shop`.
pub fn org_of_domain(domain: &str) -> Option<String> {
    let domain = domain.trim().to_lowercase();
    if PROVIDERS.contains(&domain.as_str()) {
        return None;
    }
    let mut labels: Vec<&str> = domain.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() < 2 {
        return None;
    }
    labels.pop();
    if labels.len() > 1 && ["co", "com", "org", "net", "ac", "gov"].contains(labels.last().unwrap()) {
        labels.pop();
    }
    labels.last().map(|l| l.to_string()).filter(|l| l.len() > 1)
}

fn machine(local: &str) -> bool {
    let local = local.to_lowercase();
    MACHINES
        .iter()
        .any(|m| local == *m || local.starts_with(&format!("{m}-")) || local.starts_with(&format!("{m}+")) || local.starts_with(&format!("{m}.")))
}

struct Seen {
    kind: &'static str,
    key: String,
    name: String,
    role: &'static str,
}

/// What the rules need to know about the person: their own addresses,
/// which are nobody to look up, and whose address is whose in their
/// contacts, so that someone with several addresses is one person.
#[derive(Default)]
struct Known {
    own: std::collections::HashSet<String>,
    contacts: std::collections::HashMap<String, String>,
}

impl Known {
    fn of(store: &Store) -> anyhow::Result<Known> {
        let mut known = Known::default();
        for source in store.sources()? {
            let settings: Value = serde_json::from_str(&source.settings).unwrap_or_default();
            if let Some(user) = settings["user"].as_str().map(|u| u.trim().to_lowercase()).filter(|u| u.contains('@')) {
                known.own.insert(user);
            }
        }
        let db = store.db();
        let mut stmt = db.prepare("SELECT w.way, c.name FROM contact_ways w JOIN contacts c ON c.id = w.contact WHERE w.way LIKE 'e:%' AND c.name != ''")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for (way, name) in rows.flatten() {
            known.contacts.insert(way[2..].to_string(), name);
        }
        Ok(known)
    }

    /// What these rules were drawn with: when it changes, the graph is drawn again.
    fn mark(&self, store: &Store) -> String {
        let mut own: Vec<&String> = self.own.iter().collect();
        own.sort();
        let at = store.meta("contacts_at").ok().flatten().unwrap_or_default();
        format!("2|{at}|{}", own.iter().map(|o| o.as_str()).collect::<Vec<_>>().join(","))
    }
}

/// Who and what an item mentions.
fn seen_in(kind: &str, fields: &Value, known: &Known) -> Vec<Seen> {
    let mut out = Vec::new();
    match kind {
        "email" => {
            for (list, role) in [("from", "from"), ("to", "to"), ("cc", "to")] {
                for one in fields[list].as_array().into_iter().flatten() {
                    let address = one["address"].as_str().unwrap_or("").trim().to_lowercase();
                    let Some((local, domain)) = address.split_once('@') else { continue };
                    if known.own.contains(&address) {
                        continue;
                    }
                    let name = one["name"].as_str().unwrap_or("").trim().to_string();
                    let org = org_of_domain(domain);
                    if let Some(contact) = known.contacts.get(&address) {
                        out.push(Seen {
                            kind: "person",
                            key: format!("c:{}", contact.to_lowercase()),
                            name: contact.clone(),
                            role,
                        });
                    } else if !machine(local) {
                        out.push(Seen {
                            kind: "person",
                            key: format!("e:{address}"),
                            name: if name.is_empty() { address.clone() } else { name.clone() },
                            role,
                        });
                    }
                    if let (Some(org), "from") = (org, role) {
                        out.push(Seen {
                            kind: "org",
                            key: format!("o:{org}"),
                            name: if machine(local) && !name.is_empty() { name } else { org },
                            role,
                        });
                    }
                }
            }
        }
        "transaction" => {
            let who = fields["counterparty"].as_str().unwrap_or("").trim();
            if !who.is_empty() && !crate::money::intermediary(who) {
                let paid = fields["amount"].as_f64().or_else(|| fields["amount"].as_str()?.parse().ok()).unwrap_or(0.0) < 0.0;
                out.push(Seen {
                    kind: "org",
                    key: format!("o:{}", crate::money::payee(who)),
                    name: who.to_string(),
                    role: if paid { "paid" } else { "paid_by" },
                });
            }
        }
        "event" => {
            let place = fields["location"].as_str().unwrap_or("").trim();
            if !place.is_empty() {
                out.push(Seen {
                    kind: "place",
                    key: format!("p:{}", place.to_lowercase()),
                    name: place.to_string(),
                    role: "at",
                });
            }
        }
        _ => {}
    }
    out
}

/// Take in what came since the last time: at most `most` changes. Says
/// how many items were read.
pub fn grow(store: &Store, most: usize) -> anyhow::Result<usize> {
    let known = Known::of(store)?;
    let mark = known.mark(store);
    if store.meta(MARK)?.as_deref() != Some(mark.as_str()) {
        // The person's addresses or contacts changed: who is who is drawn
        // again from the start. What the person said about someone stays.
        let mut db = store.db();
        let tx = db.transaction()?;
        for (address, name) in &known.contacts {
            now_known(&tx, address, name)?;
        }
        tx.execute_batch(
            "DELETE FROM graph_link; DELETE FROM graph_entity WHERE id NOT IN (SELECT subject FROM graph_fact UNION SELECT subject FROM graph_note);",
        )?;
        tx.commit()?;
        drop(db);
        store.set_meta(SEQ, "0")?;
        store.set_meta(MARK, &mark)?;
    }
    let mut seq = store.meta(SEQ)?.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let mut read = 0;
    while read < most {
        let (changes, _) = store.changes_since(seq)?;
        if changes.is_empty() {
            break;
        }
        {
            let mut db = store.db();
            let tx = db.transaction()?;
            for change in &changes {
                seq = change.seq;
                if !KINDS.contains(&change.kind.as_str()) {
                    continue;
                }
                tx.execute("DELETE FROM graph_link WHERE item = ?1", [&change.id])?;
                let item: Option<(i64, String, i64)> = tx
                    .query_row("SELECT occurred_at, payload, deleted FROM items WHERE id = ?1", [&change.id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .optional()?;
                let Some((at, payload, 0)) = item else { continue };
                let fields: Value = serde_json::from_str(&payload).unwrap_or_default();
                for seen in seen_in(&change.kind, &fields, &known) {
                    tx.execute(
                        "INSERT INTO graph_entity (kind, name, key) VALUES (?1, ?2, ?3) ON CONFLICT (key) DO UPDATE SET
                         name = CASE WHEN graph_entity.name = '' OR graph_entity.name LIKE '%@%' THEN excluded.name ELSE graph_entity.name END",
                        [seen.kind, &seen.name, &seen.key],
                    )?;
                    let entity: i64 = tx.query_row("SELECT id FROM graph_entity WHERE key = ?1", [&seen.key], |r| r.get(0))?;
                    tx.execute(
                        "INSERT OR IGNORE INTO graph_link (entity, item, kind, role, at) VALUES (?1, ?2, ?3, ?4, ?5)",
                        rusqlite::params![entity, change.id, change.kind, seen.role, at],
                    )?;
                }
                read += 1;
            }
            tx.commit()?;
        }
        store.set_meta(SEQ, &seq.to_string())?;
    }
    Ok(read)
}

/// Someone known by an address came into the contacts: what was said and
/// written about them goes along under the name they have there.
fn now_known(db: &rusqlite::Connection, address: &str, name: &str) -> rusqlite::Result<()> {
    let find = |key: String| {
        db.query_row("SELECT id FROM graph_entity WHERE key = ?1", [key], |r| r.get::<_, i64>(0))
            .optional()
    };
    let key = format!("c:{}", name.to_lowercase());
    let Some(old) = find(format!("e:{address}"))? else { return Ok(()) };
    match find(key.clone())? {
        None => {
            db.execute("UPDATE graph_entity SET key = ?2, name = ?3 WHERE id = ?1", rusqlite::params![old, key, name])?;
        }
        Some(new) => {
            db.execute("UPDATE graph_fact SET subject = ?2 WHERE subject = ?1", [old, new])?;
            db.execute("UPDATE OR IGNORE graph_note SET subject = ?2 WHERE subject = ?1", [old, new])?;
        }
    }
    Ok(())
}

fn day(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// What the box knows about whoever or whatever goes by these words: a
/// name, part of one, or an address. At most five, the most seen first.
pub fn about(store: &Store, who: &str) -> anyhow::Result<Value> {
    let mut found = mentions(store, who)?;
    for (id, one) in &mut found {
        // The note says it as the person last had it.
        if let Some(note) = crate::people::said(store, *id) {
            one.remove("the_person_said");
            one.insert("note".into(), json!(note));
        }
        let open = crate::people::open(store, *id);
        if !open.is_empty() {
            one.insert("still_open".into(), json!(open));
        }
    }
    Ok(json!({ "found": found.into_iter().map(|(_, one)| one).collect::<Vec<_>>() }))
}

fn mentions(store: &Store, who: &str) -> anyhow::Result<Vec<(i64, Map<String, Value>)>> {
    let who = who.trim();
    if who.len() < 2 {
        anyhow::bail!("say who or what: a name, part of one, or an address");
    }
    let db = store.db();
    let mut stmt = db.prepare(
        "SELECT e.id, e.kind, e.name, e.key, (SELECT count(*) FROM graph_link l WHERE l.entity = e.id) AS n FROM graph_entity e
         WHERE e.name LIKE '%' || ?1 || '%' OR e.key = 'e:' || lower(?1) OR e.key = 'o:' || lower(?1)
            OR e.id IN (SELECT subject FROM graph_fact WHERE value LIKE '%' || ?1 || '%')
         ORDER BY n DESC LIMIT 8",
    )?;
    let found: Vec<(i64, String, String, String, i64)> = stmt
        .query_map([who], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, kind, name, key, n) in found {
        // One nothing mentions any more and nothing was said about is not known.
        let spoken: i64 = db.query_row("SELECT count(*) FROM graph_fact WHERE subject = ?1", [id], |r| r.get(0))?;
        if (n == 0 && spoken == 0) || out.len() >= 5 {
            continue;
        }
        let mut one = Map::new();
        one.insert("kind".into(), json!(if kind == "org" { "organisation" } else { kind.as_str() }));
        one.insert("name".into(), json!(name));
        if let Some(contact) = key.strip_prefix("c:") {
            let mut ways = db.prepare(
                "SELECT substr(w.way, 3) FROM contact_ways w JOIN contacts c ON c.id = w.contact WHERE c.name = ?1 COLLATE NOCASE AND w.way LIKE 'e:%'",
            )?;
            let addresses: Vec<String> = ways.query_map([contact], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            one.insert("in_their_contacts".into(), json!(true));
            one.insert("addresses".into(), json!(addresses));
        }
        if let Some(address) = key.strip_prefix("e:") {
            one.insert("address".into(), json!(address));
            if let Ok(Some((known, org))) = store_contact(&db, address) {
                one.insert("in_their_contacts_as".into(), json!(known));
                if !org.is_empty() {
                    one.insert("organisation".into(), json!(org));
                }
            }
        }
        let mut counts = db.prepare("SELECT kind, role, count(*), min(at), max(at) FROM graph_link WHERE entity = ?1 GROUP BY kind, role ORDER BY 3 DESC")?;
        let seen: Vec<Value> = counts
            .query_map([id], |r| {
                Ok(
                    json!({ "in": r.get::<_, String>(0)?, "as": r.get::<_, String>(1)?, "times": r.get::<_, i64>(2)?,
                           "first": day(r.get(3)?), "last": day(r.get(4)?) }),
                )
            })?
            .collect::<rusqlite::Result<_>>()?;
        one.insert("seen".into(), json!(seen));
        one.insert("times_in_all".into(), json!(n));
        let mut latest = db.prepare("SELECT i.id, i.title, l.at, l.kind FROM graph_link l JOIN items i ON i.id = l.item WHERE l.entity = ?1 AND i.deleted = 0 ORDER BY l.at DESC LIMIT 5")?;
        let items: Vec<Value> = latest
            .query_map([id], |r| {
                Ok(json!({ "id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?, "day": day(r.get(2)?), "type": r.get::<_, String>(3)? }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        one.insert("latest".into(), json!(items));
        let mut with = db.prepare(
            "SELECT e.name, e.kind, count(*) FROM graph_link a JOIN graph_link b ON b.item = a.item AND b.entity != a.entity JOIN graph_entity e ON e.id = b.entity
             WHERE a.entity = ?1 GROUP BY b.entity ORDER BY 3 DESC LIMIT 5",
        )?;
        let together: Vec<Value> = with
            .query_map([id], |r| {
                Ok(json!({ "name": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "times": r.get::<_, i64>(2)? }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if !together.is_empty() {
            one.insert("often_with".into(), json!(together));
        }
        let mut facts = db.prepare("SELECT relation, value FROM graph_fact WHERE subject = ?1 ORDER BY at")?;
        let told: Vec<Value> = facts
            .query_map([id], |r| Ok(json!({ "relation": r.get::<_, String>(0)?, "value": r.get::<_, String>(1)? })))?
            .collect::<rusqlite::Result<_>>()?;
        if !told.is_empty() {
            one.insert("the_person_said".into(), json!(told));
        }
        out.push((id, one));
    }
    Ok(out)
}

fn store_contact(db: &rusqlite::Connection, address: &str) -> rusqlite::Result<Option<(String, String)>> {
    db.query_row(
        "SELECT c.name, c.org FROM contact_ways w JOIN contacts c ON c.id = w.contact WHERE w.way = 'e:' || ?1 LIMIT 1",
        [address],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Keep something the person said about someone or something: "is my
/// sister", "works at", "is my dentist". One that is not known yet is
/// made. The same relation said again replaces what was kept.
pub fn fact(store: &Store, who: &str, kind: &str, relation: &str, value: &str) -> anyhow::Result<String> {
    let (who, relation, value) = (who.trim(), relation.trim().to_lowercase(), value.trim());
    if who.is_empty() || relation.is_empty() || who.len() > 120 || relation.len() > 60 || value.len() > 300 {
        anyhow::bail!("a fact is about someone or something (`about`), with a short `relation` and a `value`");
    }
    let kind = match kind {
        "organisation" | "org" => "org",
        "place" => "place",
        _ => "person",
    };
    let mut db = store.db();
    let tx = db.transaction()?;
    let known: Option<i64> = tx
        .query_row(
            "SELECT e.id FROM graph_entity e WHERE e.name = ?1 COLLATE NOCASE OR e.key = 'e:' || lower(?1)
             ORDER BY (SELECT count(*) FROM graph_link l WHERE l.entity = e.id) DESC LIMIT 1",
            [who],
            |r| r.get(0),
        )
        .optional()?;
    let id = match known {
        Some(id) => id,
        None => {
            tx.execute(
                "INSERT INTO graph_entity (kind, name, key) VALUES (?1, ?2, ?3)",
                [kind, who, &format!("n:{}", who.to_lowercase())],
            )?;
            tx.last_insert_rowid()
        }
    };
    tx.execute("DELETE FROM graph_fact WHERE subject = ?1 AND relation = ?2", rusqlite::params![id, relation])?;
    if !value.is_empty() {
        tx.execute(
            "INSERT INTO graph_fact (subject, relation, value, at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, relation, value, crate::now() as i64],
        )?;
    }
    tx.commit()?;
    drop(db);
    crate::people::note(store, id, &crate::people::sentence(&relation, value))?;
    Ok(if value.is_empty() {
        format!("Forgotten: {who} {relation}.")
    } else {
        format!("Kept: {who} {relation} {value}.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn organisations_come_from_domains_but_not_from_mail_providers() {
        assert_eq!(org_of_domain("mail.shop.co.uk").as_deref(), Some("shop"));
        assert_eq!(org_of_domain("Streaming.com").as_deref(), Some("streaming"));
        assert_eq!(org_of_domain("gmail.com"), None);
        assert!(machine("no-reply") && machine("billing+nl") && !machine("anna"));
    }

    #[test]
    fn mail_money_and_meetings_make_one_graph() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("p.db"), &[7; 32], true).unwrap();
        let put = |kind: &str, id: &str, title: &str, fields: Value| {
            store.item_put("src", "", kind, id, 1_800_000_000, title, "", &fields.to_string()).unwrap();
        };
        let anna = json!([{ "name": "Anna de Vries", "address": "anna@example.com" }]);
        let me = json!([{ "name": "", "address": "me@example.org" }]);
        put("email", "m1", "Lunch?", json!({ "from": anna, "to": me }));
        put("email", "m2", "Re: Lunch?", json!({ "from": anna, "to": me }));
        put(
            "email",
            "m3",
            "Your invoice",
            json!({ "from": [{ "name": "Streaming", "address": "billing@example.com" }], "to": me }),
        );
        put("transaction", "t1", "Streaming BV", json!({ "counterparty": "Example B.V.", "amount": -12.99 }));
        put("transaction", "t2", "PayPal", json!({ "counterparty": "PayPal Europe", "amount": -5.0 }));
        put(
            "event",
            "e1",
            "Dentist",
            json!({ "location": "Main Street 1, Utrecht", "start": "2027-01-15T09:00:00Z" }),
        );
        assert_eq!(grow(&store, 1000).unwrap(), 6);
        assert_eq!(grow(&store, 1000).unwrap(), 0);

        let found = about(&store, "anna").unwrap();
        let one = &found["found"][0];
        assert_eq!(
            (one["kind"].as_str(), one["name"].as_str(), one["address"].as_str()),
            (Some("person"), Some("Anna de Vries"), Some("anna@example.com"))
        );
        assert_eq!((one["seen"][0]["as"].as_str(), one["seen"][0]["times"].as_i64()), (Some("from"), Some(2)));
        assert_eq!(one["latest"].as_array().unwrap().len(), 2);
        assert!(
            one["often_with"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["name"] == "example" && w["kind"] == "org"),
            "{one}"
        );
        // The shop that mails is the shop that charges (and here, where Anna writes from);
        // a machine's address is no person.
        let shop = about(&store, "example b").unwrap();
        assert!(shop["found"].as_array().unwrap().is_empty(), "{shop}");
        let shop = about(&store, "example").unwrap();
        let orgs: Vec<&Value> = shop["found"].as_array().unwrap().iter().filter(|f| f["kind"] == "organisation").collect();
        assert_eq!((orgs.len(), orgs[0]["times_in_all"].as_i64()), (1, Some(4)), "{shop}");
        assert!(!shop["found"].as_array().unwrap().iter().any(|f| f["address"] == "billing@example.com"));
        assert!(about(&store, "paypal").unwrap()["found"].as_array().unwrap().is_empty());
        assert_eq!(about(&store, "main street").unwrap()["found"][0]["kind"], "place");

        // What the person says is kept with it, and finds it.
        assert_eq!(
            fact(&store, "Anna de Vries", "person", "is my", "sister").unwrap(),
            "Kept: Anna de Vries is my sister."
        );
        fact(&store, "Dr. Bakker", "person", "is my", "dentist").unwrap();
        assert!(about(&store, "sister").unwrap()["found"][0]["note"].as_str().unwrap().contains("Is my sister"));
        assert_eq!(about(&store, "bakker").unwrap()["found"][0]["times_in_all"], 0);
        assert!(about(&store, "nobody at all").unwrap()["found"].as_array().unwrap().is_empty());
        fact(&store, "Anna de Vries", "person", "is my", "").unwrap();
        assert!(about(&store, "anna").unwrap()["found"][0].get("note").is_none_or(|n| n == ""));

        // Their own address is nobody to look up; in the test it is not known as theirs yet.
        assert!(!about(&store, "me@example.org").unwrap()["found"].as_array().unwrap().is_empty());
        store
            .source_add("src_mail", "mail", "Mail", &json!({ "user": "ME@example.org" }).to_string(), "")
            .unwrap();
        // Someone in the contacts is one person, whichever address they write from.
        put(
            "email",
            "m4",
            "From home",
            json!({ "from": [{ "name": "A.", "address": "anna.home@example.com" }], "to": me }),
        );
        let anna = sprite_proto::Contact {
            name: "Anna de Vries".into(),
            emails: vec!["anna@example.com".into(), "anna.home@example.com".into()],
            ..Default::default()
        };
        store.contacts_set(&[anna]).unwrap();
        grow(&store, 1000).unwrap();
        assert!(about(&store, "me@example.org").unwrap()["found"].as_array().unwrap().is_empty());
        let found = about(&store, "anna").unwrap();
        assert_eq!(found["found"].as_array().unwrap().len(), 1, "{found}");
        let one = &found["found"][0];
        assert_eq!(
            (one["times_in_all"].as_i64(), one["in_their_contacts"].as_bool()),
            (Some(3), Some(true)),
            "{one}"
        );
        assert_eq!(one["addresses"].as_array().unwrap().len(), 2);

        // A mail that goes takes its links with it.
        store.items_keep("src", "email", &["m3".to_string()]).unwrap();
        grow(&store, 1000).unwrap();
        assert!(about(&store, "anna").unwrap()["found"].as_array().unwrap().is_empty());
    }
}
