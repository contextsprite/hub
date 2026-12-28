//! What Sprite learns about a parcel in a conversation, such as from its
//! tracking page, goes to the parcel the box follows: the doorbell and the
//! person's day go by it.

use serde_json::{Map, Value, json};
use sprite_flow::time::parse_moment;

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
            "from": text("When it is expected from, as YYYY-MM-DDTHH:MM in the person's time, or only the day as YYYY-MM-DD."),
            "to": text("Until when that day, as HH:MM."),
            "delivered": { "type": "boolean", "description": "Whether the page says it was delivered." } } },
    })
}

pub fn keep(store: &Store, args: &Map<String, Value>) -> Result<Value, String> {
    let word = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().chars().take(200).collect::<String>();
    let (code, title) = (word("code"), word("title"));
    if title.is_empty() {
        return Err("give the shop and what is in it in `title`".into());
    }
    let zone = crate::workflows::zone(store);
    let like = crate::workflows::moment(crate::now(), &zone);
    let from = word("from");
    let at = match from.as_str() {
        "" => None,
        _ => Some(parse_moment(&from, &like).ok_or("`from` is a moment, as YYYY-MM-DDTHH:MM, or a day")?),
    };
    let known = known(store, &word("id"), &code)?;
    let mut fields = Map::new();
    for (name, value) in [("code", &code), ("carrier", &word("carrier")), ("status", &word("status"))] {
        if !value.is_empty() {
            fields.insert(name.into(), value.as_str().into());
        }
    }
    if let Some(at) = &at {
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
