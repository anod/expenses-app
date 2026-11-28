//! `esop/routes.ts`: the ESOP calculator plus the Yahoo quote and workbook write-through routes.
//!
//! Every route except `/esop/status` validates first (a `ZodError` is `400 VALIDATION`). Demo mode
//! then answers from the in-memory demo data; otherwise the missing reader (`501`) and the missing
//! `X-MS-Graph-Token` header (`401`) are checked, and the routes that write to the workbook end
//! with the `EXPENSES_GRAPH_WRITES=false` refusal before any Yahoo or Graph request is made.

use serde_json::{json, Value};

use super::demo::calculate_demo_esop;
use super::market::{MarketClient, MarketQuote};
use super::reader::{EsopReader, MarketValues, WorkbookSettings};
use super::EsopOverrides;
use crate::clock::{iso_millis, Clock};
use crate::demo::controller::DemoController;
use crate::error::{ApiError, ApiResult};
use crate::graph::client::writes_disabled;
use crate::http::express::RouteDef;
use crate::http::{qs, Req};
use crate::jsval::JsVal;
use crate::schemas::{self, MarketQuery};
use crate::zod::{self, js_trim, Res, ZFail, Zctx};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EsopRoute {
    Market,
    MarketUpdate,
    MarketValuesUpdate,
    SettingsUpdate,
    Esop,
    Status,
}

/// Registration order of `buildEsopRoutes`.
pub const ROUTES: &[RouteDef<EsopRoute>] = &[
    RouteDef {
        method: "get",
        pattern: "/esop/market",
        handler: EsopRoute::Market,
    },
    RouteDef {
        method: "post",
        pattern: "/esop/market/update",
        handler: EsopRoute::MarketUpdate,
    },
    RouteDef {
        method: "post",
        pattern: "/esop/market-values/update",
        handler: EsopRoute::MarketValuesUpdate,
    },
    RouteDef {
        method: "post",
        pattern: "/esop/settings/update",
        handler: EsopRoute::SettingsUpdate,
    },
    RouteDef {
        method: "get",
        pattern: "/esop",
        handler: EsopRoute::Esop,
    },
    RouteDef {
        method: "get",
        pattern: "/esop/status",
        handler: EsopRoute::Status,
    },
];

/// What the ESOP routes need from the server.
pub struct EsopDeps<'a> {
    pub demo: &'a DemoController,
    /// Only present in graph mode with `ESOP_WORKBOOK_URL` set (Node builds the reader then).
    pub reader: Option<&'a EsopReader>,
    pub market: &'a MarketClient,
    pub clock: &'a Clock,
}

pub async fn handle(
    route: EsopRoute,
    req: &Req,
    body: &JsVal,
    deps: &EsopDeps<'_>,
) -> ApiResult<Value> {
    match route {
        EsopRoute::Market => market(req, deps).await,
        EsopRoute::MarketUpdate => market_update(req, body, deps).await,
        EsopRoute::MarketValuesUpdate => market_values_update(req, body, deps).await,
        EsopRoute::SettingsUpdate => settings_update(req, body, deps).await,
        EsopRoute::Esop => esop(req, deps).await,
        EsopRoute::Status => status(req, deps).await,
    }
}

/// `GET /esop/market`: live quotes, nothing is written anywhere.
async fn market(req: &Req, deps: &EsopDeps<'_>) -> ApiResult<Value> {
    let query = validated(&qs::parse(&req.query), schemas::market_query)?;
    let (stock, fx) = quotes(deps, &query).await?;
    Ok(json!({
        "stock": stock.to_value(),
        "fx": fx.to_value(),
        "currentPriceUsd": stock.price,
        "usdNisRate": fx.price,
        "fetchedAt": now(deps),
    }))
}

