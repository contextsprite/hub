//! A durable, single-device browser mailbox. A lost result is never a reason
//! to repeat an action; the caller must read the page before deciding again.
use crate::{hub::Hub, now, store::Store};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use sprite_proto::*;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
pub struct Listeners(Mutex<HashMap<(String, String, String), String>>);
struct Listening<'a>(&'a Listeners, (String, String, String), String);
impl Drop for Listening<'_> {
    fn drop(&mut self) {
        let mut all = self.0.0.lock().unwrap();
        if all.get(&self.1) == Some(&self.2) {
            all.remove(&self.1);
        }
    }
}

pub(crate) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS browser_sessions (
      id TEXT PRIMARY KEY, device TEXT NOT NULL, executor TEXT NOT NULL, state TEXT NOT NULL, until INTEGER NOT NULL);
      CREATE TABLE IF NOT EXISTS browser_steps (
      id TEXT PRIMARY KEY, session TEXT NOT NULL, at INTEGER NOT NULL, op TEXT NOT NULL, why TEXT NOT NULL,
      device TEXT NOT NULL, executor TEXT NOT NULL, model TEXT NOT NULL, hash TEXT NOT NULL,
      state TEXT NOT NULL, delivery TEXT NOT NULL, expires INTEGER NOT NULL, payload TEXT NOT NULL,
      result TEXT, shot BLOB);
      CREATE INDEX IF NOT EXISTS browser_steps_session ON browser_steps(session, at);
      UPDATE browser_sessions SET state='ended';",
    )?;
    // No browser work survives a process or store restart. A delivered action
    // may have happened; callers must reconcile it rather than replay it.
    let rows: Vec<String> = db
        .prepare("SELECT payload FROM browser_steps WHERE state IN ('queued','delivered')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for raw in rows {
        let d: BrowserDelivery = serde_json::from_str(&raw)?;
        let result = BrowserSeen::failed(&d, "restarted", "the box restarted; the action may have happened", BrowserExecution::Unknown);
        finish_db(db, &d.step.id, &result)?;
    }
    Ok(())
}

fn short(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max
}
fn valid_id(s: &str) -> bool {
    short(s, 100) && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}
fn validate(s: &BrowserStep) -> Result<()> {
    if !valid_id(&s.id) || !valid_id(&s.session) || s.executor != "in_app" || !short(&s.why, 300) || !short(&s.model, 100) {
        bail!("invalid browser step");
    }
    match &s.action {
        BrowserOp::Open { url } => {
            allowed_url(url)?;
        }
        BrowserOp::Tap { document, reference } | BrowserOp::Type { document, reference, .. } | BrowserOp::Select { document, reference, .. } => {
            if !valid_id(document) || *reference == 0 {
                bail!("read the page before choosing an element");
            }
        }
        BrowserOp::Scroll { direction, amount } if !["up", "down"].contains(&direction.as_str()) || amount.is_some_and(|a| a > 4096 || a == 0) => {
            bail!("invalid scroll")
        }
        BrowserOp::Wait { seconds } if *seconds > 10 => bail!("wait is at most 10 seconds"),
        BrowserOp::Ask { text } if !short(text, 300) => bail!("say in a line what the person should do"),
        BrowserOp::Permit { host } if host_of(&format!("https://{host}/")).as_deref() != Some(host.as_str()) => bail!("name a website by its host"),
        _ => {}
    }
    if matches!(&s.action, BrowserOp::Type {text, ..} if text.len() > 8000) || matches!(&s.action, BrowserOp::Select {value, ..} if value.len() > 1000) {
        bail!("browser text is too long");
    }
    Ok(())
}

pub fn allowed_url(raw: &str) -> Result<url::Url> {
    let u = url::Url::parse(raw)?;
    if u.scheme() != "https" || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() || u.port().is_some_and(|p| p != 443) {
        bail!("use an HTTPS website on its standard port");
    }
    Ok(u)
}

/// The website an address is on, as the allowed websites name it.
pub fn host_of(raw: &str) -> Option<String> {
    Some(allowed_url(raw).ok()?.host_str()?.trim_end_matches('.').to_lowercase())
}

