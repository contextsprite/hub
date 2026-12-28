//! What Sprite learns about a parcel in a conversation, such as from its
//! tracking page, goes to the parcel the box follows: the doorbell and the
//! person's day go by it. A parcel with the address of its tracking page is
//! looked at again by itself while the person has the app open.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sprite_flow::time::parse_moment;

use crate::hub::Hub;
use crate::store::Store;

fn plain(code: &str) -> String {
    code.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase()
}

pub fn tool() -> Value {
    let text = |about: &str| json!({ "type": "string", "description": about });
    json!({
        "name": "parcel_keep",
        "description": "Keep what you just learned about a parcel that is coming to the person, such as the day and hours from its tracking page: \
                        call it each time you read that, so that the doorbell and their day know of it too. Only what the page or the person said. \
                        It adds to the parcel with that `code` or `id`, and keeps a new one when there is none.",
        "input_schema": { "type": "object", "required": ["title"], "properties": {
            "id": text("The parcel's id on the box, when you have seen it in `search`."),
            "code": text("The tracking number."),
            "title": text("The shop and what is in it, such as `The Bike Shop: a bell`. No addresses or phone numbers."),
            "carrier": text("Who brings it."),
            "status": text("What the page says of it, in a few words."),
            "link": text("The address of its tracking page, https, as it opened: Sprite then looks there by itself until the parcel is here."),
            "from": text("When it is expected from, as YYYY-MM-DDTHH:MM in the person's time, or only the day as YYYY-MM-DD."),
            "to": text("Until when that day, as HH:MM."),
            "delivered": { "type": "boolean", "description": "Whether the page says it was delivered." } } },
    })
}

pub fn keep(store: &Store, args: &Map<String, Value>) -> Result<Value, String> {
    let word = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let known = known(store, &word("id"), &word("code"))?;
    keep_as(store, known, args)
}

/// The same for the parcel with this key, or a new one.
fn keep_as(store: &Store, known: Option<String>, args: &Map<String, Value>) -> Result<Value, String> {
    let word = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().chars().take(200).collect::<String>();
    let (code, title) = (word("code"), word("title"));
    if title.is_empty() && known.is_none() {
        return Err("give the shop and what is in it in `title`".into());
    }
    let zone = crate::workflows::zone(store);
    let like = crate::workflows::moment(crate::now(), &zone);
    let from = word("from");
    let at = match from.as_str() {
        "" => None,
        _ => Some(parse_moment(&from, &like).ok_or("`from` is a moment, as YYYY-MM-DDTHH:MM, or a day")?),
    };
    let mut fields = Map::new();
    for (name, value) in [("code", &code), ("carrier", &word("carrier")), ("status", &word("status"))] {
        if !value.is_empty() {
            fields.insert(name.into(), value.as_str().into());
        }
    }
    let link = args.get("link").and_then(Value::as_str).unwrap_or("").trim();
    if !link.is_empty() {
        crate::browser::allowed_url(link).map_err(|e| e.to_string())?;
        fields.insert("link".into(), link.into());
    }
    if let Some(at) = &at {
        fields.insert("expected".into(), at.format("%Y-%m-%d").to_string().into());
        let (day, to) = (at.format("%A %-d %B"), word("to"));
        let window = match (from.len() > 10, to.is_empty()) {
            (true, false) => format!("{day}, {} to {to}", at.format("%H:%M")),
            (true, true) => format!("{day}, from {}", at.format("%H:%M")),
            _ => day.to_string(),
        };
        fields.insert("window".into(), window.into());
    }
    match args.get("delivered").and_then(Value::as_bool) {
        Some(came) => drop(fields.insert("delivered".into(), if came { "yes" } else { "no" }.into())),
        None if known.is_none() => drop(fields.insert("delivered".into(), "no".into())),
        None => {}
    }
    // One it knows keeps the name it has.
    let (key, name) = match &known {
        Some(key) => (key.as_str(), ""),
        None => (if code.is_empty() { title.as_str() } else { code.as_str() }, title.as_str()),
    };
    let new = store
        .record_put("parcel", key, at.map(|t| t.timestamp().max(1) as u64), name, &fields, false)
        .map_err(|e| e.to_string())?;
    Ok(json!({ "kept": true, "new": new }))
}

