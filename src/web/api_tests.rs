//! Web API を router 経由で叩くテスト（Discord への通信は発生しない）

use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use poise::serenity_prelude::Http;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{
    AppState, WebConfig, WebGuild,
    discord::{ChannelInfo, DiscordInfo, MemberInfo},
    router,
};
use crate::db::{Database, WebSession};

const GUILD: &str = "123";

fn test_state() -> AppState {
    let db = Database::new(":memory:").unwrap();
    db.init().unwrap();
    AppState {
        db,
        http: Arc::new(Http::new("")),
        discord: DiscordInfo::Fixed {
            guilds: vec![123, 456],
            members: [
                (
                    1,
                    MemberInfo {
                        name: "アリス".into(),
                        avatar_url: Some("https://cdn.example/a.png".into()),
                    },
                ),
                (
                    2,
                    MemberInfo {
                        name: "ボブ".into(),
                        avatar_url: None,
                    },
                ),
            ]
            .into_iter()
            .collect(),
            channels: vec![
                ChannelInfo {
                    id: "10".into(),
                    name: "宿題".into(),
                },
                ChannelInfo {
                    id: "11".into(),
                    name: "雑談".into(),
                },
            ],
            roles: [(777, "課題通知".to_string())].into_iter().collect(),
        },
        config: Arc::new(WebConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://localhost".into(),
            client_id: "id".into(),
            client_secret: "secret".into(),
        }),
        client: reqwest::Client::new(),
    }
}

/// セッションを直接作って Cookie ヘッダーの値を返す
async fn login_as(state: &AppState, user_id: &str, can_manage: bool) -> String {
    let sid = format!("sid-{user_id}");
    let guilds = vec![
        WebGuild {
            id: GUILD.into(),
            name: "クラス".into(),
            icon: None,
            can_manage,
        },
        // ボットがいないサーバー（アクセスできない）
        WebGuild {
            id: "999".into(),
            name: "別".into(),
            icon: None,
            can_manage: true,
        },
    ];
    state
        .db
        .web_session_create(WebSession {
            id: sid.clone(),
            user_id: user_id.into(),
            username: format!("user{user_id}"),
            avatar: None,
            guilds_json: serde_json::to_string(&guilds).unwrap(),
            expires_at: chrono::Utc::now().timestamp() + 3600,
        })
        .await
        .unwrap();
    format!("sid={sid}")
}

