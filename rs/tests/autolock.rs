use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use ticket_tracker::db::{Db, NewWatch};
use ticket_tracker::server::{api, dispatcher, AppState};
use ticket_tracker::time_spec::TimeSpec;
use tower::ServiceExt;

async fn make_watch(db: &Db, auto_lock: bool) -> String {
    make_watch_with(db, auto_lock, "2026-11-12 19:00-22:00", false).await
}

async fn make_watch_with(db: &Db, auto_lock: bool, time_spec: &str, imax_only: bool) -> String {
    db.create_or_reuse_watch(&NewWatch {
        movie_id: 1545360,
        movie_name: Some("奥德赛".into()),
        cinemas: vec!["37534".into()],
        time_spec: TimeSpec::parse(time_spec).unwrap().to_json(),
        imax_only,
        created_by: None,
        visibility: "public".into(),
        scope: "cinema".into(),
        city_id: 0,
        city_name: String::new(),
        auto_lock,
        lock_num_seats: 2,
        lock_max_retries: 2,
        lock_seats: vec![],
    })
    .await
    .unwrap()
    .0
}

#[tokio::test]
async fn autolock_dispatches_once_and_callback_updates_state() {
    let db = Db::connect_memory().await.unwrap();
    let state = AppState::new(db.clone());
    let wid = make_watch(&db, true).await;

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap = captured.clone();
    async fn mock_lock(
        State(cap): State<Arc<Mutex<Vec<Value>>>>,
        Json(body): Json<Value>,
    ) -> StatusCode {
        cap.lock().unwrap().push(body);
        StatusCode::ACCEPTED
    }
    let app = Router::new()
        .route("/lock", post(mock_lock))
        .with_state(cap);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.set_setting("agent_url", &format!("http://{}", addr))
        .await
        .unwrap();

    let event = json!({
        "event_id": "evt_test_1",
        "watch_id": wid,
        "triggers": [{
            "cinema_id": "37534",
            "cinema_name": "测试影院",
            "date": "2026-11-12",
            "hour": 19,
            "added": []
        }]
    });
    dispatcher::maybe_dispatch_autolock(state.clone(), &event).await;
    dispatcher::maybe_dispatch_autolock(state.clone(), &event).await;
    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "inflight should prevent duplicate submit");
    assert_eq!(reqs[0]["confirm"], Value::Null); // confirm 是 agent 内部固定 true
    assert_eq!(reqs[0]["watch_id"], wid);
    assert_eq!(reqs[0]["cinema_id"], "37534");
    assert_eq!(reqs[0]["time_range"], "19:00-22:00");

    // 模拟 agent 回调失败结果
    let app = api::router(state.clone());
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/agent/lock-result")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "event_id": "evt_test_1:37534",
                        "watch_id": wid,
                        "movie_name": "奥德赛",
                        "cinema_id": "37534",
                        "cinema_name": "测试影院",
                        "show_date": "2026-11-12",
                        "result": "ShowGone",
                        "summary": "找不到场次",
                        "elapsed_sec": 1.2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let b: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(b["status"], "failed");
    assert_eq!(b["tries"], 1);

    // 同一 event 重放 -> duplicate，不重复消耗重试
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/agent/lock-result")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "event_id": "evt_test_1:37534",
                        "watch_id": wid,
                        "cinema_id": "37534",
                        "show_date": "2026-11-12",
                        "result": "ShowGone",
                        "summary": "找不到场次"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let b: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(b["duplicate"], true);
    let ls = db.lock_state(&wid, "37534").await.unwrap().unwrap();
    assert_eq!(ls.tries, 1);
}

#[tokio::test]
async fn autolock_skips_watch_without_switch() {
    let db = Db::connect_memory().await.unwrap();
    let state = AppState::new(db.clone());
    let wid = make_watch(&db, false).await;
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    // no agent needed: auto_lock=false returns before HTTP
    db.set_setting("agent_url", "http://127.0.0.1:1")
        .await
        .unwrap();
    dispatcher::maybe_dispatch_autolock(
        state,
        &json!({
            "event_id": "evt", "watch_id": wid,
            "triggers": [{"cinema_id": "37534", "date": "2026-11-12"}]
        }),
    )
    .await;
    assert!(captured.lock().unwrap().is_empty());
}

