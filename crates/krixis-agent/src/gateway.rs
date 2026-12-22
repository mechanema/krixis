// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The Messages API request through Cloudflare AI Gateway, as data.
//!
//! `krixis-runs` sends it: this crate does no I/O. Model calls go through AI Gateway, to the
//! Anthropic Messages API, with the Anthropic key stored in the gateway (issue #33):
//!
//! - the Worker authenticates to the gateway with the gateway token, in the
//!   [`AUTHORIZATION_HEADER`] header, as `Bearer <gateway token>`. It sends no `x-api-key`: the
//!   gateway adds the stored key, under its `default` alias, only when the request has no provider
//!   key header;
//! - `cf-aig-no-wholesale: true` makes the request fail, with error 2044, when the gateway finds
//!   no stored key, instead of falling back to Unified Billing. The gateway setting "Require
//!   provider credentials" does the same for every request;
//! - `cf-aig-collect-log-payload: false` keeps the request and response bodies out of the gateway
//!   logs, and keeps their metadata (issue #17).
//!
//! The Cloudflare examples send `anthropic-version: 2023-06-01`. Krixis sends the latest version,
//! [`ANTHROPIC_VERSION`]. No Cloudflare page checked on 2026-12-02 says that the gateway forwards
//! a newer value unchanged: check it when `krixis-runs` sends the first request.
//!
//! References, checked on 2026-12-02:
//! <https://developers.cloudflare.com/ai-gateway/usage/providers/anthropic/>,
//! <https://developers.cloudflare.com/ai-gateway/configuration/authentication/>,
//! <https://developers.cloudflare.com/ai-gateway/configuration/bring-your-own-keys/>,
//! <https://developers.cloudflare.com/ai-gateway/features/unified-billing/>,
//! <https://developers.cloudflare.com/ai-gateway/observability/logging/>.

use serde::{Deserialize, Serialize};

use crate::messages::{ANTHROPIC_VERSION, MESSAGES_PATH};

/// The base URL of the provider endpoints of AI Gateway.
pub const BASE_URL: &str = "https://gateway.ai.cloudflare.com/v1";

/// The header that authenticates a request to the gateway. Its value, `Bearer <gateway token>`, is
/// a secret: the Worker adds it.
pub const AUTHORIZATION_HEADER: &str = "cf-aig-authorization";

/// The headers of a Messages API request through the gateway, except [`AUTHORIZATION_HEADER`].
pub const HEADERS: [(&str, &str); 4] = [
    ("content-type", "application/json"),
    ("anthropic-version", ANTHROPIC_VERSION),
    ("cf-aig-no-wholesale", "true"),
    ("cf-aig-collect-log-payload", "false"),
];

/// One AI Gateway of a Cloudflare account.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AiGateway {
    /// The Cloudflare account id.
    pub account_id: String,
    /// The id of the gateway in the account.
    pub gateway_id: String,
}

impl AiGateway {
    /// The URL of the Messages API through the gateway:
    /// `https://gateway.ai.cloudflare.com/v1/{account_id}/{gateway_id}/anthropic/v1/messages`.
    #[must_use]
    pub fn messages_url(&self) -> String {
        format!(
            "{BASE_URL}/{}/{}/anthropic{MESSAGES_PATH}",
            self.account_id, self.gateway_id
        )
    }
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::{AUTHORIZATION_HEADER, AiGateway, HEADERS};

    #[test]
    fn the_url_reaches_the_anthropic_messages_endpoint_of_the_gateway() {
        let gateway = AiGateway {
            account_id: "0123abcd".to_owned(),
            gateway_id: "krixis".to_owned(),
        };

        assert_eq!(
            gateway.messages_url(),
            "https://gateway.ai.cloudflare.com/v1/0123abcd/krixis/anthropic/v1/messages"
        );
    }

    #[test]
    fn the_headers_hold_no_credential() {
        for (name, _) in HEADERS {
            assert!(
                name != AUTHORIZATION_HEADER && name != "x-api-key" && name != "authorization",
                "{name} should not carry a credential"
            );
        }
    }
}
