//! Wake-ups through the push relay.
//!
//! Apple and Google deliver a push only from whoever holds the app's push
//! key, and that key cannot sit on every box. So the box asks a small relay
//! to send it. The request names a device's push token and a kind
//! (`restart`, `checkin`, `news`) and carries nothing the box holds.

use std::sync::Arc;
use std::time::Duration;

use sprite_proto::{PushRequest, PushSent};

use crate::hub::Hub;

/// A lease this close to running out gets a check-in push to renew it.
const RENEW_WITHIN_SECS: u64 = 5 * 24 * 3600;

/// Ask the relay which network it sees this box come from.
pub async fn refresh_net(hub: &Hub) {
    if hub.push_url.is_empty() {
        return;
    }
    let sent = hub.http.get(format!("{}/v1/net", hub.push_url)).timeout(Duration::from_secs(10)).send().await;
    if let Ok(resp) = sent
        && let Ok(seen) = resp.json::<PushSent>().await
    {
        hub.net_seen(&seen.net);
    }
}

/// Send one kind of wake-up to every device it concerns. Returns how many
/// the relay accepted.
pub async fn wake(hub: &Hub, kind: &str) -> usize {
    let targets = hub.push_targets((kind == "checkin").then_some(RENEW_WITHIN_SECS));
    send(hub, targets, kind, None).await
}

/// Tell a person the box has a notice for them: on the device they are
/// using, or on all their devices when they are using none. The push names
/// the notice by number; the device asks the box for its words. A device
/// that holds a connection is told on that, with no relay in between.
pub async fn news(hub: &Hub, person_id: &str, notice: u64) -> usize {
    let (held, pushed): (Vec<_>, Vec<_>) = hub
        .news_targets_of(person_id)
        .into_iter()
        .partition(|(_, target)| target.platform == crate::presence::HELD);
    let told = held.iter().filter(|(device_id, _)| hub.tell_held(device_id, notice)).count();
    told + send(hub, pushed, "news", Some(notice)).await
}

async fn send(hub: &Hub, targets: Vec<(String, sprite_proto::PushTarget)>, kind: &str, notice: Option<u64>) -> usize {
    if hub.push_url.is_empty() {
        return 0;
    }
    let mut accepted = 0;
    for (device_id, target) in targets {
        let req = PushRequest {
            platform: target.platform,
            token: target.token,
            environment: target.environment,
            kind: kind.to_string(),
            box_id: hub.box_id.clone(),
            r#ref: notice,
        };
        let sent = hub
            .http
            .post(format!("{}/v1/push", hub.push_url))
            .timeout(Duration::from_secs(15))
            .json(&req)
            .send()
            .await;
        match sent {
            Ok(resp) if resp.status().is_success() => {
                accepted += 1;
                if let Ok(seen) = resp.json::<PushSent>().await {
                    hub.net_seen(&seen.net);
                }
            }
            // The platform no longer delivers to that token: stop using it.
            // The app gives a new one the next time it is opened.
            Ok(resp) if resp.status() == reqwest::StatusCode::GONE => {
                let gone = sprite_proto::PushTarget {
                    platform: req.platform,
                    token: String::new(),
                    environment: String::new(),
                };
                let _ = hub.push_target_set(&device_id, &gone);
            }
            Ok(resp) => eprintln!("sprited: the push relay refused a wake-up ({})", resp.status()),
            Err(e) => eprintln!("sprited: the push relay could not be reached ({})", e.without_url()),
        }
    }
    accepted
}

/// After a start: wake leased phones while anyone is still locked, a few
/// times and then no more. Once a day: renew leases that are running out.
pub fn spawn(hub: Arc<Hub>) {
    if hub.push_url.is_empty() {
        return;
    }
    tokio::spawn(async move {
        refresh_net(&hub).await;
        for wait in [0, 60, 600] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            if hub.push_targets(None).is_empty() {
                break;
            }
            let n = wake(&hub, "restart").await;
            println!("sprited: asked {n} leased device(s) to unlock");
        }
        loop {
            tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
            refresh_net(&hub).await;
            wake(&hub, "checkin").await;
        }
    });
}
