//! The demo toggle (`demo/routes.ts`).
//!
//! Both routes are public: the "Try demo mode" button on the sign-in landing has no bearer
//! token to send, so the toggle cannot require auth. A browser-driven CSRF (a hostile site
//! making a signed-in user's browser flip demo mode on) is countered by checking `Origin` /
//! `Referer` against the configured `CORS_ORIGIN`. Clients that send neither header (curl,
//! scripts) are let through, on the understanding that the deployment relies on network-level
//! access control to gate raw HTTP reachability.

use super::controller::DemoController;
use crate::error::{ApiError, ApiResult};
use crate::http::express::RouteDef;
use crate::http::Req;
use crate::jsval::JsVal;
use crate::schemas;
use crate::zod::{self, ZFail};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoRoute {
    Get,
    Post,
}

pub const ROUTES: &[RouteDef<DemoRoute>] = &[
    RouteDef {
        method: "get",
        pattern: "/demo",
        handler: DemoRoute::Get,
    },
    RouteDef {
        method: "post",
        pattern: "/demo",
        handler: DemoRoute::Post,
    },
];

const FORBIDDEN_ORIGIN_MESSAGE: &str = "Origin/Referer does not match the allow-listed SPA origin.";

/// `req.header('referer')`: Express answers to both spellings and prefers `Referrer`.
fn referer(req: &Req) -> Option<String> {
    match req.header("referrer") {
        Some(value) if !value.is_empty() => Some(value),
        _ => req.header("referer"),
    }
}

/// `Ok(())` when the request may flip the toggle. A request is "from a browser" when it carries
/// an `Origin` or `Referer`; then one of them has to match the allow-listed origin exactly (the
/// `Referer` may also continue below it with a `/`).
fn check_origin(req: &Req, allowed_origin: &str) -> ApiResult<()> {
    let origin = req.header("origin");
    let referer = referer(req);
    if origin.is_none() && referer.is_none() {
        return Ok(());
    }
    let origin_ok = origin.as_deref() == Some(allowed_origin);
    let referer_ok = referer.as_deref().is_some_and(|value| {
        value == allowed_origin || value.starts_with(&format!("{allowed_origin}/"))
    });
    if origin_ok || referer_ok {
        Ok(())
    } else {
        Err(ApiError::body(
            403,
            json!({"error": "FORBIDDEN_ORIGIN", "message": FORBIDDEN_ORIGIN_MESSAGE}),
        ))
    }
}

/// Runs a matched demo route. `body` is the parsed request body (`{}` when there was none).
pub fn handle(
    route: DemoRoute,
    req: &Req,
    body: &JsVal,
    controller: &DemoController,
    allowed_origin: &str,
) -> ApiResult<Value> {
    match route {
        DemoRoute::Get => Ok(json!({"enabled": controller.is_active()})),
        DemoRoute::Post => {
            check_origin(req, allowed_origin)?;
            let enabled =
                zod::parse(body, schemas::demo_body).map_err(|failure| match failure {
                    ZFail::Issues(issues) => ApiError::bad_request_issues(issues),
                    ZFail::Thrown(message) => ApiError::Internal(message),
                })?;
            let next = controller.set_active(enabled).map_err(ApiError::Internal)?;
            Ok(json!({"enabled": next}))
        }
    }
}