// ---- looking by itself ----

/// Between two looks at a parcel: on the day it comes, and before.
const TODAY_SECS: u64 = 30 * 60;
const BEFORE_SECS: u64 = 6 * 3600;
/// So many looks in a row that found nothing, and it is left alone.
const MISSES: u32 = 4;
/// A parcel is followed for so long.
const FOLLOWED_SECS: u64 = 30 * 86_400;
/// Whether there is one to look at is asked at most this often.
const ASKED_GAP: Duration = Duration::from_secs(if cfg!(feature = "test-hooks") { 0 } else { 60 });
const LOOKS: &str = "parcel_looks";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Look {
    since: u64,
    at: u64,
    misses: u32,
}

/// Who is being looked for now, and when that was last asked.
static LOOKING: Mutex<Option<HashMap<String, (Instant, bool)>>> = Mutex::new(None);

fn begin(person: &str) -> bool {
    let mut all = LOOKING.lock().unwrap_or_else(|e| e.into_inner());
    let all = all.get_or_insert_default();
    if all.get(person).is_some_and(|(asked, busy)| *busy || asked.elapsed() < ASKED_GAP) {
        return false;
    }
    all.insert(person.into(), (Instant::now(), true));
    true
}

fn end(person: &str) {
    let mut all = LOOKING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(one) = all.get_or_insert_default().get_mut(person) {
        one.1 = false;
    }
}

/// Wait until no look goes on, so that what the person asked for can use the browser.
pub async fn finished(person: &str) {
    let busy = || {
        LOOKING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|all| all.get(person).is_some_and(|p| p.1))
    };
    while busy() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn looks(store: &Store) -> BTreeMap<String, Look> {
    let kept = store.meta(LOOKS).ok().flatten().unwrap_or_default();
    serde_json::from_str(&kept).unwrap_or_default()
}

/// The parcels on their way that have a page: key, name and link. Not
/// those a carrier's own plugin on this box already asks after.
fn followed(store: &Store) -> Vec<(String, Value, String)> {
    let sources = store.sources().unwrap_or_default();
    let asks = |plugin: &str| sources.iter().any(|s| s.connector == plugin && !s.paused);
    let own: Vec<&str> = [("DHL", "parcel-dhl-nl"), ("PostNL", "parcel-postnl")]
        .into_iter()
        .filter(|(_, plugin)| asks(plugin))
        .map(|(carrier, _)| carrier)
        .collect();
    let all = store.items_of("parcel", 200).unwrap_or_default().into_iter();
    all.filter_map(|(key, payload)| {
        let p: Value = serde_json::from_str(&payload).ok()?;
        let word = |k: &str| p[k].as_str().unwrap_or("");
        let carried = own.iter().any(|c| c.eq_ignore_ascii_case(word("carrier"))) && !word("code").is_empty();
        let link = word("link").to_string();
        let coming = word("delivered") != "yes" && word("received") != "yes" && !carried && !link.is_empty();
        coming.then_some((key, p, link))
    })
    .collect()
}

// ---- a website that is new ----

/// The websites the person was asked about.
const ASKED: &str = "parcel_sites";

/// The website a kept question is about, if it is one of these.
pub fn site_of(def: &str) -> Option<String> {
    let def: Value = serde_json::from_str(def).ok()?;
    def["site"].as_str().map(str::to_string)
}

/// They said yes: the website is one Sprite may use, and is looked at next.
pub fn allowed(store: &Store, host: &str) -> anyhow::Result<()> {
    crate::browser::allow(store, host)?;
    let mut all = looks(store);
    all.values_mut().filter(|l| l.misses > 0).for_each(|l| (l.at, l.misses) = (0, 0));
    store.set_meta(LOOKS, &serde_json::to_string(&all)?)
}

