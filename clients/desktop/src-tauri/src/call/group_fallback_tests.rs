//! An answer whose winner never comes (`group_fallback`), in the call of three of
//! `group_recover_mesh`: real accounts, real sealing, the real hang-up, offer, claim, winner
//! and terminal handlers; the engines and the relay's mailboxes played. Getting in as a
//! return is the mesh's stand-in for the app's (`Mesh::rejoin`: the call installed as a
//! return, then `group_rejoin::begin` and its watch) — the app's starts the call's audio
//! first, which a unit test never does.
//!
//! Alice started the call; Bob (`t`) is in it with her; Carol (`k`) is rung by both and
//! answers.

use std::sync::Mutex as StdMutex;
use std::time::Duration;

use super::group_fallback::{watch, Waits};
use super::group_recover::{Cadence, CADENCE};
use super::group_recover_mesh::*;
use super::group_seen::SeenCall;
use super::group_signal::handle_group_answer_signal;
use super::group_test_mesh::*;
use crate::*;

const QUICK: Cadence = Cadence {
    again: Duration::from_secs(1),
    ..CADENCE
};

/// The waits, shortened.
const FAST: Waits = Waits {
    starter_in: Duration::from_millis(3000),
    starter_left: Duration::from_millis(1200),
};

/// Which wait an answer gave up at, told apart with room to spare on a slow machine: the
/// short one, or one far longer than any bound the tests put on the short one.
const APART: Waits = Waits {
    starter_in: Duration::from_secs(30),
    starter_left: Duration::from_millis(1200),
};

/// Generous bounds for what includes real sealing in a debug build on a slow machine.
const SLACK: Duration = Duration::from_secs(20);

/// When the way into the call was taken, if it was: the moment the fallback acted, not
/// when the way in (real sealing to every member) was done.
#[derive(Default)]
struct Taken(StdMutex<Option<tokio::time::Instant>>);

impl Taken {
    fn at(&self) -> Option<tokio::time::Instant> {
        *self.0.lock().unwrap()
    }

    fn called(&self) -> bool {
        self.at().is_some()
    }
}

/// (Alice, Bob in the call with her, Carol ringing with both their offers).
async fn carol_rung(mesh: &Mesh) -> (usize, usize, usize) {
    let a = mesh.alice();
    let k = (0..3).find(|&j| j != a).unwrap();
    let t = (0..3).find(|&j| j != a && j != k).unwrap();
    let offers = mesh.unrung(k).await;
    mesh.ring(k, &offers).await;
    (a, t, k)
}

/// A way into the call, as `watch` takes one.
type GetIn = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// Carol's way in as a return, as the app's after its audio; `called` says when it was taken.
fn by_mesh(
    mesh: &std::sync::Arc<Mesh>,
    k: usize,
    called: &std::sync::Arc<Taken>,
) -> impl FnOnce(Arc<Mutex<Session>>, SeenCall) -> GetIn {
    let (mesh, called) = (mesh.clone(), called.clone());
    move |_, seen| {
        Box::pin(async move {
            *called.0.lock().unwrap() = Some(tokio::time::Instant::now());
            assert!(!seen.present.is_empty(), "nobody to get in with");
            drop(mesh.rejoin(k, QUICK, |_, _| {}).await);
            Ok(())
        })
    }
}

async fn claiming(mesh: &Mesh, k: usize) -> bool {
    mesh.nodes[k]
        .dev
        .inner
        .lock()
        .await
        .group_claiming
        .is_some()
}

