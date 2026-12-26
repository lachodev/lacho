//! Built-in web analytics: turn it on per app, and read the numbers.

use axum::http::Method;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::accounts::scopes;
use crate::analytics::{Query, SessionKind};
use crate::api::op::{lenient, op, ApiError, Ctx, NoInput, Op, Reply};
use crate::db;

pub fn ops() -> Vec<Op> {
    vec![
        op(
            "analytics.get",
            Method::GET,
            "/v1/apps/{app}/analytics",
            "Web analytics for an app: visitors, visits, page views, bounce rate and visit duration against the period before, a time series, and the top pages, entry and exit pages, sources, referrers, UTM tags, countries, devices, browsers and their versions, operating systems (with iOS and Android versions) and custom events. period is today, 24h, 7d (default), 30d, month, 12m or all; or give from and to as Unix seconds. Filter by any dimension (page, entry, exit, source, referrer, utm_medium, utm_campaign, country, device, browser, browser_version, os, os_version, event); the value (none) matches visits without one, such as Direct for source.",
            get,
        ),
        op(
            "analytics.sessions",
            Method::GET,
            "/v1/apps/{app}/analytics/sessions",
            "Visits newest first, each with its pages and events in order, source, country, device, browser and OS. Same period and filters as analytics.get. kind is all, bounced, engaged or events; counts has the size of each. Pass cursor back as before for the next page. visitor is a hash that changes every day, never a person.",
            sessions,
        ),
        op(
            "analytics.events",
            Method::GET,
            "/v1/apps/{app}/analytics/events",
            "Custom events (sent with lacho.track) newest first, with their properties and the visit they belong to. Same period and filters as analytics.get.",
            events,
        ),
        op(
            "analytics.update",
            Method::PATCH,
            "/v1/apps/{app}/analytics",
            "Turn built-in analytics on or off for an app. When on, the edge adds a small script to the app's HTML pages and counts page views at /_lacho/e on the app's own host. No cookies; visitors are counted with a hash that changes every day.",
            update,
        ),
        op(
            "analytics.geoip",
            Method::GET,
            "/v1/analytics/geoip",
            "Country lookup for analytics on this server: whether the DB-IP country database is installed, which database is in use, and when it was built.",
            geoip,
        ),
        op(
            "analytics.geoip_set",
            Method::PUT,
            "/v1/analytics/geoip",
            "Turn country lookup on or off for the whole server. On downloads DB-IP's free IP to Country Lite database (CC BY 4.0, about 4 MB) into the server's geoip folder and refreshes it monthly; turning it on again fetches the latest edition now. Off deletes it.",
            geoip_set,
        ),
    ]
}

#[derive(Deserialize, JsonSchema)]
struct GetInput {
    #[serde(flatten)]
    range: RangeInput,
    /// Rows per breakdown, 1 to 1000. Default 10.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    limit: Option<i64>,
    /// Only these breakdowns, comma separated (for example page,entry,exit). Default all.
    dims: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct SessionsInput {
    #[serde(flatten)]
    range: RangeInput,
    /// all (default), bounced, engaged (more than one page or an event) or events.
    kind: Option<String>,
    /// The cursor of the previous page.
    before: Option<String>,
    /// Visits per page, 1 to 200. Default 50.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
struct EventsInput {
    #[serde(flatten)]
    range: RangeInput,
    /// 1 to 200. Default 50.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    limit: Option<i64>,
}

/// The app, the period and the filters; shared by the analytics reads.
#[derive(Deserialize, JsonSchema)]
struct RangeInput {
    app: String,
    period: Option<String>,
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    from: Option<i64>,
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    to: Option<i64>,
    /// Minutes east of UTC for days and hours (the browser's -getTimezoneOffset()).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    tz_offset: Option<i64>,
    page: Option<String>,
    entry: Option<String>,
    exit: Option<String>,
    source: Option<String>,
    referrer: Option<String>,
    utm_medium: Option<String>,
    utm_campaign: Option<String>,
    country: Option<String>,
    device: Option<String>,
    browser: Option<String>,
    browser_version: Option<String>,
    os: Option<String>,
    os_version: Option<String>,
    event: Option<String>,
}

/// `[from, to)` for a named period, in the viewer's time zone.
fn range(period: &str, now: i64, tz_offset_min: i64) -> Option<(i64, i64)> {
    let off = tz_offset_min * 60;
    let day_start = (now + off).div_euclid(86_400) * 86_400 - off;
    Some(match period {
        "today" => (day_start, day_start + 86_400),
        "24h" => (now - 86_400, now),
        "7d" => (day_start - 6 * 86_400, day_start + 86_400),
        "30d" => (day_start - 29 * 86_400, day_start + 86_400),
        "month" => {
            let local = chrono::DateTime::from_timestamp(now + off, 0)?.date_naive();
            let first = chrono::NaiveDate::from_ymd_opt(
                chrono::Datelike::year(&local),
                chrono::Datelike::month(&local),
                1,
            )?;
            let start = first.and_hms_opt(0, 0, 0)?.and_utc().timestamp() - off;
            (start, day_start + 86_400)
        }
        "12m" => (day_start - 364 * 86_400, day_start + 86_400),
        "all" => (0, day_start + 86_400),
        _ => return None,
    })
}

/// The app's id and the query `input` describes.
async fn query(ctx: &Ctx, input: RangeInput) -> Result<(String, Query, i64), ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    let now = chrono::Utc::now().timestamp();
    let tz = input.tz_offset.unwrap_or(0).clamp(-14 * 60, 14 * 60);
    let (mut from, mut to) = match (input.from, input.to) {
        (Some(f), Some(t)) => (f, t),
        (None, None) => {
            let period = input.period.as_deref().unwrap_or("7d");
            range(period, now, tz).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "unknown period `{period}`: use today, 24h, 7d, 30d, month, 12m or all"
                ))
            })?
        }
        _ => return Err(ApiError::bad_request("give both from and to, or neither")),
    };
    if to <= from {
        return Err(ApiError::bad_request("to must be after from"));
    }
    if to - from > 5 * 366 * 86_400 {
        from = to - 5 * 366 * 86_400;
    }
    to = to.min(now + 86_400);
    let mut filters = Vec::new();
    for (dim, value) in [
        ("page", input.page),
        ("entry", input.entry),
        ("exit", input.exit),
        ("source", input.source),
        ("referrer", input.referrer),
        ("utm_medium", input.utm_medium),
        ("utm_campaign", input.utm_campaign),
        ("country", input.country),
        ("device", input.device),
        ("browser", input.browser),
        ("browser_version", input.browser_version),
        ("os", input.os),
        ("os_version", input.os_version),
        ("event", input.event),
    ] {
        let Some(v) = value.filter(|v| !v.is_empty()) else { continue };
        let v = if v == "(none)" { String::new() } else { v };
        if v.is_empty() && matches!(dim, "page" | "event") {
            continue;
        }
        filters.push((dim.to_string(), v));
    }
    let q = Query {
        app_id: app.app_id.clone(),
        from,
        to,
        tz_offset_min: tz,
        filters,
        limit: 10,
    };
    Ok((app.app_id, q, now))
}