/// `POST /esop/market/update`: fetch both quotes and apply them (to the demo data, or to the
/// workbook with the quotes' own timestamps).
async fn market_update(req: &Req, body: &JsVal, deps: &EsopDeps<'_>) -> ApiResult<Value> {
    let query = validated(body, schemas::market_query)?;
    if deps.demo.is_active() {
        let (stock, fx) = quotes(deps, &query).await?;
        let overrides = EsopOverrides {
            usd_nis_rate: Some(fx.price),
            current_price_usd: Some(stock.price),
            ..EsopOverrides::default()
        };
        let mut esop =
            calculate_demo_esop(&overrides, (deps.clock)()).map_err(ApiError::Internal)?;
        if let Some(assumptions) = esop.get_mut("assumptions").and_then(Value::as_object_mut) {
            assumptions.insert("usdNisRateUpdatedAt".to_string(), json!(fx.fetched_at));
            assumptions.insert(
                "currentPriceUsdUpdatedAt".to_string(),
                json!(stock.fetched_at),
            );
        }
        return Ok(market_update_body(&stock, &fx, esop, deps));
    }
    let reader = reader_of(deps)?;
    let token = graph_token(req)?;
    writes_allowed(reader)?;
    let (stock, fx) = quotes(deps, &query).await?;
    let esop = reader
        .update_market_values(
            &token,
            &MarketValues {
                usd_nis_rate: fx.price,
                current_price_usd: stock.price,
                usd_nis_rate_updated_at: Some(fx.fetched_at.clone()),
                current_price_usd_updated_at: Some(stock.fetched_at.clone()),
            },
        )
        .await?;
    Ok(market_update_body(&stock, &fx, esop, deps))
}

fn market_update_body(
    stock: &MarketQuote,
    fx: &MarketQuote,
    esop: Value,
    deps: &EsopDeps<'_>,
) -> Value {
    let assumptions = &esop["assumptions"];
    let applied = json!({
        "usdNisRate": assumptions["usdNisRate"].clone(),
        "currentPriceUsd": assumptions["currentPriceUsd"].clone(),
    });
    json!({
        "stock": stock.to_value(),
        "fx": fx.to_value(),
        "applied": applied,
        "esop": esop,
        "fetchedAt": now(deps),
    })
}

/// `POST /esop/market-values/update`: write the rate and price the caller typed in.
async fn market_values_update(req: &Req, body: &JsVal, deps: &EsopDeps<'_>) -> ApiResult<Value> {
    let values = validated(body, schemas::market_values_body)?;
    let applied = json!({
        "usdNisRate": values.usd_nis_rate,
        "currentPriceUsd": values.current_price_usd,
    });
    if deps.demo.is_active() {
        let overrides = EsopOverrides {
            usd_nis_rate: Some(values.usd_nis_rate),
            current_price_usd: Some(values.current_price_usd),
            ..EsopOverrides::default()
        };
        let esop = calculate_demo_esop(&overrides, (deps.clock)()).map_err(ApiError::Internal)?;
        return Ok(json!({"esop": esop, "applied": applied}));
    }
    let reader = reader_of(deps)?;
    let token = graph_token(req)?;
    writes_allowed(reader)?;
    let esop = reader
        .update_market_values(
            &token,
            &MarketValues {
                usd_nis_rate: values.usd_nis_rate,
                current_price_usd: values.current_price_usd,
                usd_nis_rate_updated_at: None,
                current_price_usd_updated_at: None,
            },
        )
        .await?;
    Ok(json!({"esop": esop, "applied": applied}))
}

/// `POST /esop/settings/update`: write the lock-down period and income tax rate.
async fn settings_update(req: &Req, body: &JsVal, deps: &EsopDeps<'_>) -> ApiResult<Value> {
    let settings = validated(body, schemas::workbook_settings_body)?;
    let applied = json!({
        "lockDownDays": settings.lock_down_days,
        "incomeTaxRate": settings.income_tax_rate,
    });
    if deps.demo.is_active() {
        let overrides = EsopOverrides {
            lock_down_days: Some(settings.lock_down_days),
            income_tax_rate: Some(settings.income_tax_rate),
            ..EsopOverrides::default()
        };
        let esop = calculate_demo_esop(&overrides, (deps.clock)()).map_err(ApiError::Internal)?;
        return Ok(json!({"esop": esop, "applied": applied}));
    }
    let reader = reader_of(deps)?;
    let token = graph_token(req)?;
    writes_allowed(reader)?;
    let esop = reader
        .update_workbook_settings(
            &token,
            &WorkbookSettings {
                lock_down_days: settings.lock_down_days,
                income_tax_rate: settings.income_tax_rate,
            },
        )
        .await?;
    Ok(json!({"esop": esop, "applied": applied}))
}