/// Until Carol and Bob hear each other, and both know it (bounded).
async fn carol_hears_bob(mesh: &Mesh, k: usize, t: usize) {
    let (kk, tk) = (mesh.nodes[k].dev.key.clone(), mesh.nodes[t].dev.key.clone());
    let deadline = tokio::time::Instant::now() + SLACK;
    loop {
        let heard = mesh.engines.lock().unwrap().heard.contains(&pair(k, t));
        let knows = |j: usize, of: &String| {
            let inner = mesh.nodes[j].dev.inner.clone();
            let of = of.clone();
            async move {
                let s = inner.lock().await;
                s.group_call
                    .as_ref()
                    .is_some_and(|c| c.connected.lock().unwrap().contains_key(&of))
            }
        };
        if heard && knows(k, &tk).await && knows(t, &kk).await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Carol and Bob never heard each other"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The claim Carol's answer sent Alice, as Alice's delivery loop hands it over.
fn carols_claim(mesh: &Mesh, k: usize, nonce: &str) -> InboundEvent {
    let carol = &mesh.nodes[k];
    InboundEvent::GroupCallAnswerClaimedV2 {
        sender_identity_key: carol.dev.key.clone(),
        group_id: mesh.g.group_id.clone(),
        call_instance_id: mesh.g.ring.call_instance.clone(),
        ring_id: mesh.g.ring.ring_id.clone(),
        claim_nonce: nonce.into(),
        answering_device_id: "0".into(),
        reply_to_mailbox: carol.dev.client.device_mailbox(&carol.name, "0").unwrap(),
        expires_at: mesh.g.ring.deadline.expires_at,
    }
}

/// Alice leaves the call (Bob is in it: a leave — Carol's ring goes on, Alice's offer
/// withdrawn) and her device goes dark. Carol answers: her claim goes to Alice, who says
/// nothing. After the shorter wait (the starter has left) Carol gets in by herself, as
/// "Join call" does, and hears Bob — nothing rang anywhere. Then Alice's device comes back
/// and names Carol the winner of the claim it finally got: it changes nothing — no second
/// install, the pair untouched. (It used to sit on "connecting…" until the claim's
/// deadline, up to a minute.)
#[tokio::test]
async fn an_answer_the_departed_starter_cannot_decide_gets_in_by_itself() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, t, k) = carol_rung(&mesh).await;
    mesh.leave(a, false).await;
    mesh.offline(a).await;
    let nonce = mesh.nodes[k].dev.answered().await;
    crate::engine::observed::take();
    let called = std::sync::Arc::new(Taken::default());
    let started = tokio::time::Instant::now();
    let dev = &mesh.nodes[k].dev;
    watch(
        &dev.inner,
        &dev.client,
        &mesh.g.ring.call_instance,
        &nonce,
        APART,
        by_mesh(&mesh, k, &called),
    )
    .await;
    let gave_up = called.at().expect("never tried to get in") - started;
    // At the short wait (the starter has left), not the long one.
    assert!(
        gave_up >= APART.starter_left && gave_up < APART.starter_in / 2,
        "gave up after {gave_up:?}"
    );
    assert!(!claiming(&mesh, k).await);
    carol_hears_bob(&mesh, k, t).await;
    nothing_rang();
    let install = {
        let s = dev.inner.lock().await;
        let call = s.group_call.as_ref().expect("Carol is in the call");
        assert!(call.rejoin.is_some(), "not in as a return");
        call.install
    };
    // Alice's device back: the claim reaches it now, and it names Carol.
    mesh.online(a).await;
    handle_group_answer_signal(
        &mesh.nodes[a].dev.inner,
        &mesh.nodes[a].dev.client,
        carols_claim(&mesh, k, &nonce),
    )
    .await;
    mesh.flush_controls(a).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    {
        let s = dev.inner.lock().await;
        let call = s
            .group_call
            .as_ref()
            .expect("the late winner ended Carol's call");
        assert_eq!(call.install, install, "installed again");
        assert!(s.group_claiming.is_none());
    }
    let e = mesh.engines.lock().unwrap();
    assert!(e.heard.contains(&pair(k, t)), "the pair was disturbed");
    assert_eq!(e.connects.get(&pair(k, t)).copied(), Some(1));
}

