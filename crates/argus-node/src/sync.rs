use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};

use argus_link::Link;
use argus_model::{Alert, BACKUP_HOST, BackupSchedule, Message, SERVICES_HOST, SyncPayload};
use axum::Json;
use axum::extract::ws::{self, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::watch;

use crate::config::{Connection, Peer, Shared};
use crate::db::Marks;
use crate::notify::HTTP;
use crate::util::{DAY, now_ms, sha256_hex};
use crate::{App, db, log};

const SAMPLE_LIMIT: usize = 50_000;
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(15);
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
const OFFSET_MS: i64 = 5_000;
const SETTLE: Duration = Duration::from_millis(500);

fn until_tick(now: i64) -> Duration {
    let step = INTERVAL.as_millis() as i64;
    Duration::from_millis((step - (now - OFFSET_MS).rem_euclid(step)) as u64)
}

pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(str::trim)
}

pub fn same_secret(provided: &str, expected: &str) -> bool {
    sha256_hex(provided.as_bytes()) == sha256_hex(expected.as_bytes())
}

fn build(app: &App, now: i64, cursor: i64, with_samples: bool) -> SyncPayload {
    let config = app.config();
    let me = config.name();
    let hosts: Vec<_> = app.snapshots().into_iter().filter(|s| with_samples && s.report.host.site == me).collect();
    let ids: Vec<String> = hosts.iter().map(|s| s.report.host.id.clone()).collect();
    let db = app.db();
    let samples = if with_samples { db::samples_since(&db, &ids, cursor, SAMPLE_LIMIT) } else { Vec::new() };
    SyncPayload {
        alerts: db::alerts(&db),
        events: db::events(&db, 200),
        messages: db::messages(&db).into_iter().filter(|m| m.time > now - DAY).map(|m| Message { delivered: None, ..m }).collect(),
        sent: db::marks(&db, Marks::Sent, now - DAY),
        receipts: db::marks(&db, Marks::Receipts, now - DAY),
        cursor: samples.last().map_or(cursor, |s| s.time),
        samples,
        hosts,
        backups: db::backups(&db),
        config: serde_json::to_value(&config.shared).ok(),
        history_cleared: db::history_cleared(&db),
        login: config.initiates_sync().then(|| crate::session::export(&db)),
        links: app.links(),
    }
}

fn adopt(app: &App, incoming: Option<serde_json::Value>, initiator: bool) {
    let Some(value) = incoming else { return };
    let mut shared = match serde_json::from_value::<Shared>(value) {
        Ok(shared) => shared,
        Err(error) => {
            log(&format!("ignoring the shared settings of the peer, they do not parse: {error}"));
            return;
        }
    };
    let taken = app.edit_config(false, |current| {
        if initiator {
            shared.checks = current.shared.checks.clone();
            shared.services = current.shared.services.clone();
        }
        let newer = shared.revision > current.shared.revision || (!initiator && shared.revision == current.shared.revision);
        let mut next = current.clone();
        if newer {
            next.shared = shared;
        }
        Ok(next)
    });
    match taken {
        Ok(true) => log(&format!("took over the shared settings of the {} node", app.config().peer_name().unwrap_or("peer"))),
        Ok(false) => {}
        Err(error) => log(&format!("ignoring the shared settings of the peer: {error}")),
    }
}

fn newer<T>(local: Option<&T>, incoming: &T, stamp: impl Fn(&T) -> i64) -> bool {
    local.is_none_or(|l| stamp(incoming) > stamp(l))
}

