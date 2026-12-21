// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! The application with its settings from the environment, as deployed,
//! against a nucleus server, asked through its router: `cargo test`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

async fn app() -> axum::Router {
    let s = nucleus_example_axum::Settings::from_env().unwrap();
    nucleus_example_axum::application(&s).await.unwrap()
}

async fn ask(app: &axum::Router, req: Request<Body>) -> (StatusCode, Option<String>, Value) {
    let r = app.clone().oneshot(req).await.unwrap();
    let status = r.status();
    let location = r
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap().to_string());
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (status, location, serde_json::from_slice(&body).unwrap())
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

fn post(body: Value) -> Request<Body> {
    Request::post("/books")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn books_go_in_and_come_back() {
    let app = app().await;
    let author = format!("Author {:?}", std::time::SystemTime::now());
    let (status, location, added) = ask(
        &app,
        post(serde_json::json!({"title": "Égig érő fa", "author": author, "published": "1976-05-01"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let (_, _, one) = ask(&app, get(&location.unwrap())).await;
    assert_eq!(one["title"], "Égig érő fa");
    assert_eq!(one["published"], "1976-05-01");
    let q = format!("/books?author={}", author.replace(' ', "%20"));
    let (_, _, found) = ask(&app, get(&q)).await;
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    assert_eq!(ask(&app, get("/books/0")).await.0, StatusCode::NOT_FOUND);
    // A title missing: 400 with the SQLSTATE.
    let (status, _, bad) = ask(&app, post(serde_json::json!({"author": author}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["code"], "23502");
    // More requests at once than connections: each waits its turn.
    let all = (0..25).map(|_| {
        let (app, q) = (app.clone(), q.clone());
        async move { ask(&app, get(&q)).await }
    });
    for (status, _, _) in futures_join(all).await {
        assert_eq!(status, StatusCode::OK);
    }
}

async fn futures_join<F: std::future::Future + Send + 'static>(
    fs: impl Iterator<Item = F>,
) -> Vec<F::Output>
where
    F::Output: Send,
{
    let handles: Vec<_> = fs.map(tokio::spawn).collect();
    let mut out = Vec::new();
    for h in handles {
        out.push(h.await.unwrap());
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn about_shows_the_settings() {
    let app = app().await;
    let s = nucleus_example_axum::Settings::from_env().unwrap();
    let (_, _, about) = ask(&app, get("/about")).await;
    assert_eq!(about["writes"]["role"], "primary", "{about}");
    assert_eq!(about["writes"]["pool"], s.pool_size);
    let tls = std::env::var("NUCLEUS_TLS_CA").is_ok_and(|v| !v.is_empty());
    assert_eq!(about["tls"], tls);
}