/// Alice is still in the call but cut off (her network gone): Carol's answer waits the
/// longer wait — the starter is there, and normally answers at once — and then gets in by
/// itself all the same.
#[tokio::test]
async fn an_answer_waits_longer_while_the_starter_is_in_the_call() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, t, k) = carol_rung(&mesh).await;
    mesh.offline(a).await;
    let nonce = mesh.nodes[k].dev.answered().await;
    let called = std::sync::Arc::new(Taken::default());
    let dev = &mesh.nodes[k].dev;
    let started = tokio::time::Instant::now();
    let watching = {
        let (inner, client) = (dev.inner.clone(), dev.client.clone());
        let instance = mesh.g.ring.call_instance.clone();
        let join = by_mesh(&mesh, k, &called);
        tokio::spawn(async move { watch(&inner, &client, &instance, &nonce, FAST, join).await })
    };
    tokio::time::sleep(FAST.starter_left + Duration::from_millis(600)).await;
    assert!(
        claiming(&mesh, k).await && !called.called(),
        "gave up on a starter still in the call at the shorter wait"
    );
    watching.await.unwrap();
    let gave_up = called.at().expect("never got in") - started;
    assert!(gave_up >= FAST.starter_in, "gave up after {gave_up:?}");
    carol_hears_bob(&mesh, k, t).await;
}

/// The winner comes in time: the answer is the starter's to decide, and the watch does
/// nothing.
#[tokio::test]
async fn an_answer_named_in_time_is_left_to_its_join() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (_, _, k) = carol_rung(&mesh).await;
    let nonce = mesh.nodes[k].dev.answered().await;
    let called = std::sync::Arc::new(Taken::default());
    let dev = &mesh.nodes[k].dev;
    let watching = {
        let (inner, client) = (dev.inner.clone(), dev.client.clone());
        let instance = mesh.g.ring.call_instance.clone();
        let join = by_mesh(&mesh, k, &called);
        let nonce = nonce.clone();
        tokio::spawn(async move { watch(&inner, &client, &instance, &nonce, FAST, join).await })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    dev.won(&mesh.g, &nonce).await;
    tokio::time::timeout(FAST.starter_in + SLACK, watching)
        .await
        .expect("the watch went on")
        .unwrap();
    assert!(!called.called(), "got in beside its own join");
    let s = dev.inner.lock().await;
    assert!(
        s.group_claiming.as_ref().is_some_and(|c| c.won.is_some()),
        "the won claim was taken"
    );
}

/// Everyone Carol knew in the call left while her answer waited: there is nothing to get
/// into — the answer ends (`group_nobody`) and the watch does not try.
#[tokio::test]
async fn an_answer_with_nobody_left_ends_and_is_not_taken_in() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, t, k) = carol_rung(&mesh).await;
    let nonce = mesh.nodes[k].dev.answered().await;
    mesh.leave(a, false).await;
    mesh.leave(t, false).await;
    let called = std::sync::Arc::new(Taken::default());
    let dev = &mesh.nodes[k].dev;
    tokio::time::timeout(
        super::group_nobody::GRACE + SLACK,
        watch(
            &dev.inner,
            &dev.client,
            &mesh.g.ring.call_instance,
            &nonce,
            FAST,
            by_mesh(&mesh, k, &called),
        ),
    )
    .await
    .expect("the watch went on");
    assert!(!called.called(), "tried to get into an empty call");
    assert!(!claiming(&mesh, k).await);
    assert!(mesh.seen(k).await.is_none());
}

/// Carol was rung by Alice alone — Bob's offer, sent as he joined, is slower — and answers;
/// Alice leaves, which takes the only offer Carol holds. The watch does not give the answer
/// up as one with nobody to get in with while an offer may be on its way: Bob's comes, and
/// Carol gets in with him.
#[tokio::test]
async fn an_answer_left_with_no_offer_waits_for_one_on_its_way() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let a = mesh.alice();
    let k = (0..3).find(|&j| j != a).unwrap();
    let t = (0..3).find(|&j| j != a && j != k).unwrap();
    let mut offers = mesh.unrung(k).await;
    let bobs = offers.remove(&t).unwrap();
    mesh.ring(k, &offers).await;
    let nonce = mesh.nodes[k].dev.answered().await;
    mesh.leave(a, false).await;
    mesh.offline(a).await;
    let called = std::sync::Arc::new(Taken::default());
    let dev = &mesh.nodes[k].dev;
    let watching = {
        let (inner, client) = (dev.inner.clone(), dev.client.clone());
        let instance = mesh.g.ring.call_instance.clone();
        let join = by_mesh(&mesh, k, &called);
        tokio::spawn(async move { watch(&inner, &client, &instance, &nonce, FAST, join).await })
    };
    // Past the watch's first look, before the ring-stop's grace.
    tokio::time::sleep(FAST.starter_left + Duration::from_millis(800)).await;
    assert!(
        claiming(&mesh, k).await,
        "given up with an offer maybe on its way"
    );
    let from = &mesh.nodes[t];
    dev.deliver(offer(
        &mesh.g.group_id,
        &mesh.g.ring,
        &from.name,
        &from.dev.key,
        &bobs,
    ))
    .await;
    tokio::time::timeout(super::group_nobody::GRACE + SLACK, watching)
        .await
        .expect("the watch went on")
        .unwrap();
    assert!(called.called(), "never got in");
    carol_hears_bob(&mesh, k, t).await;
}

