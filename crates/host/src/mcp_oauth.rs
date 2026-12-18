//! Browser authorization uses the selected Host's private registry. The public
//! GET bridge exchanges nothing: a same-origin POST restores login cookies.
use crate::{error::{blocking, ApiError}, Host};
use aros_protocol::{McpOAuthAuthorizeRequest, McpOAuthCallback, McpOAuthStatus};
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{Html, IntoResponse, Response},
    Json,
};
use sha2::{Digest, Sha256};

const COOKIE: &str = "aros_mcp_oauth_browser";
impl Host {
    pub fn mcp_oauth_launch_matches(&self, ticket: &str) -> Result<bool, String> {
        self.harness
            .mcp_oauth_launch_matches(ticket)
            .map_err(|e| e.to_string())
    }
    pub fn mcp_oauth_external_callback_matches(
        &self,
        state: &str,
        headers: &HeaderMap,
    ) -> Result<bool, String> {
        let Some(cookie) = browser(headers) else {
            return Ok(false);
        };
        self.harness
            .mcp_oauth_external_callback_matches(state, &binding(&cookie))
            .map_err(|e| e.to_string())
    }
    pub async fn launch_mcp_oauth(&self, ticket: &str) -> Response {
        launch_for_host(self, ticket)
            .await
            .unwrap_or_else(IntoResponse::into_response)
    }
    pub async fn finish_mcp_oauth(
        &self,
        headers: HeaderMap,
        callback: McpOAuthCallback,
    ) -> Response {
        complete(State(self.clone()), headers, Json(callback))
            .await
            .unwrap_or_else(IntoResponse::into_response)
    }
    pub fn with_mcp_oauth_public_origin(mut self, origin: &str) -> Result<Self, String> {
        let url = reqwest::Url::parse(origin).map_err(|_| "Invalid MCP OAuth public_origin")?;
        let loopback = url.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("localhost")
                || h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err("MCP OAuth public_origin must be an HTTPS origin or a supported HTTP loopback origin, without a path, credentials or query".into());
        }
        self.mcp_oauth_public_origin = Some(url.origin().ascii_serialization());
        Ok(self)
    }
}
fn browser(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| part.trim().strip_prefix(&format!("{COOKIE}=")))
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
}
fn new_browser() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| ApiError::invalid("Secure authorization randomness is unavailable"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn binding(browser: &str) -> String {
    format!("{:x}", Sha256::digest(browser.as_bytes()))
}
fn output(status: McpOAuthStatus) -> Response {
    let mut response = Json(status).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
fn cookie_header(cookie: &str, origin: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{COOKIE}={cookie}; Path=/; HttpOnly; SameSite=Lax; Max-Age=86400{}",
        if origin.starts_with("https:") {
            "; Secure"
        } else {
            ""
        }
    ))
    .unwrap()
}
#[derive(serde::Deserialize)]
pub struct LaunchQuery {
    ticket: String,
}
pub async fn launch(State(host): State<Host>, Query(query): Query<LaunchQuery>) -> Response {
    host.launch_mcp_oauth(&query.ticket).await
}
async fn launch_for_host(host: &Host, ticket: &str) -> Result<Response, ApiError> {
    let origin = host
        .mcp_oauth_public_origin
        .as_deref()
        .ok_or_else(|| ApiError::invalid("MCP OAuth public_origin is not configured"))?;
    let cookie = new_browser()?;
    let authorization = host
        .harness
        .launch_mcp_oauth(ticket, &binding(&cookie))
        .await?;
    let url = reqwest::Url::parse(&authorization)
        .map_err(|_| ApiError::invalid("OAuth authorization URL is invalid"))?;
    let redirect = url
        .query_pairs()
        .find(|(key, _)| key == "redirect_uri")
        .map(|(_, value)| value.into_owned());
    if !redirect.as_ref().is_some_and(|uri| {
        uri == &format!("{origin}/v1/mcp/oauth/callback")
            || uri == &format!("{origin}/api/v1/mcp/oauth/callback")
    }) {
        return Err(ApiError::invalid(
            "OAuth callback origin changed; begin authorization again",
        ));
    }
    let mut response = axum::response::Redirect::temporary(&authorization).into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, cookie_header(&cookie, origin));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    Ok(response)
}
pub async fn status(
    State(host): State<Host>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let status = blocking(move || {
        let mut status = host.harness.mcp_oauth_status(&id)?;
        if let (Some(origin), Some(cookie)) =
            (host.mcp_oauth_public_origin.as_deref(), browser(&headers))
        {
            status.launch_url = host
                .harness
                .mcp_oauth_launch_ticket(&id, &binding(&cookie))?
                .map(|ticket| format!("{origin}/v1/mcp/oauth/launch?ticket={ticket}"));
        }
        Ok(status)
    }).await?;
    Ok(output(status))
}
pub async fn clear(State(host): State<Host>, Path(id): Path<String>) -> Result<Response, ApiError> {
    Ok(output(host.harness.clear_mcp_oauth(&id).await?))
}
pub async fn authorize(
    State(host): State<Host>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<McpOAuthAuthorizeRequest>,
) -> Result<Response, ApiError> {
    let origin=host.mcp_oauth_public_origin.as_deref().ok_or_else(||ApiError::invalid("Configure the Host public_origin (or actual loopback callback origin) before MCP authorization"))?;
    let canonical = format!("{origin}/v1/mcp/oauth/callback");
    let redirect = request.redirect_uri.as_deref().unwrap_or(&canonical);
    if redirect != canonical && redirect != format!("{origin}/api/v1/mcp/oauth/callback") {
        return Err(ApiError::invalid(
            "OAuth redirect_uri must use the configured product origin and supported callback path",
        ));
    }
    let cookie = browser(&headers).map(Ok).unwrap_or_else(new_browser)?;
    let mut status = host
        .harness
        .authorize_mcp_oauth(&id, redirect, &binding(&cookie))
        .await?;
    let harness = host.harness.clone();
    let browser_binding = binding(&cookie);
    status.launch_url = blocking(move || harness.mcp_oauth_launch_ticket(&id, &browser_binding))
        .await?
        .map(|ticket| format!("{origin}/v1/mcp/oauth/launch?ticket={ticket}"));
    let mut response = output(status);
    response
        .headers_mut()
        .insert(header::SET_COOKIE, cookie_header(&cookie, origin));
    Ok(response)
}
pub async fn complete(
    State(host): State<Host>,
    headers: HeaderMap,
    Json(callback): Json<McpOAuthCallback>,
) -> Result<Response, ApiError> {
    let browser = browser(&headers).ok_or_else(|| {
        ApiError::invalid("Open the authorization link in this browser before completing it")
    })?;
    let (status, ready) = host
        .harness
        .complete_mcp_oauth(callback, &binding(&browser))
        .await?;
    for id in ready {
        host.drive(id);
    }
    Ok(output(status))
}

