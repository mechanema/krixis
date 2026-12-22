// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The files embedded in the binary and their routes: the style sheet, the favicon and the font.
use crate::{CACHE_DAY, CACHE_SITE, CACHE_YEAR};
use axum::extract::Path;
use axum::http::{StatusCode, header};

/// The style sheet of every page.
const STYLE: &str = include_str!("../static/style.css");

/// The favicon: the colored mark of `assets/logo/`, the one source of the logo.
const FAVICON: &str = include_str!("../../../assets/logo/favicon.svg");

/// The file name of the one font of the site, as `static/style.css` and `templates/base.html` name it. The version of
/// the font is part of the name: see `fonts/README.md`.
pub(crate) const FONT_FILE: &str = "archivo-2.001-latin.woff2";

/// Archivo, a variable font limited to the widths 100 to 125 and the weights 400 to 800, Latin characters only.
const FONT: &[u8] = include_bytes!("../fonts/archivo-2.001-latin.woff2");

/// An answer built from an embedded file, with its `Content-Type` and `Cache-Control` headers.
type Embedded<T> = ([(header::HeaderName, &'static str); 2], T);

/// `GET /style.css`.
pub(crate) async fn style() -> Embedded<&'static str> {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, CACHE_SITE),
        ],
        STYLE,
    )
}

/// `GET /favicon.svg`.
pub(crate) async fn favicon() -> Embedded<&'static str> {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, CACHE_DAY),
        ],
        FAVICON,
    )
}

/// `GET /fonts/{file}`: the font of the site, or 404 for any other file name.
pub(crate) async fn font(Path(file): Path<String>) -> Result<Embedded<&'static [u8]>, StatusCode> {
    if file != FONT_FILE {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, CACHE_YEAR),
        ],
        FONT,
    ))
}