fn filters_json(q: &Query) -> serde_json::Value {
    json!(q
        .filters
        .iter()
        .map(|(d, v)| json!({ "dimension": d, "value": if v.is_empty() { None } else { Some(v) } }))
        .collect::<Vec<_>>())
}

async fn get(ctx: Ctx, input: GetInput) -> Result<Reply, ApiError> {
    let (app_id, mut q, now) = query(&ctx, input.range).await?;
    q.limit = input.limit.unwrap_or(10);
    let dims: Option<Vec<String>> = input
        .dims
        .filter(|d| !d.trim().is_empty())
        .map(|d| d.split(',').map(|x| x.trim().to_string()).collect());
    let mut report = ctx.core.analytics.report(&q, now, dims.as_deref()).await?;
    report["app"] = json!(app_id);
    report["enabled"] = json!(db::app_analytics(&ctx.core.db, &app_id).await?);
    report["filters"] = filters_json(&q);
    Reply::ok(report)
}

async fn sessions(ctx: Ctx, input: SessionsInput) -> Result<Reply, ApiError> {
    let kind = match input.kind.as_deref().filter(|k| !k.is_empty()) {
        None => SessionKind::All,
        Some(k) => SessionKind::parse(k).ok_or_else(|| {
            ApiError::bad_request(format!("unknown kind `{k}`: use all, bounced, engaged or events"))
        })?,
    };
    let before = match input.before.as_deref().filter(|b| !b.is_empty()) {
        None => None,
        Some(b) => Some(
            b.split_once(':')
                .and_then(|(t, i)| Some((t.parse().ok()?, i.parse().ok()?)))
                .ok_or_else(|| ApiError::bad_request("before is the cursor of the previous page"))?,
        ),
    };
    let (_, q, _) = query(&ctx, input.range).await?;
    let mut out = ctx
        .core
        .analytics
        .sessions(&q, kind, before, input.limit.unwrap_or(50))
        .await?;
    out["from"] = json!(q.from);
    out["to"] = json!(q.to);
    out["filters"] = filters_json(&q);
    Reply::ok(out)
}

async fn events(ctx: Ctx, input: EventsInput) -> Result<Reply, ApiError> {
    let (_, q, _) = query(&ctx, input.range).await?;
    let items = ctx.core.analytics.recent_events(&q, input.limit.unwrap_or(50)).await?;
    Reply::ok(json!({ "items": items, "filters": filters_json(&q) }))
}

#[derive(Deserialize, JsonSchema)]
struct UpdateInput {
    app: String,
    enabled: bool,
}

async fn update(ctx: Ctx, input: UpdateInput) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    db::set_app_analytics(&ctx.core.db, &app.app_id, input.enabled).await?;
    ctx.core.reconcile_routes().await?;
    Reply::ok(json!({ "app": app.app_id, "enabled": input.enabled }))
}

async fn geoip(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    super::operator(&ctx)?;
    Reply::ok(ctx.core.analytics.geoip_status())
}

#[derive(Deserialize, JsonSchema)]
struct GeoipInput {
    enabled: bool,
}

async fn geoip_set(ctx: Ctx, input: GeoipInput) -> Result<Reply, ApiError> {
    super::operator(&ctx)?;
    let status = if input.enabled {
        ctx.core
            .analytics
            .geoip_download()
            .await
            .map_err(|e| ApiError::upstream(e.to_string()))?
    } else {
        ctx.core.analytics.geoip_remove()?
    };
    Reply::ok(status)
}

#[cfg(test)]
mod tests {
    use super::range;

    #[test]
    fn periods() {
        let now = 1_767_268_800; // 2026-01-01 12:00 UTC
        let day = 1_767_225_600;
        assert_eq!(range("today", now, 0), Some((day, day + 86_400)));
        assert_eq!(range("7d", now, 0), Some((day - 6 * 86_400, day + 86_400)));
        assert_eq!(range("24h", now, 0), Some((now - 86_400, now)));
        // UTC+3: the local day started at 21:00 UTC the day before.
        assert_eq!(range("today", now, 180).unwrap().0, day - 3 * 3600);
        assert_eq!(range("month", now, 0).unwrap().0, day);
        assert!(range("week", now, 0).is_none());
    }
}