/// Ask once whether a parcel may be followed on a website; one at a time.
fn ask(store: &Store, shop: &str, host: &str) -> anyhow::Result<bool> {
    let mut asked: Vec<String> = store.meta(ASKED)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let waits = store.suggestions(u64::MAX)?.iter().any(|s| site_of(&s.def).is_some());
    if waits || asked.iter().any(|h| h == host) {
        return Ok(false);
    }
    let shop: String = shop.chars().take(40).collect();
    let title = if shop.is_empty() {
        "Follow your parcel for you?".into()
    } else {
        format!("Follow your parcel from {shop} for you?")
    };
    let text = format!(
        "Its page is on {host}, which Sprite has not used before. With your yes it may use that website, and looks there by itself while the app is open."
    );
    store.suggestion_add(&sprite_proto::new_id("sug"), &title, &text, &json!({ "site": host }).to_string())?;
    asked.push(host.to_string());
    store.set_meta(ASKED, &serde_json::to_string(&asked)?)?;
    Ok(true)
}

/// Ask about the first parcel whose page is on a website not allowed yet.
fn ask_next(store: &Store) -> bool {
    let sites = crate::browser::sites(store).unwrap_or_default();
    followed(store).into_iter().any(|(_, p, link)| {
        crate::browser::host_of(&link)
            .filter(|host| !sites.contains(host))
            .is_some_and(|host| ask(store, p["shop"].as_str().unwrap_or(""), &host).unwrap_or(false))
    })
}

/// The parcel to look at now: its key, its name and the page. Only one on
/// its way, with a page on a website the person allowed.
fn due(store: &Store, now: u64) -> Option<(String, String, String)> {
    let sites = crate::browser::sites(store).ok()?;
    let today = crate::workflows::moment(now, &crate::workflows::zone(store)).format("%Y-%m-%d").to_string();
    let seen = looks(store);
    followed(store).into_iter().find_map(|(key, p, link)| {
        let word = |k: &str| p[k].as_str().unwrap_or("").to_string();
        if !sites.contains(&crate::browser::host_of(&link)?) {
            return None;
        }
        let gap = if word("expected") == today { TODAY_SECS } else { BEFORE_SECS };
        let look = seen.get(&key).cloned().unwrap_or_default();
        let open = look.misses < MISSES && now >= look.at + gap && (look.since == 0 || now < look.since + FOLLOWED_SECS);
        open.then(|| (key, [word("shop"), word("item"), word("code")].join(" ").trim().to_string(), link))
    })
}

