// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The security headers of every answer and the Content-Security-Policy of the site.
use axum::http::{HeaderValue, header};
use axum::response::Response;

/// The Content-Security-Policy of the site.
///
/// The site has no script at all, and its pages take their styles from `/style.css` only: no `<script>`, no `style`
/// attribute and no `on…` attribute, which `router_tests.rs` checks on every page. Everything else comes from the site
/// itself, or from nowhere.
pub(crate) const CONTENT_SECURITY_POLICY: &str = concat!(
    // Whatever has no directive below, scripts and `fetch` included, comes from nowhere.
    "default-src 'none'; ",
    "style-src 'self'; ",
    // The favicon.
    "img-src 'self'; ",
    "font-src 'self'; ",
    // No page has a `<base>` or a form: none can be added to send a visitor elsewhere.
    "base-uri 'none'; ",
    "form-action 'none'; ",
    // No other site may show these pages in a frame (clickjacking).
    "frame-ancestors 'none'",
);

/// `Strict-Transport-Security`: a browser that reached the site over HTTPS keeps to HTTPS for a year. No
/// `includeSubDomains` and no `preload`: both commit the whole domain the Worker is attached to. Browsers ignore the
/// header over plain HTTP, so the local server sends it without effect.
const STRICT_TRANSPORT_SECURITY: &str = "max-age=31536000";

/// `Referrer-Policy`: a site that a visitor follows a link to learns the origin of the page, never its path.
const REFERRER_POLICY: &str = "strict-origin-when-cross-origin";

/// `Permissions-Policy`: the pages use none of these features, so nothing on them may ask the visitor for one.
const PERMISSIONS_POLICY: &str = "accelerometer=(), camera=(), geolocation=(), gyroscope=(), magnetometer=(), \
    microphone=(), payment=(), usb=()";

/// Gives the security headers to every answer of the router: pages, files, errors and unknown addresses alike. One rule
/// for all leaves no route to forget.
pub(crate) async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    // The browser keeps to the `Content-Type` of the answer and never guesses another one.
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static(REFERRER_POLICY),
    );
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static(STRICT_TRANSPORT_SECURITY),
    );
    headers.insert(
        header::HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(PERMISSIONS_POLICY),
    );
    // Same rule as `frame-ancestors 'none'`, for the browsers that do not read it.
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}