async fn capture_first_lock_request(time_spec: &str, imax_only: bool) -> Value {
    async fn mock_lock(
        State(cap): State<Arc<Mutex<Vec<Value>>>>,
        Json(body): Json<Value>,
    ) -> StatusCode {
        cap.lock().unwrap().push(body);
        StatusCode::ACCEPTED
    }
    let db = Db::connect_memory().await.unwrap();
    let state = AppState::new(db.clone());
    let wid = make_watch_with(&db, true, time_spec, imax_only).await;

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/lock", post(mock_lock))
        .with_state(captured.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.set_setting("agent_url", &format!("http://{}", addr))
        .await
        .unwrap();

    dispatcher::maybe_dispatch_autolock(
        state,
        &json!({
            "event_id": "evt_range",
            "watch_id": wid,
            "triggers": [{
                "cinema_id": "37534",
                "cinema_name": "测试影院",
                "date": "2026-11-12",
                "added": []
            }]
        }),
    )
    .await;

    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "expected one lock request");
    reqs[0].clone()
}

#[tokio::test]
async fn autolock_all_time_with_imax_sends_explicit_full_day_range() {
    // 「不限」+ 只看 IMAX：以前会发 time_range=null，Gofer 直接参数校验失败。
    let req = capture_first_lock_request("不限", true).await;
    assert_eq!(req["time_range"], "00:00-23:59");
    assert_eq!(req["imax_only"], true);
}

#[tokio::test]
async fn autolock_range_ending_at_24_never_sends_24_00() {
    // DailyHours 包含 23 点 -> (17, 24)，booker 只接受小时 <= 23。
    let req = capture_first_lock_request("17:00-24:00", false).await;
    assert_eq!(req["time_range"], "17:00-23:59");

    // 全天 Intervals（例如只给日期）同样收敛成显式全天范围。
    let req = capture_first_lock_request("2026-11-12", false).await;
    assert_eq!(req["time_range"], "00:00-23:59");
}

#[tokio::test]
async fn lock_result_does_not_fan_out_to_other_watch_channels() {
    // 通知渠道彼此独立：锁票结果由 Gofer 自己通知，主服务只更新 lock_state。
    let db = Db::connect_memory().await.unwrap();
    let state = AppState::new(db.clone());
    let wid = make_watch(&db, true).await;

    let hits: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
    let cap = hits.clone();
    async fn count_notify(State(cap): State<Arc<Mutex<usize>>>) -> StatusCode {
        *cap.lock().unwrap() += 1;
        StatusCode::ACCEPTED
    }
    let app = Router::new()
        .route("/notify", post(count_notify))
        .with_state(cap);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.bind_watch_channel(
        &wid,
        "xhs-local",
        &json!({"group": "test-group", "agent_url": format!("http://{}", addr)}),
    )
    .await
    .unwrap();

    let app = api::router(state.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/agent/lock-result")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "event_id": "evt_lock_result_1",
                        "watch_id": wid,
                        "movie_name": "奥德赛",
                        "cinema_id": "37534",
                        "cinema_name": "测试影院",
                        "show_date": "2026-11-12",
                        "result": "Ok",
                        "summary": "已选座",
                        "elapsed_sec": 1.2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        db.lock_state(&wid, "37534").await.unwrap().unwrap().status,
        "ok"
    );

    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        *hits.lock().unwrap(),
        0,
        "lock result must not be pushed to xhs/other channels"
    );
}

#[tokio::test]
async fn autolock_retries_once_then_reports_health_on_failure() {
    let db = Db::connect_memory().await.unwrap();
    let state = AppState::new(db.clone());
    let wid = make_watch(&db, true).await;

    let count: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
    let cap = count.clone();
    async fn fail_lock(State(cap): State<Arc<Mutex<usize>>>) -> StatusCode {
        *cap.lock().unwrap() += 1;
        StatusCode::INTERNAL_SERVER_ERROR
    }
    let app = Router::new()
        .route("/lock", post(fail_lock))
        .with_state(cap);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.set_setting("agent_url", &format!("http://{}", addr))
        .await
        .unwrap();

    let event = json!({
        "event_id": "evt_retry_1",
        "watch_id": wid,
        "triggers": [{
            "cinema_id": "37534",
            "cinema_name": "测试影院",
            "date": "2026-11-12",
            "hour": 19,
            "added": []
        }]
    });
    dispatcher::maybe_dispatch_autolock(state.clone(), &event).await;
    assert_eq!(*count.lock().unwrap(), 2, "lock should retry exactly once");
    let h = state.health_snapshot();
    assert!(!h.health_ok);
    assert!(h
        .last_error
        .as_deref()
        .unwrap_or_default()
        .contains("自动锁票"));
}