/// `GET /esop`: the calculation, with optional overrides from the query string.
async fn esop(req: &Req, deps: &EsopDeps<'_>) -> ApiResult<Value> {
    let overrides = validated(&qs::parse(&req.query), schemas::esop_query)?;
    if deps.demo.is_active() {
        return calculate_demo_esop(&overrides, (deps.clock)()).map_err(ApiError::Internal);
    }
    let reader = reader_of(deps)?;
    let token = graph_token(req)?;
    reader.read(&token, &overrides).await
}

/// `GET /esop/status`: which workbook the numbers come from. No validation, so every failure is
/// an `errorHandler` one.
async fn status(req: &Req, deps: &EsopDeps<'_>) -> ApiResult<Value> {
    if deps.demo.is_active() {
        return Ok(json!({
            "source": "demo",
            "workbook": {
                "name": "Demo ESOP workbook",
                "worksheet": "ESOP",
                "lastModifiedDateTime": null,
            },
            "fetchedAt": now(deps),
        }));
    }
    let reader = reader_of(deps)?;
    let token = graph_token(req)?;
    let workbook = reader.read_meta(&token).await?;
    Ok(json!({"source": "graph", "workbook": workbook, "fetchedAt": now(deps)}))
}

/// Both quotes at once; the stock is requested first.
async fn quotes(deps: &EsopDeps<'_>, query: &MarketQuery) -> ApiResult<(MarketQuote, MarketQuote)> {
    deps.market
        .fetch_pair(&query.stock_symbol, &query.fx_symbol)
        .await
}

/// `new Date().toISOString()`, read at the moment the response is built.
fn now(deps: &EsopDeps<'_>) -> String {
    iso_millis((deps.clock)())
}

/// Zod failures: a `ZodError` is the route's `400 VALIDATION`; anything thrown while parsing is
/// an unexpected error.
fn validated<T>(
    value: &JsVal,
    schema: impl FnOnce(&mut Zctx, Option<&JsVal>) -> Res<T>,
) -> ApiResult<T> {
    zod::parse(value, schema).map_err(|failure| match failure {
        ZFail::Issues(issues) => ApiError::validation(issues),
        ZFail::Thrown(message) => ApiError::Internal(message),
    })
}

fn reader_of<'a>(deps: &EsopDeps<'a>) -> ApiResult<&'a EsopReader> {
    deps.reader.ok_or_else(|| {
        ApiError::coded(
            501,
            "ESOP_NOT_CONFIGURED",
            "Set ESOP_WORKBOOK_URL and run in graph mode to enable ESOP.",
        )
    })
}

/// `graphTokenFromHeader`: the trimmed `X-MS-Graph-Token` value, or `401 GRAPH_TOKEN_REQUIRED`.
fn graph_token(req: &Req) -> ApiResult<String> {
    match req.header("x-ms-graph-token") {
        Some(header) if !js_trim(&header).is_empty() => Ok(js_trim(&header).to_string()),
        _ => Err(ApiError::coded(
            401,
            "GRAPH_TOKEN_REQUIRED",
            "Missing X-MS-Graph-Token header.",
        )),
    }
}

/// The `EXPENSES_GRAPH_WRITES=false` refusal; it must come before any external request.
fn writes_allowed(reader: &EsopReader) -> ApiResult<()> {
    if reader.writes_enabled() {
        Ok(())
    } else {
        Err(writes_disabled())
    }
}