async fn call(
    state: &AppState,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    // "Bearer ..." なら API トークン、それ以外はログインの Cookie
    if let Some(c) = cookie {
        req = if c.starts_with("Bearer ") {
            req.header(header::AUTHORIZATION, c)
        } else {
            req.header(header::COOKIE, c)
        };
    }
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn personal_homework_is_only_for_its_owner() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let bob = login_as(&state, "2", false).await;

    let (_, me) = call(&state, "GET", "/api/me", Some(&alice), None).await;
    assert_eq!(
        me["personal"],
        json!({ "id": "u1", "name": "自分だけ", "icon_url": null, "can_manage": true })
    );

    // アリスの自分だけの宿題と、クラスの宿題
    let (status, mine) = call(
        &state,
        "POST",
        "/api/guilds/u1/homework",
        Some(&alice),
        Some(json!({ "subject": "塾", "title": "英単語", "due": "明日" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(mine["personal"], true);
    assert_eq!(mine["can_delete"], true);
    let pid = mine["id"].as_i64().unwrap();
    let (_, shared) = call(
        &state,
        "POST",
        &format!("/api/guilds/{GUILD}/homework"),
        Some(&alice),
        Some(json!({ "subject": "数学", "title": "ワーク", "due": "明日" })),
    )
    .await;
    assert_eq!(shared["personal"], false);

    // ボブはアリスのスペースに入れない
    for (method, path, body) in [
        (
            "GET",
            "/api/guilds/u1/homework?scope=todo".to_string(),
            None,
        ),
        (
            "POST",
            "/api/guilds/u1/homework".to_string(),
            Some(json!({ "subject": "x", "title": "x", "due": "明日" })),
        ),
        ("GET", "/api/guilds/u1/subjects".to_string(), None),
    ] {
        let (status, _) = call(&state, method, &path, Some(&bob), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    // サーバーの一覧: ふつうはクラスの分だけ、with_personal=1 なら本人の分も
    let todo = |cookie: String, extra: &'static str| {
        let state = state.clone();
        async move {
            let (_, v) = call(
                &state,
                "GET",
                &format!("/api/guilds/{GUILD}/homework?scope=todo{extra}"),
                Some(&cookie),
                None,
            )
            .await;
            v.as_array()
                .unwrap()
                .iter()
                .map(|h| {
                    (
                        h["title"].as_str().unwrap().to_string(),
                        h["personal"].as_bool().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    let titles = |v: Vec<(String, bool)>| v.into_iter().map(|(t, _)| t).collect::<Vec<_>>();
    assert!(!titles(todo(alice.clone(), "").await).contains(&"英単語".to_string()));
    let merged = todo(alice.clone(), "&with_personal=1").await;
    assert!(merged.contains(&("英単語".to_string(), true)));
    assert!(merged.contains(&("ワーク".to_string(), false)));
    assert!(!titles(todo(bob.clone(), "&with_personal=1").await).contains(&"英単語".to_string()));

    // サーバーの URL のままでも本人は操作できる。ボブには見つからない
    let done_url = format!("/api/guilds/{GUILD}/homework/{pid}/done");
    let (status, _) = call(
        &state,
        "POST",
        &done_url,
        Some(&bob),
        Some(json!({ "done": true })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, hw) = call(
        &state,
        "POST",
        &done_url,
        Some(&alice),
        Some(json!({ "done": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hw["done_by_me"], true);
    let (_, users) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/homework/{pid}/done_by"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(users[0]["id"], "1");
    let (status, hw) = call(
        &state,
        "PATCH",
        &format!("/api/guilds/u1/homework/{pid}"),
        Some(&alice),
        Some(json!({ "title": "英単語 100個" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hw["title"], "英単語 100個");

    // 検索も with_personal=1 で本人の分だけ
    let search = |cookie: String| {
        let state = state.clone();
        async move {
            let (_, v) = call(
                &state,
                "GET",
                &format!(
                    "/api/guilds/{GUILD}/search?q=%E8%8B%B1%E5%8D%98%E8%AA%9E&with_personal=1"
                ),
                Some(&cookie),
                None,
            )
            .await;
            v["homework"].as_array().unwrap().len()
        }
    };
    assert_eq!(search(alice.clone()).await, 1);
    assert_eq!(search(bob.clone()).await, 0);

    // 自分だけのスペースでは、タスク・サーバーの設定は使えない（タスクの一覧は空）
    let (status, tasks) = call(
        &state,
        "GET",
        "/api/guilds/u1/tasks?scope=open",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tasks, json!([]));
    let (status, _) = call(
        &state,
        "POST",
        "/api/guilds/u1/tasks",
        Some(&alice),
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&state, "GET", "/api/guilds/u1/settings", Some(&alice), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // 達成率にクラス平均はない
    let (_, st) = call(
        &state,
        "GET",
        "/api/guilds/u1/stats?period=all",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(st["class"]["average"], Value::Null);
    assert_eq!(st["overall"]["done"], 1);

    // 削除できるのは本人だけ
    let del_url = format!("/api/guilds/{GUILD}/homework/{pid}");
    let (status, _) = call(&state, "DELETE", &del_url, Some(&bob), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&state, "DELETE", &del_url, Some(&alice), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn my_settings_can_be_viewed_and_changed() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;

    let (status, s) = call(&state, "GET", "/api/me/settings", Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s["remind_before"], 86400);
    assert_eq!(s["summary_time"], Value::Null);
    assert_eq!(s["quiet_days"], json!([]));

    let (status, s) = call(
        &state,
        "PATCH",
        "/api/me/settings",
        Some(&alice),
        Some(json!({ "remind_before": 0, "summary_time": "7:30", "quiet_days": [5, 6] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s["remind_before"], Value::Null);
    assert_eq!(s["summary_time"], "07:30");
    assert_eq!(s["quiet_days"], json!([5, 6]));

    for body in [
        json!({ "quiet_days": [7] }),
        json!({ "remind_before": 123 }),
        json!({ "summary_time": "夜" }),
    ] {
        let (status, _) = call(
            &state,
            "PATCH",
            "/api/me/settings",
            Some(&alice),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (_, s) = call(
        &state,
        "PATCH",
        "/api/me/settings",
        Some(&alice),
        Some(json!({ "summary_time": "off" })),
    )
    .await;
    assert_eq!(s["summary_time"], Value::Null);
    assert_eq!(s["quiet_days"], json!([5, 6]));

    // ほかの人の設定は変わらない
    let bob = login_as(&state, "2", false).await;
    let (_, s) = call(&state, "GET", "/api/me/settings", Some(&bob), None).await;
    assert_eq!(s["quiet_days"], json!([]));
}

#[tokio::test]
async fn api_tokens_work_like_a_login() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;

    // ブラウザでログインして発行する（平文は発行時だけ）
    let (status, created) = call(
        &state,
        "POST",
        "/api/tokens",
        Some(&alice),
        Some(json!({ "name": "ノート PC" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let token = created["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("hwb_") && token.len() > 60);
    let (_, list) = call(&state, "GET", "/api/tokens", Some(&alice), None).await;
    assert_eq!(list[0]["name"], "ノート PC");
    assert!(list[0].get("token").is_none());
    // DB にはハッシュだけ
    assert!(
        state
            .db
            .api_token_use(token.clone())
            .await
            .unwrap()
            .is_none()
    );

    // トークンで API を使える
    let bearer = format!("Bearer {token}");
    let (status, me) = call(&state, "GET", "/api/me", Some(&bearer), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["id"], "1");
    assert_eq!(me["guilds"][0]["id"], GUILD);
    let (status, hw) = call(
        &state,
        "POST",
        &format!("/api/guilds/{GUILD}/homework"),
        Some(&bearer),
        Some(json!({ "subject": "数学", "title": "CLI から", "due": "明日" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(hw["title"], "CLI から");

    // トークンからトークンは作れない
    let (status, _) = call(
        &state,
        "POST",
        "/api/tokens",
        Some(&bearer),
        Some(json!({ "name": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 間違ったトークンは 401（Cookie があっても）
    let (status, _) = call(&state, "GET", "/api/me", Some("Bearer hwb_wrong"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 削除したら使えない
    let id = created["id"].as_i64().unwrap();
    let (status, _) = call(
        &state,
        "DELETE",
        &format!("/api/tokens/{id}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&state, "GET", "/api/me", Some(&bearer), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn api_token_only_reaches_servers_the_user_is_still_in() {
    let state = test_state();
    // ユーザー 3 はサーバーのメンバーではない（発行時の一覧には入っていても使えない）
    let carol = login_as(&state, "3", false).await;
    let (_, created) = call(
        &state,
        "POST",
        "/api/tokens",
        Some(&carol),
        Some(json!({ "name": "x" })),
    )
    .await;
    let bearer = format!("Bearer {}", created["token"].as_str().unwrap());
    let (_, me) = call(&state, "GET", "/api/me", Some(&bearer), None).await;
    assert_eq!(me["guilds"], json!([]));
    let (status, _) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/homework"),
        Some(&bearer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn serves_the_page_and_requires_login_for_api() {
    let state = test_state();
    let req = Request::get("/").body(Body::empty()).unwrap();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let (status, body) = call(&state, "GET", "/api/me", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "ログインしてください");

    let (status, _) = call(&state, "GET", "/api/me", Some("sid=nope"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn index_has_ogp_with_absolute_urls() {
    let res = router(test_state())
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(r#"<meta property="og:image" content="http://localhost/og.png">"#));
    assert!(html.contains(r#"<meta property="og:url" content="http://localhost/">"#));
    assert!(html.contains(r#"<meta name="twitter:card" content="summary_large_image">"#));
    assert!(!html.contains("__BASE_URL__"));

    // ログインしていなくても画像は取れる（Discord などのクローラーはクッキーなしで来る）
    for path in ["/og.png", "/apple-touch-icon.png"] {
        let res = router(test_state())
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        assert_eq!(res.headers()[header::CONTENT_TYPE], "image/png");
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert!(bytes.starts_with(b"\x89PNG"), "{path}");
    }
}

#[test]
fn index_escapes_base_url() {
    let html = crate::web::index_html(r#"https://x.example/"><script>"#);
    assert!(html.contains("https://x.example/&quot;&gt;&lt;script&gt;/og.png"));
}

#[tokio::test]
async fn login_redirects_to_discord_with_state_cookie() {
    let state = test_state();
    let res = router(state)
        .oneshot(Request::get("/login").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(res.status().is_redirection());
    let location = res.headers()[header::LOCATION].to_str().unwrap();
    assert!(location.starts_with("https://discord.com/oauth2/authorize?"));
    assert!(location.contains("redirect_uri=http%3A%2F%2Flocalhost%2Fauth%2Fcallback"));
    let cookie = res.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.starts_with("oauth_state=") && cookie.contains("HttpOnly"));
}

#[tokio::test]
async fn callback_rejects_mismatched_state() {
    let state = test_state();
    let req = Request::get("/auth/callback?code=x&state=abc")
        .header(header::COOKIE, "oauth_state=other")
        .body(Body::empty())
        .unwrap();
    let res = router(state).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn me_lists_only_guilds_with_the_bot() {
    let state = test_state();
    let cookie = login_as(&state, "1", false).await;
    let (status, me) = call(&state, "GET", "/api/me", Some(&cookie), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["name"], "user1");
    let guilds = me["guilds"].as_array().unwrap();
    assert_eq!(guilds.len(), 1);
    assert_eq!(guilds[0]["id"], GUILD);

    let (status, _) = call(
        &state,
        "GET",
        "/api/guilds/999/homework",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // ボットはいるがログインしたユーザーが入っていないサーバー
    let (status, _) = call(
        &state,
        "GET",
        "/api/guilds/456/homework",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn homework_flow_add_done_edit_delete() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let bob = login_as(&state, "2", false).await;
    let base = format!("/api/guilds/{GUILD}/homework");

    // 期限の書式が不正
    let (status, err) = call(
        &state,
        "POST",
        &base,
        Some(&alice),
        Some(json!({ "subject": "数学", "title": "p.32", "due": "そのうち" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(err["error"].as_str().unwrap().contains("そのうち"));

    // 科目なし
    let (status, _) = call(
        &state,
        "POST",
        &base,
        Some(&alice),
        Some(json!({ "subject": " ", "title": "p.32", "due": "明日" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 登録（日時ピッカー形式）
    let (status, hw) = call(
        &state,
        "POST",
        &base,
        Some(&alice),
        Some(json!({ "subject": "数学", "title": "p.32", "due": "2999-01-05T08:30", "memo": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(hw["due"], "2999-01-05 08:30");
    assert_eq!(hw["memo"], Value::Null);
    assert_eq!(hw["can_delete"], true);
    let id = hw["id"].as_i64().unwrap();

    // 二重送信は登録されない
    let (status, again) = call(
        &state,
        "POST",
        &base,
        Some(&alice),
        Some(json!({ "subject": "数学", "title": "p.32", "due": "2999-01-05 08:30" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["id"], id);

    // テストも登録
    let (status, exam) = call(
        &state,
        "POST",
        &base,
        Some(&bob),
        Some(json!({ "kind": "exam", "subject": "英語", "title": "単語", "due": "2999-01-06" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(exam["kind"], "exam");
    let exam_id = exam["id"].as_i64().unwrap();

    // やること（未完了の宿題のみ）
    let (_, todo) = call(
        &state,
        "GET",
        &format!("{base}?scope=todo"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(todo.as_array().unwrap().len(), 1);

    // 完了にすると、自分のやることからだけ消える
    let (status, done) = call(
        &state,
        "POST",
        &format!("{base}/{id}/done"),
        Some(&alice),
        Some(json!({ "done": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(done["done_by_me"], true);
    assert_eq!(done["done_count"], 1);
    let (_, todo) = call(
        &state,
        "GET",
        &format!("{base}?scope=todo"),
        Some(&alice),
        None,
    )
    .await;
    assert!(todo.as_array().unwrap().is_empty());
    let (_, todo_b) = call(
        &state,
        "GET",
        &format!("{base}?scope=todo"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(todo_b.as_array().unwrap().len(), 1);
    assert_eq!(todo_b[0]["done_by_me"], false);

    // テストは完了にできない
    let (status, _) = call(
        &state,
        "POST",
        &format!("{base}/{exam_id}/done"),
        Some(&alice),
        Some(json!({ "done": true })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 種類での絞り込み・期間指定
    let (_, exams) = call(
        &state,
        "GET",
        &format!("{base}?scope=upcoming&kind=exam"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(exams.as_array().unwrap().len(), 1);
    let (_, range) = call(
        &state,
        "GET",
        &format!("{base}?scope=range&from=2999-01-06&until=2999-01-07"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(range.as_array().unwrap().len(), 1);
    assert_eq!(range[0]["id"], exam_id);

    // 編集（期限は日付だけなら既定の時刻）
    let (status, edited) = call(
        &state,
        "PATCH",
        &format!("{base}/{id}"),
        Some(&bob),
        Some(json!({ "title": "p.32〜35", "due": "2999-01-07" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(edited["title"], "p.32〜35");
    assert_eq!(edited["due"], "2999-01-07 08:30");
    assert_eq!(edited["subject"], "数学");
    assert_eq!(edited["can_delete"], false);

    // 他人の宿題は削除できない（管理権限があれば可）
    let (status, _) = call(&state, "DELETE", &format!("{base}/{id}"), Some(&bob), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let admin = login_as(&state, "3", true).await;
    let (status, _) = call(
        &state,
        "DELETE",
        &format!("{base}/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        &state,
        "DELETE",
        &format!("{base}/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, subjects) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/subjects"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(subjects, json!(["英語"]));
}

#[tokio::test]
async fn stats_reports_personal_rate() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let base = format!("/api/guilds/{GUILD}/homework");
    for (subject, due) in [
        ("数学", "2999-01-05"),
        ("数学", "2999-01-06"),
        ("英語", "2999-01-07"),
    ] {
        call(
            &state,
            "POST",
            &base,
            Some(&alice),
            Some(json!({ "subject": subject, "title": due, "due": due })),
        )
        .await;
    }
    call(
        &state,
        "POST",
        &base,
        Some(&alice),
        Some(json!({ "kind": "exam", "subject": "英語", "title": "t", "due": "2999-01-08" })),
    )
    .await;
    call(
        &state,
        "POST",
        &format!("{base}/1/done"),
        Some(&alice),
        Some(json!({ "done": true })),
    )
    .await;

    let (status, s) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/stats?period=all"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s["label"], "これまでの全期間");
    assert_eq!(s["overall"], json!({ "done": 1, "total": 3 }));
    assert_eq!(s["upcoming"], json!({ "done": 1, "total": 3 }));
    assert_eq!(
        s["by_subject"][0],
        json!({ "subject": "数学", "done": 1, "total": 2 })
    );

    // 他の人から見ると 0%
    let bob = login_as(&state, "2", false).await;
    let (_, s) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/stats?period=all"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s["overall"], json!({ "done": 0, "total": 3 }));

    let (status, _) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/stats?period=year"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&state, "GET", "/api/guilds/999/stats", Some(&alice), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn done_by_lists_member_names() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let bob = login_as(&state, "2", false).await;
    let base = format!("/api/guilds/{GUILD}/homework");
    let (_, hw) = call(
        &state,
        "POST",
        &base,
        Some(&alice),
        Some(json!({ "subject": "数学", "title": "p.1", "due": "2999-01-05" })),
    )
    .await;
    let id = hw["id"].as_i64().unwrap();
    call(
        &state,
        "POST",
        &format!("{base}/{id}/done"),
        Some(&alice),
        Some(json!({ "done": true })),
    )
    .await;
    call(
        &state,
        "POST",
        &format!("{base}/{id}/done"),
        Some(&bob),
        Some(json!({ "done": true })),
    )
    .await;
    // サーバーにいない人（名前が取れない）
    state
        .db
        .hw_set_done(id, GUILD.into(), "3".into(), true)
        .await
        .unwrap();

    let (status, users) = call(
        &state,
        "GET",
        &format!("{base}/{id}/done_by"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<_> = users
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names.len(), 3);
    assert!(names.contains(&"アリス".to_string()) && names.contains(&"ボブ".to_string()));
    assert!(names.contains(&"（サーバーにいないユーザー）".to_string()));

    let (status, _) = call(
        &state,
        "GET",
        &format!("{base}/999/done_by"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn settings_can_be_viewed_and_changed() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let url = format!("/api/guilds/{GUILD}/settings");

    let (status, s) = call(&state, "GET", &url, Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s["channel_id"], Value::Null);
    assert_eq!(s["channels"][0], json!({ "id": "10", "name": "宿題" }));
    assert_eq!(s["remind_before"], 86400);
    assert_eq!(s["summary_time"], "21:00");
    assert_eq!(s["default_time"], "08:30");
    assert_eq!(s["notify_role"], Value::Null);
    assert_eq!(s["my_dm_remind_before"], Value::Null);
    assert_eq!(s["hide_link_previews"], true);
    assert_eq!(s["mention_all"], false);

    let (status, s) = call(
        &state,
        "PATCH",
        &url,
        Some(&alice),
        Some(json!({
            "channel_id": "11", "remind_before": 0, "summary_time": "7:30", "default_time": "9時",
            "hide_link_previews": false, "mention_all": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s["channel_id"], "11");
    assert_eq!(s["remind_before"], Value::Null);
    assert_eq!(s["summary_time"], "07:30");
    assert_eq!(s["default_time"], "09:00");
    assert_eq!(s["hide_link_previews"], false);
    assert_eq!(s["mention_all"], true);

    // 未設定に戻す・まとめ投稿をオフ
    let (_, s) = call(
        &state,
        "PATCH",
        &url,
        Some(&alice),
        Some(json!({ "channel_id": "", "summary_time": "off" })),
    )
    .await;
    assert_eq!(s["channel_id"], Value::Null);
    assert_eq!(s["summary_time"], Value::Null);
    assert_eq!(s["default_time"], "09:00");

    // 不正な値
    for body in [
        json!({ "channel_id": "999" }),
        json!({ "remind_before": 123 }),
        json!({ "summary_time": "夜" }),
    ] {
        let (status, _) = call(&state, "PATCH", &url, Some(&alice), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // 通知ロールは名前付きで表示（変更は Discord から）
    state
        .db
        .hw_update_settings(
            GUILD.into(),
            crate::models::HwSettingsPatch {
                notify_role_id: Some(Some("777".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let (_, s) = call(&state, "GET", &url, Some(&alice), None).await;
    assert_eq!(s["notify_role"], json!({ "id": "777", "name": "課題通知" }));

    // 自分の DM 通知
    let notify = format!("/api/guilds/{GUILD}/me/notify");
    let (status, s) = call(
        &state,
        "PUT",
        &notify,
        Some(&alice),
        Some(json!({ "remind_before": 3600 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s["my_dm_remind_before"], 3600);
    let bob = login_as(&state, "2", false).await;
    let (_, s) = call(&state, "GET", &url, Some(&bob), None).await;
    assert_eq!(s["my_dm_remind_before"], Value::Null);
    let (_, s) = call(
        &state,
        "PUT",
        &notify,
        Some(&alice),
        Some(json!({ "remind_before": null })),
    )
    .await;
    assert_eq!(s["my_dm_remind_before"], Value::Null);
    let (status, _) = call(
        &state,
        "PUT",
        &notify,
        Some(&alice),
        Some(json!({ "remind_before": 5 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn repeats_can_be_added_and_removed() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let bob = login_as(&state, "2", false).await;
    let url = format!("/api/guilds/{GUILD}/repeats");

    let (status, r) = call(
        &state,
        "POST",
        &url,
        Some(&alice),
        Some(json!({
            "subject": "英語", "title": "単語テストの勉強", "weekday": 0, "time": "8:00"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(r["time"], "08:00");
    assert_eq!(r["weekday"], 0);
    assert!(r["last_due"].as_str().unwrap().ends_with(" 08:00"));
    let id = r["id"].as_i64().unwrap();

    // 今回の分がすぐに登録される
    let (_, hw) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/homework?scope=upcoming"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(hw.as_array().unwrap().len(), 1);
    assert_eq!(hw[0]["repeat"], true);

    // 時刻を省略するとサーバーの既定の時刻
    let (_, r2) = call(
        &state,
        "POST",
        &url,
        Some(&bob),
        Some(json!({ "subject": "数学", "title": "プリント", "weekday": 4 })),
    )
    .await;
    assert_eq!(r2["time"], "08:30");

    let (status, _) = call(
        &state,
        "POST",
        &url,
        Some(&alice),
        Some(json!({ "subject": "x", "title": "y", "weekday": 7 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, list) = call(&state, "GET", &url, Some(&alice), None).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["can_delete"], true);
    assert_eq!(list[1]["can_delete"], false);

    // 他人の設定は止められない（管理権限があれば可）
    let (status, _) = call(&state, "DELETE", &format!("{url}/{id}"), Some(&bob), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&state, "DELETE", &format!("{url}/{id}"), Some(&alice), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = call(&state, "GET", &url, Some(&alice), None).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    // 登録済みの宿題は残る
    let (_, hw) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/homework?scope=upcoming"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(hw.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn search_finds_homework_and_tasks() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let hw = format!("/api/guilds/{GUILD}/homework");
    call(
        &state,
        "POST",
        &hw,
        Some(&alice),
        Some(json!({ "subject": "数学", "title": "プリント", "due": "2999-01-05" })),
    )
    .await;
    call(&state, "POST", &hw, Some(&alice), Some(json!({ "subject": "英語", "title": "単語", "due": "2999-01-06", "memo": "数学の後でやる" }))).await;
    call(
        &state,
        "POST",
        &hw,
        Some(&alice),
        Some(
            json!({ "kind": "exam", "subject": "数学", "title": "小テスト", "due": "2000-01-01" }),
        ),
    )
    .await;
    call(
        &state,
        "POST",
        &format!("/api/guilds/{GUILD}/tasks"),
        Some(&alice),
        Some(json!({ "title": "数学の先生に提出" })),
    )
    .await;

    let search = |q: &str| format!("/api/guilds/{GUILD}/search?q={q}");
    let (status, r) = call(
        &state,
        "GET",
        &search("%E6%95%B0%E5%AD%A6"),
        Some(&alice),
        None,
    )
    .await; // 数学
    assert_eq!(status, StatusCode::OK);
    // 科目・メモ・過去のテストも含む（期限の新しい順）
    let titles: Vec<_> = r["homework"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["単語", "プリント", "小テスト"]);
    assert_eq!(r["tasks"][0]["title"], "数学の先生に提出");

    let (_, r) = call(&state, "GET", &search("%20%20"), Some(&alice), None).await;
    assert_eq!(r, json!({ "homework": [], "tasks": [] }));
    let (_, r) = call(&state, "GET", &search("zzz"), Some(&alice), None).await;
    assert_eq!(r, json!({ "homework": [], "tasks": [] }));
    let (status, _) = call(
        &state,
        "GET",
        "/api/guilds/999/search?q=a",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn class_rate_uses_participants() {
    let state = test_state();
    let alice = login_as(&state, "1", false).await;
    let bob = login_as(&state, "2", false).await;
    let hw = format!("/api/guilds/{GUILD}/homework");
    let (_, a) = call(
        &state,
        "POST",
        &hw,
        Some(&alice),
        Some(json!({ "subject": "数学", "title": "a", "due": "2999-01-05" })),
    )
    .await;
    let (_, b) = call(
        &state,
        "POST",
        &hw,
        Some(&alice),
        Some(json!({ "subject": "英語", "title": "b", "due": "2999-01-06" })),
    )
    .await;
    let (a, b) = (a["id"].as_i64().unwrap(), b["id"].as_i64().unwrap());

    // まだ誰も完了を記録していない
    let (_, list) = call(
        &state,
        "GET",
        &format!("{hw}?scope=upcoming"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(list[0]["class_size"], 0);

    call(
        &state,
        "POST",
        &format!("{hw}/{a}/done"),
        Some(&alice),
        Some(json!({ "done": true })),
    )
    .await;
    call(
        &state,
        "POST",
        &format!("{hw}/{b}/done"),
        Some(&alice),
        Some(json!({ "done": true })),
    )
    .await;
    let (_, done) = call(
        &state,
        "POST",
        &format!("{hw}/{a}/done"),
        Some(&bob),
        Some(json!({ "done": true })),
    )
    .await;
    assert_eq!(done["class_size"], 2);
    assert_eq!(done["done_count"], 2);

    let (_, list) = call(
        &state,
        "GET",
        &format!("{hw}?scope=upcoming"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(list[1]["done_count"], 1);
    assert_eq!(list[1]["class_size"], 2);

    // アリス 2/2・ボブ 1/2 → 75%
    let (_, s) = call(
        &state,
        "GET",
        &format!("/api/guilds/{GUILD}/stats?period=all"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s["class"], json!({ "average": 75, "participants": 2 }));
    assert_eq!(s["overall"], json!({ "done": 1, "total": 2 }));
}

#[tokio::test]
async fn task_flow_add_status_edit_delete() {
    let state = test_state();
    let cookie = login_as(&state, "1", false).await;
    let base = format!("/api/guilds/{GUILD}/tasks");

    let (status, task) = call(
        &state,
        "POST",
        &base,
        Some(&cookie),
        Some(json!({ "title": "申請書", "priority": "High", "due": "2999-02-01 17:00" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(task["status"], "Pending");
    assert_eq!(task["priority"], "High");
    let id = task["id"].as_i64().unwrap();

    // 期限なしのタスク
    let (status, no_due) = call(
        &state,
        "POST",
        &base,
        Some(&cookie),
        Some(json!({ "title": "掃除" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(no_due["due"], Value::Null);

    let (status, _) = call(
        &state,
        "POST",
        &base,
        Some(&cookie),
        Some(json!({ "title": "x", "priority": "Huge" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, done) = call(
        &state,
        "PATCH",
        &format!("{base}/{id}"),
        Some(&cookie),
        Some(json!({ "status": "Done" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(done["status"], "Done");

    let (_, open) = call(
        &state,
        "GET",
        &format!("{base}?scope=open"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(open.as_array().unwrap().len(), 1);
    let (_, all) = call(
        &state,
        "GET",
        &format!("{base}?scope=all"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    let (_, range) = call(
        &state,
        "GET",
        &format!("{base}?scope=range&from=2999-02-01&until=2999-02-02"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(range.as_array().unwrap().len(), 1);

    let (status, edited) = call(
        &state,
        "PATCH",
        &format!("{base}/{id}"),
        Some(&cookie),
        Some(json!({ "title": "申請書を出す", "priority": "Low", "status": "InProgress" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(edited["title"], "申請書を出す");
    assert_eq!(edited["priority"], "Low");
    assert_eq!(edited["status"], "InProgress");

    let (status, _) = call(
        &state,
        "DELETE",
        &format!("{base}/{id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        &state,
        "PATCH",
        &format!("{base}/{id}"),
        Some(&cookie),
        Some(json!({ "status": "Done" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn logout_deletes_session() {
    let state = test_state();
    let cookie = login_as(&state, "1", false).await;
    let req = Request::post("/logout")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let (status, _) = call(&state, "GET", "/api/me", Some(&cookie), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// 画面確認用のデモサーバー（`cargo test serve_demo -- --ignored` で起動、Cookie `sid=sid-1`）
#[tokio::test]
#[ignore]
async fn serve_demo() {
    let state = test_state();
    let cookie = login_as(&state, "1", true).await;
    login_as(&state, "2", false).await;
    let hw = format!("/api/guilds/{GUILD}/homework");
    let tasks = format!("/api/guilds/{GUILD}/tasks");
    let local = crate::time::local_now();
    let day = |n: i64, t: &str| {
        format!(
            "{} {t}",
            (local + chrono::Duration::days(n)).format("%Y-%m-%d")
        )
    };
    for (kind, subject, title, due, memo) in [
        (
            "homework",
            "数学",
            "問題集 p.32〜35",
            day(0, "23:59"),
            Some("解答は自分で丸つけ"),
        ),
        (
            "homework",
            "英語",
            "単語 Unit 5 を覚える",
            day(1, "08:30"),
            None,
        ),
        (
            "homework",
            "国語",
            "読書感想文",
            day(5, "08:30"),
            Some("原稿用紙3枚。提出はこちら: https://forms.example.com/hw?id=3。"),
        ),
        ("homework", "理科", "実験レポート", day(-1, "17:00"), None),
        (
            "exam",
            "数学",
            "小テスト 二次関数",
            day(3, "10:40"),
            Some("範囲: p.20〜40"),
        ),
    ] {
        call(&state, "POST", &hw, Some(&cookie),
            Some(json!({ "kind": kind, "subject": subject, "title": title, "due": due, "memo": memo }))).await;
    }
    // ユーザー 1 の自分だけの宿題・テスト
    for (kind, subject, title, due) in [
        ("homework", "塾", "英単語 100個", day(1, "20:00")),
        ("exam", "塾", "模試", day(6, "09:00")),
    ] {
        call(
            &state,
            "POST",
            "/api/guilds/u1/homework",
            Some(&cookie),
            Some(json!({ "kind": kind, "subject": subject, "title": title, "due": due })),
        )
        .await;
    }
    let bob = "sid=sid-2";
    call(
        &state,
        "POST",
        &format!("{hw}/2/done"),
        Some(bob),
        Some(json!({ "done": true })),
    )
    .await;
    call(
        &state,
        "POST",
        &format!("{hw}/1/done"),
        Some(bob),
        Some(json!({ "done": true })),
    )
    .await;
    call(
        &state,
        "POST",
        &tasks,
        Some(&cookie),
        Some(json!({ "title": "文化祭の申請書", "priority": "High", "due": day(2, "17:00") })),
    )
    .await;
    call(
        &state,
        "POST",
        &tasks,
        Some(&cookie),
        Some(json!({ "title": "部室の掃除", "priority": "Low" })),
    )
    .await;

    call(&state, "POST", &format!("/api/guilds/{GUILD}/repeats"), Some(&cookie),
        Some(json!({ "subject": "英語", "title": "単語テストの勉強", "weekday": 0, "time": "08:00" }))).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:18080")
        .await
        .unwrap();
    println!("demo: http://127.0.0.1:18080 （Cookie {cookie}）");
    axum::serve(listener, router(state)).await.unwrap();
}
