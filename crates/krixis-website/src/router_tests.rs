// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The routes of the site, asked through the router without a socket.
use crate::assets::FONT_FILE;
use crate::router;
use crate::security::CONTENT_SECURITY_POLICY;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use tower::ServiceExt;

/// The answer of the router to `GET path`: its status, its headers and its body.
async fn get(path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let request = Request::get(path)
        .body(Body::empty())
        .expect("should build a request: the path is a valid URI");
    let response = router()
        .oneshot(request)
        .await
        .expect("should answer: the router never fails");
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("should read the body: it is in memory");
    (status, headers, body.to_vec())
}

/// The value of header `name`, or an empty string when it is missing.
fn value(headers: &HeaderMap, name: header::HeaderName) -> &str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

/// The body of a page, as text.
fn text(body: Vec<u8>) -> String {
    String::from_utf8(body).expect("should be UTF-8: a page is HTML text")
}

/// The path of the font, as the pages and the style sheet name it.
fn font_path() -> String {
    format!("/fonts/{FONT_FILE}")
}

#[tokio::test]
async fn home_page_is_html_with_the_short_cache() {
    let (status, headers, body) = get("/").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        value(&headers, header::CONTENT_TYPE),
        "text/html; charset=utf-8"
    );
    assert_eq!(
        value(&headers, header::CACHE_CONTROL),
        "public, max-age=300"
    );
    let page = text(body);
    assert!(page.starts_with("<!doctype html>"));
    assert!(page.contains("<title>Krixis: issues in, verified pull requests out</title>"));
    assert!(page.contains("Verified pull requests come out."));
}

#[tokio::test]
async fn unknown_address_gets_the_404_page_never_stored() {
    let (status, headers, body) = get("/nowhere").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        value(&headers, header::CONTENT_TYPE),
        "text/html; charset=utf-8"
    );
    assert_eq!(value(&headers, header::CACHE_CONTROL), "no-store");
    assert!(text(body).contains(">Page not found</h1>"));
}

#[tokio::test]
async fn pages_hold_no_script_and_no_inline_style() {
    // The Content-Security-Policy refuses scripts and inline styles: a page that holds one breaks in the browser.
    for path in ["/", "/nowhere"] {
        let page = text(get(path).await.2);
        for forbidden in ["<script", "<style", " style=", " onclick=", " onload="] {
            assert!(!page.contains(forbidden), "{path} holds {forbidden}");
        }
    }
}

#[tokio::test]
async fn every_answer_carries_the_security_headers() {
    for path in ["/", "/style.css", "/favicon.svg", &font_path(), "/nowhere"] {
        let (_, headers, _) = get(path).await;
        assert_eq!(
            value(&headers, header::CONTENT_SECURITY_POLICY),
            CONTENT_SECURITY_POLICY,
            "{path}"
        );
        assert_eq!(
            value(&headers, header::X_CONTENT_TYPE_OPTIONS),
            "nosniff",
            "{path}"
        );
        assert_eq!(value(&headers, header::X_FRAME_OPTIONS), "DENY", "{path}");
    }
}

#[tokio::test]
async fn the_font_is_served_for_a_year() {
    let (status, headers, body) = get(&font_path()).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(value(&headers, header::CONTENT_TYPE), "font/woff2");
    assert_eq!(
        value(&headers, header::CACHE_CONTROL),
        "public, max-age=31536000, immutable"
    );
    // The signature of a WOFF2 file.
    assert!(body.starts_with(b"wOF2"));
}

#[tokio::test]
async fn another_font_name_is_not_found() {
    let (status, headers, _) = get("/fonts/archivo-2.000-latin.woff2").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(value(&headers, header::CACHE_CONTROL), "no-store");
}

#[tokio::test]
async fn the_style_sheet_and_the_page_name_the_served_font() {
    let (status, headers, body) = get("/style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        value(&headers, header::CONTENT_TYPE),
        "text/css; charset=utf-8"
    );
    assert!(text(body).contains(&format!("url(\"{}\")", font_path())));

    let page = text(get("/").await.2);
    assert!(page.contains(&format!("href=\"{}\"", font_path())));
}

#[tokio::test]
async fn the_favicon_is_the_svg_mark() {
    let (status, headers, body) = get("/favicon.svg").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(value(&headers, header::CONTENT_TYPE), "image/svg+xml");
    assert!(text(body).starts_with("<svg"));
}

#[tokio::test]
async fn every_link_within_the_site_has_a_target() {
    for path in ["/", "/nowhere"] {
        let page = text(get(path).await.2);
        let home = text(get("/").await.2);
        for link in page.split("href=\"").skip(1) {
            let target = link.split('"').next().unwrap_or_default();
            if let Some(anchor) = target.strip_prefix("/#").or(target.strip_prefix('#')) {
                // A link to a section: the home page holds it, or the page itself for `#…`.
                let holder = if target.starts_with('#') {
                    &page
                } else {
                    &home
                };
                assert!(
                    holder.contains(&format!("id=\"{anchor}\"")),
                    "{path} links to {target}, which has no target"
                );
            } else if target.starts_with('/') {
                let (status, _, _) = get(target).await;
                assert_eq!(status, StatusCode::OK, "{path} links to {target}");
            }
        }
    }
}