pub fn merge(app: &App, mut payload: SyncPayload, initiator: bool) {
    for snapshot in &mut payload.hosts {
        snapshot.report.host.site = app.site(&snapshot.report.host.site);
    }
    for alert in &mut payload.alerts {
        db::rename_alert(alert, |name| app.role(name));
    }
    adopt(app, payload.config.clone(), initiator);
    let config = app.config();
    let known = |host: &str| host == SERVICES_HOST || host == BACKUP_HOST || config.shared.agents.contains_key(host);
    payload.alerts.retain(|alert| alert.rule == "node" || known(&alert.host));
    payload.hosts.retain(|snapshot| known(&snapshot.report.host.id));
    drop(config);
    app.peer_state().links = payload.links.clone();
    {
        let mut db = app.db();
        let alerts: HashMap<String, Alert> = db::alerts(&db).into_iter().map(|a| (a.key.clone(), a)).collect();
        for alert in &payload.alerts {
            let local = alerts.get(&alert.key).filter(|local| local.fired_at == alert.fired_at && local.severity == alert.severity);
            if newer(alerts.get(&alert.key), alert, |a| a.updated) {
                let acked = alert.acked.or(local.and_then(|local| local.acked));
                let _ = db::save_alert(&db, &Alert { acked, ..alert.clone() });
            } else if let Some(local) = local.filter(|local| local.acked.is_none() && alert.acked.is_some()) {
                let _ = db::save_alert(&db, &Alert { acked: alert.acked, ..local.clone() });
            }
        }
        for message in &payload.messages {
            let _ = db::save_message(&db, message);
        }
        for (id, at) in &payload.sent {
            let _ = db::mark_sent(&db, id, *at);
        }
        for (id, at) in &payload.receipts {
            let _ = db::mark_delivered(&db, id, *at);
        }
        let _ = db::clear_history(&db, payload.history_cleared);
        if !initiator
            && let Some(login) = &payload.login
            && crate::session::adopt(&db, login).unwrap_or(false)
        {
            log("took over the dashboard login of the internal node");
        }
        for event in &payload.events {
            let _ = db::save_event(&db, event);
        }
        let backups: HashMap<String, BackupSchedule> = db::backups(&db).into_iter().map(|b| (b.name.clone(), b)).collect();
        for backup in &payload.backups {
            if newer(backups.get(&backup.name), backup, |b| b.updated) {
                let _ = db::save_backup(&db, backup);
            }
        }
        for snapshot in &payload.hosts {
            let _ = db::save_host(&db, snapshot);
        }
        if let Err(error) = db::insert_samples(&mut db, &payload.samples) {
            log(&format!("storing synced samples failed: {error}"));
        }
        if let Some(oldest) = payload.samples.iter().map(|s| s.time).min() {
            let _ = db::reopen_rollups(&db, oldest);
        }
    }
    for snapshot in payload.hosts {
        app.put_snapshot(snapshot);
    }
}

fn answers_sync(app: &App) -> bool {
    app.config().peer.as_ref().is_some_and(|peer| peer.url.is_none())
}

pub async fn serve(State(app): State<Arc<App>>, request: Request) -> Response {
    if !answers_sync(&app) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !bearer(request.headers()).is_some_and(|token| trusted(&app, token)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(body) = axum::body::to_bytes(request.into_body(), MAX_PAYLOAD).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(payload) = serde_json::from_slice::<SyncPayload>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    Json(answer(&app, payload)).into_response()
}

fn answer(app: &App, payload: SyncPayload) -> SyncPayload {
    let now = now_ms();
    let cursor = payload.cursor;
    merge(app, payload, false);
    app.peer_state().last_sync = Some(now);
    build(app, now, cursor, true)
}

fn trusted(app: &App, token: &str) -> bool {
    app.config().peer.as_ref().is_some_and(|peer| peer.url.is_none() && same_secret(token, &peer.token))
}

pub async fn serve_stream(State(app): State<Arc<App>>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    if !answers_sync(&app) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(token) = bearer(&headers).map(str::to_string).filter(|token| trusted(&app, token)) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    upgrade.max_message_size(MAX_PAYLOAD).on_upgrade(move |socket| stream(app, token, socket))
}

async fn stream(app: Arc<App>, token: String, mut socket: WebSocket) {
    let mut changes = app.changes.subscribe();
    app.peer_state().streams += 1;
    loop {
        tokio::select! {
            message = socket.recv() => {
                let Some(Ok(message)) = message else { break };
                let ws::Message::Binary(body) = message else { continue };
                if !trusted(&app, &token) {
                    break;
                }
                let Ok(payload) = serde_json::from_slice::<SyncPayload>(&body) else { break };
                changes.borrow_and_update();
                let worker = app.clone();
                let Ok(Ok(reply)) = tokio::task::spawn_blocking(move || serde_json::to_vec(&answer(&worker, payload))).await else { break };
                if socket.send(ws::Message::Binary(reply.into())).await.is_err() {
                    break;
                }
            }
            changed = changes.changed() => {
                if changed.is_err() {
                    break;
                }
                tokio::time::sleep(SETTLE).await;
                changes.borrow_and_update();
                if socket.send(ws::Message::Text("changed".into())).await.is_err() {
                    break;
                }
            }
        }
    }
    let mut state = app.peer_state();
    state.streams = state.streams.saturating_sub(1);
}

fn exchange(url: &str, token: &str, payload: &SyncPayload) -> Result<SyncPayload, String> {
    HTTP.post(&format!("{}/api/v1/sync", url.trim_end_matches('/')))
        .header("Authorization", &format!("Bearer {token}"))
        .send_json(payload)
        .map_err(|e| e.to_string())?
        .body_mut()
        .with_config()
        .limit(64 * 1024 * 1024)
        .read_json::<SyncPayload>()
        .map_err(|e| e.to_string())
}

fn stream_exchange(link: &mut Link, url: &str, peer: &Peer, payload: &SyncPayload) -> Result<SyncPayload, String> {
    let lost = link.connected() || link.failures() == 0;
    let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    match link.request(&format!("{}/api/v1/sync", url.trim_end_matches('/')), &peer.token, body, STREAM_TIMEOUT) {
        Ok(reply) => {
            if !lost {
                log("persistent connection to the external node is back");
            }
            serde_json::from_slice(&reply).map_err(|e| e.to_string())
        }
        Err(error) => {
            if lost {
                log(&format!("persistent connection to the external node failed ({error}), retrying and syncing by request meanwhile"));
            }
            exchange(url, &peer.token, payload)
        }
    }
}

fn settle(link: &mut Link, changes: &mut watch::Receiver<u64>, wake: &Receiver<()>) {
    let heartbeat = Instant::now() + until_tick(now_ms());
    while Instant::now() < heartbeat {
        if wake.try_iter().count() > 0 {
            return;
        }
        if changes.has_changed().unwrap_or(false) {
            thread::sleep(SETTLE);
            return;
        }
        match link.wait(Duration::from_millis(250)) {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                log(&format!("persistent connection to the external node lost ({error}), retrying and syncing by request meanwhile"));
                return;
            }
        }
    }
}