/// The app is open and can read a page out of sight: look at a parcel that
/// is due for it. Returns at once.
pub fn follow(hub: &Arc<Hub>, person: &str, store: &Arc<Store>) {
    if !crate::model::has(store) || !begin(person) {
        return;
    }
    let Some((key, name, link)) = due(store, crate::now()) else {
        if ask_next(store) {
            hub.bump();
        }
        return end(person);
    };
    let (hub, person, store) = (hub.clone(), person.to_string(), store.clone());
    tokio::spawn(async move {
        let report = json!({ "type": "object", "required": ["found"], "properties": {
            "found": { "type": "boolean", "description": "Whether the page says where the parcel is or when it comes." },
            "status": { "type": "string", "description": "Where it is now, in a few words." },
            "from": { "type": "string", "description": "When it is expected from, as YYYY-MM-DDTHH:MM, or only the day as YYYY-MM-DD." },
            "to": { "type": "string", "description": "Until when that day, as HH:MM." },
            "delivered": { "type": "boolean", "description": "Whether the page says it was delivered." } } });
        let now = crate::workflows::moment(crate::now(), &crate::workflows::zone(&store))
            .format("%A %Y-%m-%d %H:%M")
            .to_string();
        let about = format!("Where the parcel {name} is and when it comes. It is now {now}. No names, addresses or phone numbers in the report.");
        let said = crate::browse::look(&hub, &person, &store, &link, &about, report).await;
        let mut found = matches!(said, Ok(Some(_)));
        if let Some(host) = said.as_ref().err().and_then(|e| e.strip_prefix(crate::browse::NEW_SITE)) {
            let shop = followed(&store).into_iter().find(|(k, ..)| *k == key);
            let _ = ask(&store, shop.as_ref().and_then(|(_, p, _)| p["shop"].as_str()).unwrap_or(""), host);
        }
        if let Ok(Some(Value::Object(said))) = &said {
            let only: Map<String, Value> = said
                .iter()
                .filter(|(k, _)| ["status", "from", "to", "delivered"].contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            found = keep_as(&store, Some(key.clone()), &only).is_ok();
        }
        let mut all = looks(&store);
        let look = all.entry(key).or_default();
        let at = crate::now();
        look.since = if look.since == 0 { at } else { look.since };
        look.at = at;
        look.misses = if found { 0 } else { look.misses + 1 };
        all.retain(|_, l| at < l.at + 2 * FOLLOWED_SECS);
        let _ = store.set_meta(LOOKS, &serde_json::to_string(&all).unwrap_or_default());
        end(&person);
        hub.bump();
    });
}

/// The key of the parcel meant, if the box has it.
fn known(store: &Store, id: &str, code: &str) -> Result<Option<String>, String> {
    if !id.is_empty() {
        let Some((kind, _, _, _, payload)) = store.item(id).map_err(|e| e.to_string())? else {
            return Err("there is no parcel with that id; leave `id` out for a new one".into());
        };
        let payload: Value = serde_json::from_str(&payload).unwrap_or_default();
        return match payload["key"].as_str() {
            Some(key) if kind == "parcel" => Ok(Some(key.to_string())),
            _ => Err("that id is not a parcel".into()),
        };
    }
    let code = plain(code);
    if code.is_empty() {
        return Ok(None);
    }
    let all = store.items_of("parcel", 500).map_err(|e| e.to_string())?;
    Ok(all.into_iter().find_map(|(key, payload)| {
        let payload: Value = serde_json::from_str(&payload).unwrap_or_default();
        (plain(&key) == code || plain(payload["code"].as_str().unwrap_or("")) == code).then_some(key)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tracking_page_adds_to_the_parcel_the_box_has() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("p.db"), &[7; 32], true).unwrap();
        let mut fields = Map::new();
        fields.insert("code".into(), "3SAB 123".into());
        store
            .record_put("parcel", "Bike Shop bell", Some(5), "The Bike Shop: a bell", &fields, false)
            .unwrap();
        let args = json!({ "code": "3sab123", "title": "Something", "from": "2030-01-04T12:35", "to": "15:00", "status": "On its way" });
        assert_eq!(keep(&store, args.as_object().unwrap()).unwrap()["new"], false);
        let all = store.items_of("parcel", 9).unwrap();
        assert_eq!(all.len(), 1);
        let held: Value = serde_json::from_str(&all[0].1).unwrap();
        assert_eq!(
            (all[0].0.as_str(), &held["window"]),
            ("Bike Shop bell", &json!("Friday 4 January, 12:35 to 15:00"))
        );

        // One it did not know is kept, as not delivered yet.
        let args = json!({ "code": "99", "title": "The Lamp Shop: a lamp", "from": "2030-01-05" });
        assert_eq!(keep(&store, args.as_object().unwrap()).unwrap()["new"], true);
        let all = store.items_of("parcel", 9).unwrap();
        let held: Value = serde_json::from_str(&all.iter().find(|p| p.0 == "99").unwrap().1).unwrap();
        assert_eq!((&held["delivered"], &held["window"]), (&json!("no"), &json!("Saturday 5 January")));
        assert!(keep(&store, json!({ "title": "x", "from": "soon" }).as_object().unwrap()).is_err());
    }
}