/// Query strings and fragments are not needed to explain where an action ran.
fn clean_url(raw: &str) -> String {
    let Ok(mut u) = allowed_url(raw) else { return String::new() };
    u.set_query(None);
    u.set_fragment(None);
    u.to_string()
}

pub fn sites(store: &Store) -> Result<Vec<String>> {
    Ok(serde_json::from_str(&store.meta("browser_sites")?.unwrap_or_else(|| "[]".into()))?)
}
/// One more website the person lets Sprite use.
pub fn allow(store: &Store, host: &str) -> Result<()> {
    let mut all = sites(store)?;
    all.push(host.to_string());
    set_sites(store, all).map(drop)
}
pub fn set_sites(store: &Store, hosts: Vec<String>) -> Result<Vec<String>> {
    if hosts.len() > 100 {
        bail!("at most 100 websites");
    }
    let mut out = vec![];
    for h in hosts {
        if h.is_empty() || h.len() > 253 || h.contains(['/', ':', '?', '#', '@', '*']) {
            bail!("enter a website host");
        }
        let u = allowed_url(&format!("https://{h}"))?;
        let host = u.host_str().unwrap().trim_end_matches('.').to_string();
        if !out.contains(&host) {
            out.push(host);
        }
    }
    out.sort();
    store.set_meta("browser_sites", &serde_json::to_string(&out)?)?;
    Ok(out)
}

/// How long a step may take: the person gets time to answer a question,
/// and longer to do something themselves, such as signing in.
fn wait_of(s: &BrowserStep) -> u64 {
    match s.action {
        BrowserOp::Ask { .. } | BrowserOp::Permit { .. } => ASK_SECS,
        _ if s.confirm => 180,
        // A tap may start a download that the phone hands over first.
        _ => 90,
    }
}
pub const ASK_SECS: u64 = 600;
/// How long a phone may be silent and still count as open.
#[cfg(not(feature = "test-hooks"))]
const LISTEN_GAP: Duration = Duration::from_secs(10);
#[cfg(feature = "test-hooks")]
const LISTEN_GAP: Duration = Duration::from_secs(1);

/// Whether a session goes on, waits while the person has taken over, or is over.
pub fn state(store: &Store, session: &str) -> Result<String> {
    let mut db = store.db();
    let tx = db.transaction()?;
    expire(&tx)?;
    let state: Option<String> = tx
        .query_row("SELECT state FROM browser_sessions WHERE id=?1", [session], |r| r.get(0))
        .optional()?;
    tx.commit()?;
    Ok(state.unwrap_or_else(|| "ended".into()))
}

fn op(s: &BrowserStep) -> String {
    serde_json::to_value(&s.action).unwrap()["op"].as_str().unwrap().into()
}

fn finish_db(db: &Connection, id: &str, result: &BrowserSeen) -> Result<()> {
    let (model, operation, why): (String, String, String) = db.query_row("SELECT model, op, why FROM browser_steps WHERE id=?1", [id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })?;
    let changed = db.execute(
        "UPDATE browser_steps SET state='done', result=?2, payload='' WHERE id=?1 AND state!='done'",
        params![id, serde_json::to_string(result)?],
    )?;
    if changed > 0 {
        // Kept in the same transaction as the outcome, so retries cannot log twice.
        db.execute(
            "INSERT INTO access_log (at,agent_id,agent,tool,detail,ok,sent,bytes,gave) VALUES (?1,'model',?2,?3,?4,?5,?6,?7,'[]')",
            params![
                now() as i64,
                model,
                format!("browser:{operation}"),
                why,
                result.ok,
                result.outline,
                result.outline.len() as i64
            ],
        )?;
    }
    db.execute(
        "DELETE FROM browser_steps WHERE state='done' AND id NOT IN (SELECT id FROM browser_steps ORDER BY at DESC,rowid DESC LIMIT 500)",
        [],
    )?;
    // Access-log rows for browsers follow the same count retention; other tools are unaffected.
    db.execute(
        "DELETE FROM access_log WHERE tool LIKE 'browser:%' AND id NOT IN (SELECT id FROM access_log WHERE tool LIKE 'browser:%' ORDER BY id DESC LIMIT 500)",
        [],
    )?;
    Ok(())
}