pub fn run(app: &App, wake: &Receiver<()>) {
    let mut failing = false;
    let mut link = Link::default();
    let mut changes = app.changes.subscribe();
    loop {
        app.peer_state().streams = u32::from(link.connected());
        let Some((peer, url)) = app.config().peer.clone().and_then(|p| p.url.clone().map(|url| (p, url))) else {
            link.close();
            let _ = wake.recv_timeout(INTERVAL);
            continue;
        };
        let persistent = app.config().shared.connection == Connection::Persistent;
        changes.borrow_and_update();
        let now = now_ms();
        let cursor = app.peer_state().cursor;
        let mut payload = build(app, now, cursor, false);
        payload.cursor = cursor;
        let result = if persistent {
            stream_exchange(&mut link, &url, &peer, &payload)
        } else {
            link.close();
            exchange(&url, &peer.token, &payload)
        };
        match result {
            Ok(response) => {
                if failing {
                    log("sync with the external node restored");
                    failing = false;
                }
                let full = response.samples.len() >= SAMPLE_LIMIT / 2;
                let next = response.cursor.max(cursor);
                merge(app, response, true);
                {
                    let mut state = app.peer_state();
                    state.last_sync = Some(now);
                    state.cursor = next;
                }
                let _ = db::set_meta(&app.db(), "peer_cursor", next);
                if full {
                    continue;
                }
            }
            Err(error) => {
                if !failing {
                    log(&format!("sync with the external node failed: {error}"));
                    failing = true;
                }
            }
        }
        app.peer_state().streams = u32::from(link.connected());
        if persistent && link.connected() {
            settle(&mut link, &mut changes, wake);
        } else {
            let _ = wake.recv_timeout(until_tick(now_ms()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Peer};
    use argus_model::{AlertState, HostInfo, HostSnapshot, Report, Sample, Severity};

    #[test]
    fn syncs_start_five_seconds_after_the_agents() {
        assert_eq!(until_tick(0), Duration::from_secs(5));
        assert_eq!(until_tick(5_000), Duration::from_secs(15));
        assert_eq!(until_tick(31_000), Duration::from_secs(4));
    }

    fn app(internal: bool) -> App {
        let mut config = Config::default();
        let url = internal.then(|| "https://external.example.com".to_string());
        config.peer = Some(Peer { legacy_name: None, url, token: "secret-secret-secret".into() });
        config.shared.agents.insert("v".into(), "token".into());
        App::new(config, db::open(":memory:").expect("db"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn persistent_links_carry_reports_syncs_and_change_notes() {
        use std::io::Write;
        let mut config = Config::parse(r#"{"name":"vps","peer":{"name":"home","token":"secret-secret-secret"}}"#).expect("old config");
        config.shared.agents.insert("h".into(), sha256_hex(b"agent-token-0123456789"));
        config.shared.connection = Connection::Persistent;
        let names = config.take_legacy_names();
        let app = Arc::new(App::new(config, db::open(":memory:").expect("db")));
        app.rename(&names);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(axum::serve(listener, crate::router(app.clone())).into_future());
        tokio::task::spawn_blocking(move || {
            let report = Report { host: HostInfo { id: "h".into(), site: "vps".into(), ..Default::default() }, ..Default::default() };
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&serde_json::to_vec(&report).expect("json")).expect("gzip");
            let body = encoder.finish().expect("gzip");
            let ingest = format!("{base}/api/v1/ingest");
            let mut agent = Link::default();
            let reply = agent.request(&ingest, "agent-token-0123456789", body.clone(), Duration::from_secs(5)).expect("reply");
            assert!(serde_json::from_slice::<argus_model::IngestReply>(&reply).expect("reply").persistent);
            assert!(app.snapshots().iter().any(|s| s.report.host.id == "h"));
            let mut peer = Link::default();
            let payload = serde_json::to_vec(&SyncPayload::default()).expect("json");
            let reply = peer.request(&format!("{base}/api/v1/sync"), "secret-secret-secret", payload, Duration::from_secs(5)).expect("sync");
            assert!(serde_json::from_slice::<SyncPayload>(&reply).expect("payload").hosts.iter().any(|s| s.report.host.id == "h"));
            assert_eq!(app.peer_state().streams, 1);
            assert!(app.connected("h"));
            assert_eq!(serde_json::from_slice::<SyncPayload>(&reply).expect("payload").links, ["h"]);
            agent.request(&ingest, "agent-token-0123456789", body, Duration::from_secs(5)).expect("second report");
            assert_eq!(peer.wait(Duration::from_secs(5)), Ok(true));
            assert!(Link::default().request(&ingest, "wrong-token-0123456789", Vec::new(), Duration::from_secs(5)).is_err());
            let unknown = Report { host: HostInfo { id: "h".into(), site: "elsewhere".into(), ..Default::default() }, ..Default::default() };
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&serde_json::to_vec(&unknown).expect("json")).expect("gzip");
            let refused = agent.request(&ingest, "agent-token-0123456789", encoder.finish().expect("gzip"), Duration::from_secs(5));
            assert!(refused.expect_err("unknown site").starts_with("status 422"));
        })
        .await
        .expect("client");
    }

    #[test]
    fn acknowledgements_survive_newer_updates_from_the_owner() {
        let home = app(true);
        let vps = app(false);
        let firing = Alert { key: "k".into(), host: "v".into(), state: AlertState::Firing, fired_at: Some(5), ..Default::default() };
        db::save_alert(&home.db(), &Alert { acked: Some(9), updated: 9, ..firing.clone() }).expect("acked");
        db::save_alert(&vps.db(), &Alert { detail: "newer".into(), updated: 20, ..firing.clone() }).expect("owner");
        merge(&home, build(&vps, 30, 0, true), true);
        let merged = db::alerts(&home.db()).pop().expect("alert");
        assert_eq!((merged.detail.as_str(), merged.acked), ("newer", Some(9)));
        merge(&vps, build(&home, 30, 0, false), false);
        assert_eq!(db::alerts(&vps.db()).pop().expect("alert").acked, Some(9));
        db::save_alert(&vps.db(), &Alert { severity: Severity::Critical, updated: 40, ..firing.clone() }).expect("escalated");
        merge(&home, build(&vps, 45, 0, true), true);
        merge(&vps, build(&home, 45, 0, false), false);
        assert_eq!((db::alerts(&home.db()).pop().expect("alert").acked, db::alerts(&vps.db()).pop().expect("alert").acked), (None, None));
        db::save_alert(&home.db(), &Alert { acked: Some(9), updated: 9, ..firing.clone() }).expect("acked again");
        db::save_alert(&vps.db(), &Alert { fired_at: Some(50), updated: 60, ..firing }).expect("new incident");
        merge(&home, build(&vps, 70, 0, true), true);
        assert_eq!(db::alerts(&home.db()).pop().expect("alert").acked, None);
    }

    #[test]
    fn alerts_and_hosts_of_removed_agents_stay_gone() {
        let home = app(true);
        let vps = app(false);
        db::save_alert(&vps.db(), &Alert { key: "gone|unreachable|".into(), host: "gone".into(), state: AlertState::Firing, ..Default::default() })
            .expect("save");
        db::save_alert(&vps.db(), &Alert { key: "internal|node|".into(), host: "internal".into(), rule: "node".into(), ..Default::default() }).expect("save");
        vps.put_snapshot(HostSnapshot {
            report: Report { host: HostInfo { id: "gone".into(), site: "external".into(), ..Default::default() }, ..Default::default() },
            last_seen: 5,
        });
        merge(&home, build(&vps, 30, 0, true), true);
        assert_eq!(db::alerts(&home.db()).into_iter().map(|a| a.key).collect::<Vec<_>>(), ["internal|node|"]);
        assert!(home.snapshots().is_empty());
    }

    #[test]
    fn newer_alerts_win_and_peer_samples_arrive() {
        let home = app(true);
        let vps = app(false);
        db::save_alert(&home.db(), &Alert { key: "k".into(), host: "v".into(), state: AlertState::Firing, updated: 10, ..Default::default() }).expect("save");
        db::save_alert(
            &vps.db(),
            &Alert { key: "k".into(), host: "v".into(), state: AlertState::Resolved, updated: 20, notified_resolve: true, ..Default::default() },
        )
        .expect("save");
        let snapshot = HostSnapshot {
            report: Report { host: HostInfo { id: "v".into(), site: "external".into(), ..Default::default() }, ..Default::default() },
            last_seen: 5,
        };
        vps.put_snapshot(snapshot);
        db::insert_samples(&mut vps.db(), &[Sample { host: "v".into(), key: "cpu||total".into(), time: 5, value: 1.0 }]).expect("samples");
        let response = build(&vps, 30, 0, true);
        assert_eq!(response.cursor, 5);
        merge(&home, response, true);
        let alert = db::alerts(&home.db()).pop().expect("alert");
        assert_eq!(alert.state, AlertState::Resolved);
        assert!(home.snapshots().iter().any(|s| s.report.host.id == "v"));
        assert_eq!(db::samples_since(&home.db(), &["v".into()], 0, 10).len(), 1);
        merge(&vps, build(&home, 30, 0, false), false);
        assert_eq!(db::alerts(&vps.db()).pop().expect("alert").updated, 20);
    }

    #[test]
    fn early_receipts_reach_the_sending_node() {
        let home = app(true);
        let vps = app(false);
        db::mark_delivered(&vps.db(), "m1", 2_000).expect("receipt");
        db::save_message(&home.db(), &Message { id: "m1".into(), time: 1_000, ..Default::default() }).expect("message");
        merge(&vps, build(&home, 1_500, 0, false), false);
        assert_eq!(db::messages(&vps.db())[0].delivered, Some(2_000));
        merge(&home, build(&vps, 1_500, 0, true), true);
        assert_eq!(db::messages(&home.db())[0].delivered, Some(2_000));
    }

    fn shared(app: &App, rules: usize, revision: i64) {
        let mut config = (*app.config()).clone();
        config.shared.rules.truncate(rules);
        config.shared.revision = revision;
        app.apply_config(config, false).expect("valid");
    }

    #[test]
    fn newest_shared_settings_win_and_the_initiator_wins_ties() {
        let home = app(true);
        let vps = app(false);
        shared(&home, 3, 0);
        merge(&vps, build(&home, 0, 0, false), false);
        assert_eq!(vps.config().shared.rules.len(), 3);
        shared(&vps, 2, 50);
        merge(&home, build(&vps, 0, 0, false), true);
        assert_eq!(home.config().shared.rules.len(), 2);
        assert_eq!(home.config().shared.revision, 50);
        shared(&home, 1, 50);
        merge(&home, build(&vps, 0, 0, false), true);
        assert_eq!(home.config().shared.rules.len(), 1);
        merge(&vps, build(&home, 0, 0, false), false);
        assert_eq!(vps.config().shared.rules.len(), 1);
    }

    #[test]
    fn the_login_only_travels_from_the_internal_node() {
        let config = Config {
            peer: Some(Peer { legacy_name: None, url: Some("https://vps.example.com".into()), token: "secret-secret-secret".into() }),
            ..Default::default()
        };
        let home = App::new(config, db::open(":memory:").expect("db"));
        let vps = app(false);
        db::create_secret(&home.db(), "dashboard_password", "hash").expect("store");
        assert!(build(&vps, 0, 0, true).login.is_none());
        merge(&vps, build(&home, 0, 0, false), false);
        assert_eq!(db::secret(&vps.db(), "dashboard_password").as_deref(), Some("hash"));
        db::set_secret(&vps.db(), "dashboard_password", "other").expect("store");
        merge(&home, build(&vps, 0, 0, true), true);
        assert_eq!(db::secret(&home.db(), "dashboard_password").as_deref(), Some("hash"));
    }

    #[test]
    fn secrets_compare_by_hash() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
    }
}