/// The answer as the app makes it (`group_call_accept_inner`) is watched: with no winner it
/// is given up after the wait, and what the ring told Carol is kept for her to get in with.
/// (Here the way in is the unit-test stand-in, which refuses to start audio: so it ends
/// with the call still offered to join.)
#[tokio::test]
async fn the_answer_the_app_makes_is_watched() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, _, k) = carol_rung(&mesh).await;
    mesh.leave(a, false).await;
    mesh.offline(a).await;
    let dev = &mesh.nodes[k].dev;
    crate::call::group::group_call_accept_inner(&dev.inner)
        .await
        .expect("answered");
    let answered = tokio::time::Instant::now();
    let wait = super::group_fallback::WAIT_LEFT;
    tokio::time::sleep(wait - Duration::from_millis(500)).await;
    assert!(claiming(&mesh, k).await, "given up before the wait");
    let deadline = answered + wait + SLACK;
    while claiming(&mesh, k).await {
        assert!(tokio::time::Instant::now() < deadline, "never given up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The slot it held for the way in is given back.
    let deadline = tokio::time::Instant::now() + SLACK;
    while dev.inner.lock().await.call_setup {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the call slot is still held"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(mesh.seen(k).await.is_some(), "nothing kept to get in with");
}

/// Carol has a second device. Giving up her answer here, she tells it the call is answered
/// here: it stops ringing — or waiting on an answer of its own — so the account is not
/// in the call twice.
#[tokio::test]
async fn giving_up_an_answer_tells_our_other_devices() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, _, k) = carol_rung(&mesh).await;
    mesh.leave(a, false).await;
    mesh.offline(a).await;
    let carol = &mesh.nodes[k];
    let mut second = account(&carol.name);
    let second_key = second.ratchet_ref().identity_key();
    let second_id = client_core::callstate::random_call_id();
    {
        let mut s = carol.dev.inner.lock().await;
        s.multi_device = true;
        let device = |id: &str, key: &str| client_core::history::RosterDevice {
            device_id: id.into(),
            identity_key: key.into(),
            signing_key: String::new(),
        };
        s.history
            .pin_roster(
                &carol.name,
                1,
                1,
                &carol.dev.key,
                vec![device("0", &carol.dev.key), device(&second_id, &second_key)],
            )
            .unwrap();
        let bundle = second.ratchet().create_bundle();
        s.account
            .as_mut()
            .unwrap()
            .ratchet()
            .establish_outbound(&bundle)
            .unwrap();
    }
    let second = device_with(&mesh.g, second, &second_key);
    let nonce = carol.dev.answered().await;
    let called = std::sync::Arc::new(Taken::default());
    watch(
        &carol.dev.inner,
        &carol.dev.client,
        &mesh.g.ring.call_instance,
        &nonce,
        FAST,
        by_mesh(&mesh, k, &called),
    )
    .await;
    assert!(called.called());
    let mut told = false;
    for envelope in carol.dev.controls().await {
        if let Some(InboundEvent::SelfCallTerminalV2 {
            call_instance_id,
            reason,
            ..
        }) = second.open(&envelope).await
        {
            told |= call_instance_id == mesh.g.ring.call_instance
                && reason == client_core::callstate::CallTerminalReason::AnsweredElsewhere;
        }
    }
    assert!(told, "her other device was not told");
}
