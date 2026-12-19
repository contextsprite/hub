//! Subscriptions and things that look wrong in the person's bank
//! transactions. Fixed rules, so every warning can be explained:
//!
//! - a subscription: the same payee charging a steady amount (within 8%)
//!   at a regular interval (weekly, monthly, quarterly, yearly), seen at
//!   least three times, or twice for monthly or longer with the same
//!   amount (within 1%);
//! - for transactions that just came in: a new subscription, a
//!   subscription's price change, an unusually large payment (over three
//!   times the 90th percentile of past payments and at least 100), a
//!   sizeable first payment to someone new (50 or more), the same charge
//!   twice in a day, a payment in another currency, and a subscription
//!   that did not charge when expected.
//!
//! Nothing here asks a model. The warnings are shown to the box's model
//! on its next round, which decides whether to tell the person.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use chrono::NaiveDate;
use regex::Regex;
use serde_json::{Value, json};

use crate::store::Store;

/// One booked transaction, as the rules see it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tx {
    pub id: String,
    pub day: NaiveDate,
    /// Negative: money out.
    pub amount: f64,
    pub currency: String,
    pub counterparty: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Subscription {
    pub key: String,
    pub name: String,
    pub amount: f64,
    pub currency: String,
    pub cadence: &'static str,
    pub per_month: f64,
    pub last: NaiveDate,
    pub next_expected: NaiveDate,
    pub times_seen: usize,
}

/// A warning: `key` says which it is, so it is given once.
#[derive(Debug, Clone, PartialEq)]
pub struct Warning {
    pub key: String,
    pub text: String,
}

/// (name, shortest gap, longest gap, days) of each rhythm.
const CADENCES: [(&str, i64, i64, f64); 4] = [
    ("weekly", 6, 8, 7.0),
    ("monthly", 26, 34, 30.4),
    ("quarterly", 84, 98, 91.0),
    ("yearly", 350, 380, 365.0),
];
const LARGE_MIN: f64 = 100.0;
const NEW_PAYEE_MIN: f64 = 50.0;
const HOME: &str = "EUR";

static NOT_LETTERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z ]+").unwrap());
static FILLER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(bv|b v|nl|ltd|inc|gmbh|sepa|ideal|pas|cct)\b").unwrap());
/// Payment go-betweens: one name, many shops behind it. No subscription
/// or new-payee guesses for these.
static BETWEEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)paypal|klarna|adyen|stripe|mollie|buckaroo|riverty|afterpay|global[\s-]?e|multisafepay|pay\.nl|ccv|worldline|tikkie|betaalverzoek|apple\.com/bill|google pay").unwrap()
});

/// "Albert Heijn 1234 Utrecht" is "albert heijn utrecht": card terminals add numbers.
pub fn payee(name: &str) -> String {
    let lower = name.to_lowercase();
    let plain = NOT_LETTERS.replace_all(&lower, " ");
    let plain = FILLER.replace_all(&plain, " ");
    let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.is_empty() { name.trim().to_lowercase() } else { words }
}

pub fn intermediary(name: &str) -> bool {
    BETWEEN.is_match(name)
}