fn expire(db: &Connection) -> Result<()> {
    let rows: Vec<(String, String)> = db
        .prepare("SELECT payload,state FROM browser_steps WHERE state!='done' AND expires<=?1")?
        .query_map([now() as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (raw, state) in rows {
        let d: BrowserDelivery = serde_json::from_str(&raw)?;
        let execution = if state == "queued" {
            BrowserExecution::NotExecuted
        } else {
            BrowserExecution::Unknown
        };
        finish_db(
            db,
            &d.step.id,
            &BrowserSeen::failed(&d, "timeout", "the browser did not answer in time; check before retrying", execution),
        )?;
        db.execute("UPDATE browser_sessions SET state='ended' WHERE id=?1", [&d.step.session])?;
    }
    db.execute("UPDATE browser_sessions SET state='ended' WHERE until<=?1", [now() as i64])?;
    Ok(())
}

fn queue(hub: &Hub, person: &str, store: &Store, s: &BrowserStep) -> Result<()> {
    validate(s)?;
    // The phone holds every navigation to these websites; the box refuses an
    // address outside them before it is ever sent.
    if let BrowserOp::Open { url } = &s.action {
        let host = allowed_url(url)?.host_str().unwrap_or("").trim_end_matches('.').to_lowercase();
        if !sites(store)?.contains(&host) {
            bail!("{host} is not among the websites the person allowed");
        }
    }
    let hash = sha256_hex(&serde_json::to_vec(s)?);
    let mut db = store.db();
    let tx = db.transaction()?;
    expire(&tx)?;
    if let Some(old) = tx
        .query_row("SELECT hash FROM browser_steps WHERE id=?1", [&s.id], |r| r.get::<_, String>(0))
        .optional()?
    {
        if old != hash {
            bail!("that step identifier already names a different action");
        }
        tx.commit()?;
        return Ok(());
    }
    let active: Option<(String, String, String, String)> = tx
        .query_row("SELECT id,device,executor,state FROM browser_sessions WHERE state!='ended'", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let device = if let Some((session, device, executor, state)) = active {
        if session != s.session {
            bail!("another browser session is active");
        }
        if state == "paused" {
            bail!("the person took over");
        }
        if executor != s.executor || (!s.device.is_empty() && s.device != device) {
            bail!("this session belongs to another browser");
        }
        device
    } else {
        let ended: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM browser_sessions WHERE id=?1)", [&s.session], |r| r.get(0))?;
        if ended {
            bail!("this browser session ended; start a new one");
        }
        let all = hub.browser.0.lock().unwrap();
        let devices: Vec<_> = all
            .keys()
            .filter(|(p, d, e)| p == person && e == &s.executor && (s.device.is_empty() || &s.device == d))
            .map(|(_, d, _)| d.clone())
            .collect();
        if devices.is_empty() {
            bail!("the Sprite app is not open on a phone");
        }
        if devices.len() != 1 {
            bail!("choose which phone should use the browser");
        }
        devices[0].clone()
    };
    // Keeping every receipt of the active session prevents retention from
    // making an old identifier executable again. Close is always available.
    let count: i64 = tx.query_row("SELECT count(*) FROM browser_steps WHERE session=?1", [&s.session], |r| r.get(0))?;
    if count >= 500 && !matches!(s.action, BrowserOp::Close) {
        bail!("this session has reached 500 steps; close it and start another");
    }
    let pending: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM browser_steps WHERE state!='done')", [], |r| r.get(0))?;
    if pending {
        bail!("a browser step is still running");
    }
    let d = BrowserDelivery {
        step: s.clone(),
        delivery: new_id("delivery"),
        expires_at: now() + wait_of(s),
    };
    tx.execute(
        "INSERT INTO browser_sessions VALUES (?1,?2,?3,'active',?4) ON CONFLICT(id) DO UPDATE SET until=excluded.until",
        params![s.session, device, s.executor, (now() + 600 + wait_of(s)) as i64],
    )?;
    tx.execute("INSERT INTO browser_steps (id,session,at,op,why,device,executor,model,hash,state,delivery,expires,payload) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'queued',?10,?11,?12)",
        params![s.id,s.session,now() as i64,op(s),s.why,device,s.executor,s.model,hash,d.delivery,d.expires_at as i64,serde_json::to_string(&d)?])?;
    tx.commit()?;
    Ok(())
}

pub async fn step(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, step: BrowserStep) -> std::result::Result<BrowserSeen, String> {
    let owned = hub.store(person_id).ok_or("the box is locked")?;
    if !Arc::ptr_eq(&owned, store) {
        return Err("the store belongs to another person".into());
    }
    let mut feed = hub.feed.subscribe();
    // The app asks for steps every few seconds. Between two of those, or
    // while a phone changes networks, it is open all the same.
    let until = tokio::time::Instant::now() + LISTEN_GAP;
    while let Err(e) = queue(hub, person_id, store, &step) {
        let why = e.to_string();
        if !why.contains("not open") || tokio::time::Instant::now() >= until {
            return Err(why);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    hub.bump();
    loop {
        if !hub.store(person_id).is_some_and(|s| Arc::ptr_eq(&s, store)) {
            let mut db = store.db();
            let tx = db.transaction().map_err(|e| e.to_string())?;
            tx.execute("UPDATE browser_steps SET expires=0 WHERE state!='done'", [])
                .map_err(|e| e.to_string())?;
            expire(&tx).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
        }
        let result = {
            let mut db = store.db();
            let tx = db.transaction().map_err(|e| e.to_string())?;
            expire(&tx).map_err(|e| e.to_string())?;
            let raw: Option<String> = tx
                .query_row("SELECT result FROM browser_steps WHERE id=?1", [&step.id], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            raw
        };
        if let Some(raw) = result {
            return serde_json::from_str(&raw).map_err(|e| e.to_string());
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), feed.changed()).await;
    }
}

pub async fn next(hub: &Hub, person: &str, device: &str, store: &Store, executor: &str, wait: u64) -> Result<Option<BrowserDelivery>> {
    if executor != "in_app" {
        bail!("unknown browser executor");
    }
    let key = (person.into(), device.into(), executor.into());
    let token = new_id("poll");
    {
        let mut all = hub.browser.0.lock().unwrap();
        if all.contains_key(&key) {
            bail!("this browser is already listening");
        }
        all.insert(key.clone(), token.clone());
    }
    let _guard = Listening(&hub.browser, key, token);
    let mut feed = hub.feed.subscribe();
    let until = tokio::time::Instant::now() + Duration::from_secs(wait.min(55));
    loop {
        let authenticated = hub.device(device)?.is_some_and(|d| d.person_id == person);
        let unlocked = hub.store(person).is_some_and(|s| std::ptr::eq(s.as_ref(), store));
        if !authenticated || !unlocked {
            bail!("this browser is no longer connected to an unlocked box");
        }
        let found = {
            let mut db = store.db();
            let tx = db.transaction()?;
            expire(&tx)?;
            let row: Option<String> = tx.query_row("SELECT payload FROM browser_steps WHERE device=?1 AND executor=?2 AND state IN ('queued','delivered') AND session IN (SELECT id FROM browser_sessions WHERE state='active') LIMIT 1", params![device,executor], |r|r.get(0)).optional()?;
            if let Some(ref raw) = row {
                let d: BrowserDelivery = serde_json::from_str(raw)?;
                tx.execute("UPDATE browser_steps SET state='delivered' WHERE id=?1", [&d.step.id])?;
            }
            tx.commit()?;
            row
        };
        if let Some(raw) = found {
            return Ok(Some(serde_json::from_str(&raw)?));
        }
        if tokio::time::timeout_at(until, feed.changed()).await.is_err() {
            return Ok(None);
        }
    }
}

pub fn done(store: &Store, device: &str, mut seen: BrowserSeen) -> Result<()> {
    if seen.outline.chars().count() > 20_000
        || seen.title.len() > 1000
        || seen.error.len() > 1000
        || seen.url.len() > 8192
        || seen.dialogs.len() > 20
        || seen.dialogs.iter().any(|d| d.len() > 200)
        || seen.code.len() > 100
        || seen.document.len() > 100
        || seen.shot.is_some()
    {
        bail!("browser result is too large or contains an unsupported picture");
    }
    if seen.ok && seen.execution != BrowserExecution::Executed {
        bail!("a successful step must have executed");
    }
    if seen.files.len() > 10 || !seen.ok && !seen.files.is_empty() {
        bail!("browser result names files it cannot have");
    }
    for id in &seen.files {
        if !valid_id(id) || store.file(id)?.is_none() {
            bail!("browser result names a file the box does not hold");
        }
    }
    seen.url = clean_url(&seen.url);
    let mut db = store.db();
    let tx = db.transaction()?;
    expire(&tx)?;
    let (owner, session, delivery, state, previous, operation): (String, String, String, String, Option<String>, String) = tx.query_row(
        "SELECT device,session,delivery,state,result,op FROM browser_steps WHERE id=?1",
        [&seen.id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    )?;
    if owner != device || session != seen.session || delivery != seen.delivery {
        bail!("this result belongs to another browser step");
    }
    if state == "done" {
        if previous.as_deref() != Some(&serde_json::to_string(&seen)?) {
            bail!("this browser step already ended");
        }
    } else {
        if state != "delivered" {
            bail!("this step has not been delivered");
        }
        finish_db(&tx, &seen.id, &seen)?;
        if operation == "close" || ["backgrounded", "closed"].contains(&seen.code.as_str()) {
            tx.execute("UPDATE browser_sessions SET state='ended' WHERE id=?1", [&session])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn control(store: &Store, device: &str, c: BrowserControl) -> Result<()> {
    if !["paused", "active", "ended"].contains(&c.state.as_str()) {
        bail!("invalid browser state");
    }
    let mut db = store.db();
    let tx = db.transaction()?;
    expire(&tx)?;
    let changed = tx.execute(
        "UPDATE browser_sessions SET state=?4,until=?5 WHERE id=?1 AND device=?2 AND executor=?3 AND state!='ended'",
        params![c.session, device, c.executor, c.state, (now() + 600) as i64],
    )?;
    if changed == 0 {
        let ended: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM browser_sessions WHERE id=?1 AND device=?2 AND executor=?3 AND state='ended')",
            params![c.session, device, c.executor],
            |r| r.get(0),
        )?;
        if c.state == "ended" && ended {
            tx.commit()?;
            return Ok(());
        }
        bail!("this browser session is no longer active");
    }
    if c.state != "active" {
        let rows: Vec<(String, String)> = tx
            .prepare("SELECT payload,state FROM browser_steps WHERE session=?1 AND state!='done'")?
            .query_map([&c.session], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (raw, state) in rows {
            let d: BrowserDelivery = serde_json::from_str(&raw)?;
            let result = BrowserSeen::failed(
                &d,
                if c.state == "paused" { "taken_over" } else { "closed" },
                if c.state == "paused" {
                    "the person took over"
                } else {
                    "the browser was closed"
                },
                if state == "queued" {
                    BrowserExecution::NotExecuted
                } else {
                    BrowserExecution::Unknown
                },
            );
            finish_db(&tx, &d.step.id, &result)?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn history(store: &Store, session: &str, limit: usize) -> Result<Vec<BrowserRecord>> {
    let db = store.db();
    let rows = db
        .prepare("SELECT id,session,at,op,why,state,result FROM browser_steps WHERE (?1='' OR session=?1) ORDER BY at DESC,rowid DESC LIMIT ?2")?
        .query_map(params![session, limit.min(500) as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as u64,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(id, session, at, op, why, state, result)| {
            Ok(BrowserRecord {
                id,
                session,
                at,
                op,
                why,
                state,
                result: result.map(|s| serde_json::from_str(&s)).transpose()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> (tempfile::TempDir, Arc<Hub>, String, Arc<Store>) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&crate::Config::new(dir.path(), "127.0.0.1:0".parse().unwrap()), None).unwrap();
        let text = std::fs::read_to_string(dir.path().join("claim.txt")).unwrap();
        let key = DeviceKey::generate();
        let claim = hub
            .claim(&ClaimRequest {
                code: text.lines().next().unwrap().into(),
                person_name: "Person".into(),
                device_name: "Phone".into(),
                device_key: key.public_b64(),
                person_key: String::new(),
            })
            .unwrap();
        let store = hub.store(&claim.person_id).unwrap();
        hub.browser
            .0
            .lock()
            .unwrap()
            .insert((claim.person_id.clone(), claim.device_id, "in_app".into()), "poll".into());
        (dir, hub, claim.person_id, store)
    }
    fn command(id: &str, session: &str) -> BrowserStep {
        BrowserStep {
            id: id.into(),
            session: session.into(),
            executor: "in_app".into(),
            device: String::new(),
            model: "test-model".into(),
            why: "Read the page".into(),
            confirm: false,
            action: BrowserOp::Read,
        }
    }
    #[test]
    fn expired_work_distinguishes_delivery_and_never_replays() {
        let (_dir, hub, person, store) = setup();
        for (session, delivered) in [("queued", false), ("delivered", true)] {
            queue(&hub, &person, &store, &command(session, session)).unwrap();
            let mut db = store.db();
            let tx = db.transaction().unwrap();
            tx.execute(
                "UPDATE browser_steps SET expires=0,state=?2 WHERE id=?1",
                params![session, if delivered { "delivered" } else { "queued" }],
            )
            .unwrap();
            expire(&tx).unwrap();
            tx.commit().unwrap();
            drop(db);
            let row = history(&store, session, 1).unwrap().remove(0).result.unwrap();
            assert_eq!(row.code, "timeout");
            assert_eq!(
                row.execution,
                if delivered {
                    BrowserExecution::Unknown
                } else {
                    BrowserExecution::NotExecuted
                }
            );
            assert!(done(&store, "not-the-owner", row).is_err());
            assert!(queue(&hub, &person, &store, &command("new", session)).is_err());
        }
        assert_eq!(store.access_log(10).unwrap().len(), 2);
    }
    #[test]
    fn ambiguity_restart_and_retention_are_bounded() {
        let (_dir, hub, person, store) = setup();
        hub.browser
            .0
            .lock()
            .unwrap()
            .insert((person.clone(), "second-phone".into(), "in_app".into()), "poll".into());
        assert!(
            queue(&hub, &person, &store, &command("ambiguous", "session"))
                .unwrap_err()
                .to_string()
                .contains("choose")
        );
        hub.browser.0.lock().unwrap().retain(|(_, d, _), _| d != "second-phone");
        queue(&hub, &person, &store, &command("restart", "restart")).unwrap();
        migrate(&store.db()).unwrap();
        let result = history(&store, "restart", 1).unwrap().remove(0).result.unwrap();
        assert_eq!(result.code, "restarted");
        assert_eq!(result.execution, BrowserExecution::Unknown);
        assert!(queue(&hub, &person, &store, &command("after_restart", "restart")).is_err());
        let mut open = command("elsewhere", "elsewhere");
        open.action = BrowserOp::Open {
            url: "https://example.org/".into(),
        };
        assert!(queue(&hub, &person, &store, &open).unwrap_err().to_string().contains("not among"));
        for i in 0..505 {
            if i % 100 == 0 {
                store.db().execute("UPDATE browser_sessions SET state='ended'", []).unwrap();
            }
            let s = command(&format!("step_{i}"), &format!("retention_{}", i / 100));
            queue(&hub, &person, &store, &s).unwrap();
            let mut db = store.db();
            let tx = db.transaction().unwrap();
            let raw: String = tx.query_row("SELECT payload FROM browser_steps WHERE id=?1", [&s.id], |r| r.get(0)).unwrap();
            let d: BrowserDelivery = serde_json::from_str(&raw).unwrap();
            finish_db(&tx, &s.id, &BrowserSeen::failed(&d, "refused", "not available", BrowserExecution::NotExecuted)).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(history(&store, "", 9999).unwrap().len(), 500);
        assert_eq!(store.access_log(9999).unwrap().len(), 500);
        assert_eq!(
            store
                .db()
                .query_row("SELECT count(*) FROM browser_steps WHERE payload!=''", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
