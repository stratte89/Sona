//! The durable outbox's drain: self-sync copies once their jitter is over, forwards,
//! reactions and the like — posted patiently, in the mailboxes' lines.

use crate::*;

/// Post every due outbox envelope, dropping the accepted ones from the outbox. The
/// outbox holds self-sync copies (awaiting their privacy jitter) and failed forwards;
/// entries survive an app close/kill and drain here at the next opportunity — this is
/// what keeps linked devices' history convergent. Best-effort per envelope: a failed
/// post stays queued for the next pass.
///
/// Posted patiently, in the mailboxes' lines (`Client::line_up_patient`): an envelope that
/// overtakes too much of its session's later traffic can no longer be opened by its
/// device, and a drain that gave up at a refusal while the patient posts to the same device
/// waited theirs out was overtaken by everything sent meanwhile (a linked device's copy
/// undecryptable after a few minutes of refusals). One pass at a time takes what
/// is due — each mailbox's queue in order, a copy whose jitter ended early waiting for the
/// older ones (`History::outbox_due_in_order`) — and asks for its places; the next pass is
/// free to line up what falls due meanwhile for other mailboxes while this one's posts wait
/// their turn.
pub(crate) async fn drain_outbox(inner: &Arc<Mutex<Session>>, client: &Arc<Client>) {
    drain_call_outbox(inner, client).await;
    static DRAINING: Mutex<()> = Mutex::const_new(());
    let one = DRAINING.lock().await;
    let due: Vec<_> = {
        let s = inner.lock().await;
        // A client replaced meanwhile (another relay, a proxy turned on) posts nothing more.
        if !is_current(&s, client) {
            return;
        }
        s.history.outbox_due_in_order(now_secs())
    };
    let flight = InFlight::take(due);
    if flight.0.is_empty() {
        return;
    }
    let batch = client.line_up_patient(&flight.0).await;
    drop(one);
    let results = batch.outcome().await;
    if let Some(e) = results.iter().find_map(|r| r.as_ref().err()) {
        let missed = results.iter().filter(|r| r.is_err()).count();
        crate::diag!(
            "[outbox] {missed} of {} not posted this pass (they stay queued, in order): {e}",
            results.len()
        );
    }
    let posted: Vec<_> = flight
        .0
        .iter()
        .zip(&results)
        .filter(|(_, r)| r.is_ok())
        .map(|(env, _)| env)
        .collect();
    if posted.is_empty() {
        return;
    }
    let more = {
        let mut s = inner.lock().await;
        if !is_current(&s, client) {
            return; // another session's outbox now: what it holds is its own
        }
        for env in posted {
            s.history.outbox_ack(env);
        }
        let _ = s.persist();
        !s.history.outbox_due_in_order(now_secs()).is_empty()
    };
    // What waited behind these (their mailboxes were this pass's) need not wait for the
    // next periodic pass — once this pass has let go of them.
    drop(flight);
    if more {
        spawn_outbox_drain(inner.clone(), client.clone(), 0);
    }
}

/// Outbox envelopes a drain pass is posting: the next pass leaves them to it. Released when
/// the pass ends, however it ends.
struct InFlight(Vec<client_core::Envelope>);

fn in_flight() -> &'static std::sync::Mutex<std::collections::HashSet<(String, String)>> {
    static IN_FLIGHT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    > = std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

impl InFlight {
    fn key(env: &client_core::Envelope) -> (String, String) {
        (env.to.as_str().to_string(), env.msg_id.clone())
    }

    /// Those of `due` to mailboxes no other pass is posting to, now marked as this one's:
    /// a mailbox's queue is one pass's at a time, so an envelope that did not get in is
    /// posted again before anything queued after it.
    fn take(due: Vec<client_core::Envelope>) -> Self {
        let mut flying = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        let busy: std::collections::HashSet<String> =
            flying.iter().map(|(to, _)| to.clone()).collect();
        Self(
            due.into_iter()
                .filter(|e| !busy.contains(e.to.as_str()))
                .filter(|e| flying.insert(Self::key(e)))
                .collect(),
        )
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut flying = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        for env in &self.0 {
            flying.remove(&Self::key(env));
        }
    }
}

/// Spawn a one-shot outbox drain after `delay_secs` (the self-sync jitter). The durable
/// copy is already in the outbox — if this task never runs (app killed), the periodic
/// drain or the next unlock posts it instead.
pub(crate) fn spawn_outbox_drain(inner: Arc<Mutex<Session>>, client: Arc<Client>, delay_secs: u64) {
    eng().spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
        drain_outbox(&inner, &client).await;
    });
}
