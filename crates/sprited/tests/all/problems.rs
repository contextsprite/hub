//! "This broke for me": a person reports that something went wrong, and
//! the box keeps it with the experiments that were on at that moment.

use serde_json::json;
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

#[tokio::test(flavor = "multi_thread")]
async fn a_report_keeps_the_experiments_that_were_on_when_it_was_made() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, &dir.path().join("data")).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    // One experiment is known, and it starts off.
    let list: Vec<Experiment> = phone.get("/v1/experiments").await;
    assert_eq!(list.iter().map(|e| (e.name.as_str(), e.on)).collect::<Vec<_>>(), [("request_recording", false)]);
    assert!(!list[0].title.is_empty());
    assert!(phone.get::<Vec<ProblemReport>>("/v1/problems").await.is_empty());
    assert!(phone.get::<Vec<ProblemGroup>>("/v1/problems/groups").await.is_empty());

    // A report made with nothing on names no experiment.
    let plain: ProblemReport = phone.post("/v1/problems", json!({ "place": "settings", "kind": "slower" })).await;
    assert_eq!((plain.place.as_str(), plain.kind, plain.seen), ("settings", ProblemKind::Slower, false));
    assert!(plain.experiments.is_empty() && plain.about.is_empty() && plain.said.is_empty() && plain.at > 0);

    // Switched on, the experiment is written into the reports made from then.
    let (status, list) = phone
        .send("PUT", "/v1/experiments", Some(json!({ "name": "request_recording", "on": true })))
        .await;
    assert_eq!(status, 200);
    assert_eq!(list[0]["on"], true);
    let wrong: ProblemReport = phone
        .post(
            "/v1/problems",
            json!({ "place": "chat", "about": "41", "kind": "wrong_answer", "said": " It gave last year's date. " }),
        )
        .await;
    assert_eq!(wrong.experiments, ["request_recording"]);
    assert_eq!((wrong.about.as_str(), wrong.said.as_str()), ("41", "It gave last year's date."));
    let again: ProblemReport = phone
        .post("/v1/problems", json!({ "place": "workflow", "about": "run-7", "kind": "wrong_answer" }))
        .await;

    // Switched off again, the reports already made still say it was on; a new one does not.
    assert_eq!(
        phone
            .send("PUT", "/v1/experiments", Some(json!({ "name": "request_recording", "on": false })))
            .await
            .0,
        200
    );
    assert!(!phone.get::<Vec<Experiment>>("/v1/experiments").await[0].on);
    let stuck: ProblemReport = phone.post("/v1/problems", json!({ "place": "card", "kind": "refused_or_stuck" })).await;
    assert!(stuck.experiments.is_empty());

    // Newest first, as they were stored, and no more than asked for.
    let all: Vec<ProblemReport> = phone.get("/v1/problems").await;
    assert_eq!(all, [stuck.clone(), again.clone(), wrong.clone(), plain.clone()]);
    assert_eq!(all[2].experiments, ["request_recording"]);
    let two: Vec<ProblemReport> = phone.get("/v1/problems?limit=2").await;
    assert_eq!(two, [stuck.clone(), again.clone()]);

    // One is looked at.
    assert_eq!(phone.send("POST", &format!("/v1/problems/{}/seen", wrong.id), None).await.0, 200);
    assert_eq!(phone.send("POST", "/v1/problems/9999/seen", None).await.0, 404);
    let all: Vec<ProblemReport> = phone.get("/v1/problems").await;
    assert_eq!(
        all.iter().map(|r| (r.id, r.seen)).collect::<Vec<_>>(),
        [(stuck.id, false), (again.id, false), (wrong.id, true), (plain.id, false)]
    );

    // Counted by experiment and kind: the most reported first, those made with none on under the empty name.
    let groups: Vec<ProblemGroup> = phone.get("/v1/problems/groups").await;
    assert_eq!(groups.len(), 3);
    assert_eq!(
        (
            groups[0].experiment.as_str(),
            groups[0].kind,
            groups[0].count,
            groups[0].unseen,
            groups[0].latest
        ),
        ("request_recording", ProblemKind::WrongAnswer, 2, 1, again.at)
    );
    let rest: Vec<_> = groups[1..].iter().map(|g| (g.experiment.as_str(), g.kind, g.count, g.unseen)).collect();
    assert!(
        rest.contains(&("", ProblemKind::RefusedOrStuck, 1, 1)) && rest.contains(&("", ProblemKind::Slower, 1, 1)),
        "{rest:?}"
    );

    // The sentence has a longest length, counted in characters; nothing is kept of one that is longer.
    let most: ProblemReport = phone
        .post(
            "/v1/problems",
            json!({ "place": "chat", "kind": "other", "said": "é".repeat(PROBLEM_SAID_MAX) }),
        )
        .await;
    assert_eq!(most.said.chars().count(), PROBLEM_SAID_MAX);
    let (status, said) = phone
        .send(
            "POST",
            "/v1/problems",
            Some(json!({ "place": "chat", "kind": "other", "said": "é".repeat(PROBLEM_SAID_MAX + 1) })),
        )
        .await;
    assert_eq!(status, 400);
    assert!(said.to_string().contains("too long"), "{said}");

    // A report says where it was made and of what kind; an experiment nobody knows cannot be switched.
    assert_eq!(phone.send("POST", "/v1/problems", Some(json!({ "place": " ", "kind": "other" }))).await.0, 400);
    assert_eq!(phone.send("POST", "/v1/problems", Some(json!({ "place": "chat", "kind": "odd" }))).await.0, 400);
    assert_eq!(phone.send("POST", "/v1/problems", Some(json!({ "place": "chat" }))).await.0, 400);
    assert_eq!(
        phone.send("PUT", "/v1/experiments", Some(json!({ "name": "nothing", "on": true }))).await.0,
        404
    );
    assert_eq!(phone.get::<Vec<ProblemReport>>("/v1/problems").await.len(), 5);
}