fn median(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

pub fn subscriptions(rows: &[Tx]) -> Vec<Subscription> {
    let mut by: BTreeMap<String, Vec<&Tx>> = BTreeMap::new();
    for r in rows
        .iter()
        .filter(|r| r.amount < 0.0 && !r.counterparty.is_empty() && !intermediary(&r.counterparty))
    {
        by.entry(payee(&r.counterparty)).or_default().push(r);
    }
    let mut subs = Vec::new();
    for (key, mut txs) in by {
        txs.sort_by_key(|r| r.day);
        let mut amounts: Vec<f64> = txs.iter().map(|r| -r.amount).collect();
        amounts.sort_by(f64::total_cmp);
        let med = median(&amounts);
        let steady: Vec<&&Tx> = txs.iter().filter(|r| (-r.amount - med).abs() <= (0.08 * med).max(0.5)).collect();
        if steady.len() < 2 {
            continue;
        }
        let mut gaps: Vec<f64> = steady
            .windows(2)
            .map(|w| (w[1].day - w[0].day).num_days())
            .filter(|d| *d > 0)
            .map(|d| d as f64)
            .collect();
        if gaps.is_empty() {
            continue;
        }
        let all = gaps.clone();
        gaps.sort_by(f64::total_cmp);
        let gap = median(&gaps);
        let Some(cadence) = CADENCES.iter().find(|c| c.1 as f64 <= gap && gap <= c.2 as f64) else {
            continue;
        };
        if !all.iter().all(|g| cadence.1 as f64 <= *g && *g <= cadence.2 as f64) {
            continue;
        }
        let paid: Vec<f64> = steady.iter().map(|r| -r.amount).collect();
        let same = paid.iter().cloned().fold(f64::MIN, f64::max) - paid.iter().cloned().fold(f64::MAX, f64::min) <= 0.01 * med;
        if steady.len() < 3 && (cadence.0 == "weekly" || !same) {
            continue;
        }
        let last = steady[steady.len() - 1];
        subs.push(Subscription {
            key,
            name: last.counterparty.clone(),
            amount: round2(-last.amount),
            currency: if last.currency.is_empty() { HOME.into() } else { last.currency.clone() },
            cadence: cadence.0,
            per_month: round2(-last.amount * 30.4 / cadence.3),
            last: last.day,
            next_expected: last.day + chrono::Duration::days(cadence.3.round() as i64),
            times_seen: steady.len(),
        });
    }
    subs.sort_by(|a, b| b.per_month.total_cmp(&a.per_month));
    subs
}

fn money(x: f64, currency: &str) -> String {
    let whole = format!("{:.2}", x.abs());
    let (units, cents) = whole.split_once('.').unwrap_or((&whole, "00"));
    let mut grouped = String::new();
    for (n, digit) in units.chars().enumerate() {
        if n > 0 && (units.len() - n) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if currency.is_empty() || currency == HOME {
        format!("€{grouped}.{cents}")
    } else {
        format!("{currency} {grouped}.{cents}")
    }
}

/// Warnings about `new` transactions, judged against `history`: all
/// that came before them.
pub fn anomalies(new: &[Tx], history: &[Tx], today: NaiveDate) -> Vec<Warning> {
    let mut out = Vec::new();
    let mut warn = |key: String, text: String| out.push(Warning { key, text });
    let before = subscriptions(history);
    let both: Vec<Tx> = history.iter().chain(new).cloned().collect();
    let after = subscriptions(&both);
    let seen: HashSet<String> = history.iter().filter(|r| !r.counterparty.is_empty()).map(|r| payee(&r.counterparty)).collect();
    let mut past: Vec<f64> = history.iter().filter(|r| r.amount < 0.0).map(|r| -r.amount).collect();
    past.sort_by(f64::total_cmp);
    let p90 = if past.is_empty() {
        0.0
    } else {
        past[(0.9 * (past.len() - 1) as f64) as usize]
    };

    for s in after.iter().filter(|s| !before.iter().any(|b| b.key == s.key)) {
        warn(
            format!("newsub:{}", s.key),
            format!("Looks like a new {} subscription: {}, {}.", s.cadence, s.name, money(s.amount, &s.currency)),
        );
    }
    for r in new.iter().filter(|r| r.amount < 0.0) {
        let (amount, key) = (-r.amount, payee(&r.counterparty));
        let who = if r.counterparty.is_empty() { "someone" } else { &r.counterparty };
        if let Some(sub) = before
            .iter()
            .find(|s| s.key == key)
            .filter(|s| (amount - s.amount).abs() > (0.05 * s.amount).max(0.5))
        {
            warn(
                format!("price:{key}:{}", r.day),
                format!(
                    "{} charged {} on {}, usually {}.",
                    sub.name,
                    money(amount, HOME),
                    r.day,
                    money(sub.amount, HOME)
                ),
            );
        } else if before.iter().any(|s| s.key == key) {
            // A subscription charging what it always does.
        } else if !past.is_empty() && amount >= LARGE_MIN.max(3.0 * p90) {
            warn(
                format!("large:{}", r.id),
                format!("Unusually large payment: {} to {who} on {}.", money(amount, HOME), r.day),
            );
        } else if !seen.contains(&key) && amount >= NEW_PAYEE_MIN && !intermediary(who) {
            warn(
                format!("newpayee:{}", r.id),
                format!("First payment to {who}: {} on {}.", money(amount, HOME), r.day),
            );
        }
        if !r.currency.is_empty() && r.currency != HOME {
            warn(
                format!("fx:{}", r.id),
                format!("Payment in {}: {} to {who}.", r.currency, money(amount, &r.currency)),
            );
        }
    }
    let mut groups: BTreeMap<(String, NaiveDate, i64), (usize, &str)> = BTreeMap::new();
    for r in new.iter().filter(|r| r.amount < 0.0) {
        let group = groups
            .entry((payee(&r.counterparty), r.day, (r.amount * 100.0).round() as i64))
            .or_insert((0, &r.counterparty));
        group.0 += 1;
    }
    for ((key, day, cents), (n, name)) in groups {
        if n > 1 && -cents >= 500 {
            warn(
                format!("dup:{key}:{day}:{cents}"),
                format!("Charged twice on {day}: {n} x {} by {name}.", money(cents as f64 / 100.0, HOME)),
            );
        }
    }
    let charged: HashSet<String> = new.iter().map(|r| payee(&r.counterparty)).collect();
    for s in &before {
        let grace = if s.cadence == "weekly" { 3 } else { 7 };
        if s.next_expected + chrono::Duration::days(grace) <= today && !charged.contains(&s.key) && s.last < s.next_expected {
            warn(
                format!("missed:{}:{}", s.key, s.next_expected),
                format!(
                    "{} usually charges {} {}; nothing since {} (expected around {}). Cancelled, or a payment problem?",
                    s.name,
                    money(s.amount, &s.currency),
                    s.cadence,
                    s.last,
                    s.next_expected
                ),
            );
        }
    }
    out
}

const SEEN: &str = "money_seen";

/// The rules over this person's transactions, for the ones with these
/// ids that just came in: the warnings not given before, in words. The
/// subscriptions found are kept as the table `subscription`.
pub fn check(store: &Store, new_ids: &[String], today: NaiveDate) -> Vec<String> {
    let Ok(rows) = store.items_of("transaction", 6000) else {
        return Vec::new();
    };
    let all: Vec<Tx> = rows
        .into_iter()
        .filter_map(|(id, payload)| {
            let f: Value = serde_json::from_str(&payload).ok()?;
            Some(Tx {
                id,
                day: NaiveDate::parse_from_str(f["day"].as_str()?, "%Y-%m-%d").ok()?,
                amount: f["amount"].as_f64().or_else(|| f["amount"].as_str()?.parse().ok())?,
                currency: f["currency"].as_str().unwrap_or("").to_string(),
                counterparty: f["counterparty"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect();
    if all.is_empty() {
        return Vec::new();
    }
    let (new, history): (Vec<Tx>, Vec<Tx>) = all.iter().cloned().partition(|t| new_ids.contains(&t.id));
    keep_subscriptions(store, &subscriptions(&all));
    let mut seen: Vec<String> = store
        .meta(SEEN)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let mut out = Vec::new();
    for warning in anomalies(&new, &history, today) {
        if !seen.contains(&warning.key) {
            seen.push(warning.key);
            out.push(warning.text);
        }
    }
    if seen.len() > 1000 {
        seen.drain(..seen.len() - 1000);
    }
    let _ = store.set_meta(SEEN, &serde_json::to_string(&seen).unwrap_or_default());
    out
}

fn keep_subscriptions(store: &Store, subs: &[Subscription]) {
    let column = |name: &str, kind: &str| crate::store::TableColumn {
        name: name.into(),
        kind: kind.into(),
    };
    let columns = [
        column("amount", "number"),
        column("currency", "text"),
        column("cadence", "text"),
        column("per_month", "number"),
        column("last", "date"),
        column("next_expected", "date"),
        column("times_seen", "number"),
    ];
    let about = "Payments that come back at a steady amount and rhythm, found by fixed rules in the bank transactions.";
    let Ok(table) = store.table_define("subscription", about, &columns, "box") else {
        return;
    };
    let rows: Vec<Value> = subs
        .iter()
        .map(|s| {
            json!({ "key": s.key, "title": s.name, "at": s.last.to_string(), "amount": s.amount, "currency": s.currency, "cadence": s.cadence,
                    "per_month": s.per_month, "last": s.last.to_string(), "next_expected": s.next_expected.to_string(), "times_seen": s.times_seen })
        })
        .collect();
    // One that no longer holds leaves the table.
    let gone: Vec<String> = store
        .items_of("subscription", 2000)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, payload)| serde_json::from_str::<Value>(&payload).ok()?["key"].as_str().map(str::to_string))
        .filter(|key| !subs.iter().any(|s| s.key == *key))
        .collect();
    let _ = store.records_drop("subscription", &gone);
    let _ = crate::mcp::put_rows(store, &table, &rows);
    // The first time there is something to show, a page for it is put
    // among the person's views. Once: if they delete it, it stays gone.
    if !subs.is_empty() && store.meta(PAGE_MADE).ok().flatten().is_none() {
        let queries = json!({ "subscriptions": "SELECT title, amount, currency, cadence, per_month, last, next_expected FROM subscription ORDER BY per_month DESC LIMIT 200" });
        if store
            .view_put(
                PAGE,
                "Subscriptions",
                "What you pay for again and again, as found in your bank transactions.",
                &queries.to_string(),
                PAGE_HTML,
                "box",
            )
            .is_ok()
        {
            let _ = store.set_meta(PAGE_MADE, "1");
        }
    }
}

/// The page that lists the subscriptions, by its id among the views.
pub const PAGE: &str = "subscriptions";
const PAGE_MADE: &str = "subscriptions_page";
const PAGE_HTML: &str = include_str!("subscriptions.html");

#[cfg(test)]
mod tests {
    use super::*;

    fn tx(id: &str, day: &str, amount: f64, who: &str) -> Tx {
        Tx {
            id: id.into(),
            day: NaiveDate::parse_from_str(day, "%Y-%m-%d").unwrap(),
            amount,
            currency: "EUR".into(),
            counterparty: who.into(),
        }
    }

    #[test]
    fn a_payee_is_its_name_without_terminal_numbers() {
        assert_eq!(payee("Albert Heijn 1234 Utrecht"), "albert heijn utrecht");
        assert_eq!(payee("Streaming B.V. NL"), "streaming");
        assert!(intermediary("PayPal Europe") && !intermediary("Streaming"));
    }

    #[test]
    fn steady_charges_are_a_subscription_and_changes_are_warned_of() {
        let mut history = vec![
            tx("1", "2026-08-03", -12.99, "Streaming BV"),
            tx("2", "2026-09-03", -12.99, "Streaming BV"),
            tx("3", "2026-10-03", -12.99, "Streaming BV"),
            tx("4", "2026-10-10", -40.0, "Albert Heijn 12 Utrecht"),
            tx("5", "2026-10-17", -22.0, "Albert Heijn 99 Utrecht"),
            tx("6", "2026-06-01", -9.0, "Gym Club"),
            tx("7", "2026-07-01", -9.0, "Gym Club"),
            tx("8", "2026-08-01", -9.0, "Gym Club"),
            tx("9", "2026-10-01", 2500.0, "Employer"),
        ];
        let subs = subscriptions(&history);
        assert_eq!(
            subs.iter().map(|s| (s.name.as_str(), s.cadence, s.amount)).collect::<Vec<_>>(),
            [("Streaming BV", "monthly", 12.99), ("Gym Club", "monthly", 9.0)]
        );
        assert_eq!(subs[0].next_expected.to_string(), "2026-11-02");

        let new = vec![
            tx("n1", "2026-11-03", -15.99, "Streaming BV"),
            tx("n2", "2026-11-04", -700.0, "Garage Jansen"),
            tx("n3", "2026-11-04", -60.0, "New Shop"),
            tx("n4", "2026-11-05", -8.0, "Bakery"),
            tx("n5", "2026-11-05", -8.0, "Bakery"),
            tx("n6", "2026-11-05", -30.0, "PayPal Europe"),
            Tx {
                currency: "USD".into(),
                ..tx("n7", "2026-11-05", -20.0, "Albert Heijn 12 Utrecht")
            },
        ];
        let today = NaiveDate::from_ymd_opt(2026, 11, 6).unwrap();
        let texts: Vec<String> = anomalies(&new, &history, today).into_iter().map(|w| w.text).collect();
        assert_eq!(
            texts,
            [
                "Streaming BV charged €15.99 on 2026-11-03, usually €12.99.",
                "Unusually large payment: €700.00 to Garage Jansen on 2026-11-04.",
                "First payment to New Shop: €60.00 on 2026-11-04.",
                "Payment in USD: USD 20.00 to Albert Heijn 12 Utrecht.",
                "Charged twice on 2026-11-05: 2 x €8.00 by Bakery.",
                "Gym Club usually charges €9.00 monthly; nothing since 2026-08-01 (expected around 2026-08-31). Cancelled, or a payment problem?",
            ],
        );
        // A third steady charge from someone new makes a subscription, said once it is one.
        history.extend([tx("a", "2026-09-10", -5.0, "Cloud Storage"), tx("b", "2026-10-10", -5.0, "Cloud Storage")]);
        let texts: Vec<String> = anomalies(&[tx("c", "2026-11-10", -5.0, "Cloud Storage")], &history[..9], today)
            .into_iter()
            .map(|w| w.text)
            .collect();
        assert!(!texts.iter().any(|t| t.contains("new monthly")), "{texts:?}");
        let texts: Vec<String> = anomalies(&[tx("d", "2026-11-10", -45.0, "Other")], &history, today)
            .into_iter()
            .map(|w| w.text)
            .collect();
        assert!(!texts.iter().any(|t| t.contains("Cloud")), "{texts:?}");
        assert_eq!(money(1234567.5, "EUR"), "€1,234,567.50");
    }
}