/// Mount this GET handler before server authentication; mount its POST on the
/// ordinary authenticated tenant router. No code/state is embedded in HTML.
pub async fn mcp_oauth_callback_page() -> Response {
    let nonce = match new_browser() {
        Ok(nonce) => nonce,
        Err(error) => return error.into_response(),
    };
    let html=r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="referrer" content="no-referrer"><title>MCP authorization</title><body><p id="status">Completing MCP authorization…</p><script nonce="__NONCE__">
(async()=>{
 const params=new URLSearchParams(location.search), body={};
 for(const key of ['state','code','iss','error']) if(params.has(key)) body[key]=params.get(key);
 const target=location.pathname; history.replaceState(null,'',target);
 const output=document.getElementById('status');
 try {
  const reply=await fetch(target,{method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
  const result=await reply.json();
  output.textContent=reply.ok&&result.state==='authorized'?'MCP authorized. You can close this tab and return to your work.':reply.status===401?'Sign in to this product in this browser, then restart authorization.':'Authorization was not completed. Return to the MCP connection panel to retry.';
 } catch (_) {output.textContent='The product could not complete authorization. Return to the MCP connection panel to retry.';}
})();</script></body></html>"#.replace("__NONCE__",&nonce);
    let mut response = Html(html).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("content-security-policy",HeaderValue::from_str(&format!("default-src 'none'; script-src 'nonce-{nonce}'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'")).unwrap());
    response
}
