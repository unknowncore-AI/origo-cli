//! Requests to one explicitly registered peer. Authentication is resolved at the
//! request boundary; failures never become an empty successful catalog.
use super::*;
use aros_protocol::{UniverseNodeInfo, UniversePeer, UniversePullMode, UniversePullRequest};
use aros_universe::{TransferMode, TransferRequest};
use std::time::Duration;

fn peer_error(
    peer: &UniversePeer,
    status: StatusCode,
    code: &str,
    message: &str,
    remote: Option<u16>,
) -> ApiError {
    let mut e = error(status, code, message);
    e.1.retryable = matches!(
        status,
        StatusCode::BAD_GATEWAY
            | StatusCode::GATEWAY_TIMEOUT
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::TOO_MANY_REQUESTS
    );
    e.1.details.insert("peer_id".into(), json!(peer.peer_id));
    if let Some(remote) = remote {
        e.1.details.insert("remote_status".into(), json!(remote));
    }
    e
}
fn transport(peer: &UniversePeer, e: reqwest::Error) -> ApiError {
    if aros_harness::aros_mcp::ConnectionPolicy::denied_destination(&e) {
        denied(peer)
    } else if e.is_timeout() {
        peer_error(
            peer,
            StatusCode::GATEWAY_TIMEOUT,
            "peer_timeout",
            "Selected Universe peer timed out",
            None,
        )
    } else {
        peer_error(
            peer,
            StatusCode::BAD_GATEWAY,
            "peer_unavailable",
            "Selected Universe peer could not complete the request",
            None,
        )
    }
}

fn denied(peer: &UniversePeer) -> ApiError {
    peer_error(peer, StatusCode::FORBIDDEN, "network_destination_unassigned",
        "This Universe peer is not assigned to the research workspace", None)
}
fn protocol(peer: &UniversePeer) -> ApiError {
    peer_error(
        peer,
        StatusCode::BAD_GATEWAY,
        "peer_protocol",
        "Selected peer returned an incompatible Universe response",
        None,
    )
}
fn request(
    exchange: &Exchange,
    peer: &UniversePeer,
    method: reqwest::Method,
    tail: &str,
) -> Result<reqwest::RequestBuilder, ApiError> {
    let url = reqwest::Url::parse(&peer.base_url)
        .and_then(|b| b.join(&format!("v1/universe/{tail}")))
        .map_err(|_| protocol(peer))?;
    exchange.connection_policy.check_url(&url).map_err(|_| denied(peer))?;
    let local = url.host_str().is_some_and(|name| {
        name.eq_ignore_ascii_case("localhost")
            || name
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    // A peer on this machine must never be sent through its system proxy.
    // Remote peers retain the user's configured network route.
    let client = if local {
        &exchange.direct_client
    } else {
        &exchange.client
    };
    let mut request = client
        .request(method, url)
        .timeout(Duration::from_secs(120));
    if let Some(name) = &peer.token_env {
        let token = exchange.connection_policy.environment_credential(name)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                peer_error(
                    peer,
                    StatusCode::FAILED_DEPENDENCY,
                    "peer_credentials",
                    "Selected peer credential reference is not configured",
                    None,
                )
            })?;
        request = request.bearer_auth(token);
    }
    Ok(request)
}
async fn send(
    peer: &UniversePeer,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, ApiError> {
    let response = request.send().await.map_err(|e| transport(peer, e))?;
    if response.status().is_success() {
        return Ok(response);
    }
    let remote = response.status().as_u16();
    let (status, code, message) = match remote {
        401 | 403 => (
            StatusCode::FAILED_DEPENDENCY,
            "peer_forbidden",
            "Selected peer rejected the configured credentials or scope",
        ),
        404 => (
            StatusCode::NOT_FOUND,
            "peer_not_found",
            "Selected object or Universe endpoint was not found at the peer",
        ),
        400 | 409 | 422 => (
            StatusCode::BAD_REQUEST,
            "peer_rejected",
            "Selected peer rejected this query or reference",
        ),
        429 => (
            StatusCode::TOO_MANY_REQUESTS,
            "peer_rate_limited",
            "Selected peer is rate limited",
        ),
        _ => (
            StatusCode::BAD_GATEWAY,
            "peer_unavailable",
            "Selected peer could not complete the request",
        ),
    };
    Err(peer_error(peer, status, code, message, Some(remote)))
}
async fn json_response(
    peer: &UniversePeer,
    response: reqwest::Response,
) -> Result<Value, ApiError> {
    const LIMIT: usize = 16 * 1024 * 1024;
    if response.content_length().is_some_and(|n| n > LIMIT as u64) {
        return Err(protocol(peer));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(bytes) = stream.next().await {
        let bytes = bytes.map_err(|e| transport(peer, e))?;
        if body.len() + bytes.len() > LIMIT {
            return Err(protocol(peer));
        }
        body.extend_from_slice(&bytes);
    }
    let peer = peer.clone();
    tokio::task::spawn_blocking(move || serde_json::from_slice(&body).map_err(|_| protocol(&peer)))
        .await
        .map_err(|e| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "exchange_worker",
                e.to_string(),
            )
        })?
}
pub(super) async fn info(
    exchange: &Exchange,
    peer: &UniversePeer,
) -> Result<UniverseNodeInfo, ApiError> {
    if peer
        .scope
        .project_id
        .as_ref()
        .is_some_and(|s| s.trim().is_empty())
    {
        return Err(ApiError::invalid("remote_project_id must not be empty"));
    }
    let mut req = request(exchange, peer, reqwest::Method::GET, "info")?;
    if let Some(project) = &peer.scope.project_id {
        req = req.query(&[("project_id", project)]);
    }
    let value = json_response(peer, send(peer, req).await?).await?;
    let info: UniverseNodeInfo = serde_json::from_value(value).map_err(|_| protocol(peer))?;
    if info.protocol_version != 1
        || info.origin.is_empty()
        || info.scope.user_id.is_empty()
        || info.scope.workspace_id.is_empty()
        || peer
            .scope
            .project_id
            .as_ref()
            .is_some_and(|p| info.scope.project_id.as_ref() != Some(p))
    {
        return Err(protocol(peer));
    }
    Ok(info)
}
async fn verify(exchange: &Exchange, peer: &UniversePeer) -> Result<(), ApiError> {
    let info = info(exchange, peer).await?;
    if info.origin != peer.origin
        || serde_json::to_value(info.scope).ok() != serde_json::to_value(&peer.scope).ok()
    {
        return Err(peer_error(peer,StatusCode::CONFLICT,"peer_changed","Peer repository identity or bound account changed; register the intended endpoint again",None));
    }
    Ok(())
}
fn selected_project(
    peer: &UniversePeer,
    requested: Option<&str>,
) -> Result<Option<String>, ApiError> {
    if requested.is_some_and(|p| p.trim().is_empty()) {
        return Err(ApiError::invalid("project_id must not be empty"));
    }
    if let (Some(bound), Some(requested)) = (&peer.scope.project_id, requested) {
        if bound != requested {
            return Err(peer_error(
                peer,
                StatusCode::FORBIDDEN,
                "scope_mismatch",
                "Query cannot widen or change the registered peer project",
                None,
            ));
        }
    }
    Ok(requested
        .map(str::to_owned)
        .or_else(|| peer.scope.project_id.clone()))
}
fn validate_record(
    peer: &UniversePeer,
    project: Option<&str>,
    record: &Value,
) -> Result<(), ApiError> {
    let object: aros_protocol::UniverseObject =
        serde_json::from_value(record.clone()).map_err(|_| protocol(peer))?;
    if object.scope.user_id != peer.scope.user_id
        || object.scope.workspace_id != peer.scope.workspace_id
        || (project.is_some()
            && object.scope.project_id.is_some()
            && object.scope.project_id.as_deref() != project)
    {
        return Err(protocol(peer));
    }
    Ok(())
}
pub(super) async fn query(
    State(host): State<Host>,
    Path((id, action)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let exchange = exchange(&host)?;
    let lookup = exchange.clone();
    let peer = peers::registry(move || lookup.peers.get(&id)).await?;
    let query = discovery::CatalogQuery::parse(&action, body)?;
    let project = selected_project(&peer, query.project())?;
    let body = query.body(project.as_deref())?;
    verify(&exchange, &peer).await?;
    let mut value = json_response(
        &peer,
        send(
            &peer,
            request(&exchange, &peer, reqwest::Method::POST, &action)?.json(&body),
        )
        .await?,
    )
    .await?;
    tokio::task::spawn_blocking(move || {
        if value["repository_origin"] != peer.origin {
            return Err(protocol(&peer));
        }
        match action.as_str() {
            "read" => {
                serde_json::from_value::<aros_protocol::UniverseReadPage>(value.clone())
                    .map_err(|_| protocol(&peer))?;
                if value["ref"] != body["ref"] || value["object"]["ref"] != body["ref"] {
                    return Err(protocol(&peer));
                }
                validate_record(&peer, project.as_deref(), &value["object"])?;
            }
            "find" | "history" => {
                let page: aros_protocol::UniverseObjectPage =
                    serde_json::from_value(value.clone()).map_err(|_| protocol(&peer))?;
                for object in page.items {
                    validate_record(&peer, project.as_deref(), &json!(object))?;
                }
            }
            "related" => {
                let page: aros_protocol::UniverseRelationPage =
                    serde_json::from_value(value.clone()).map_err(|_| protocol(&peer))?;
                let direction = body["direction"].as_str().unwrap_or("out");
                if page.items.iter().any(|r| match direction {
                    "in" => json!(r.target) != body["ref"],
                    "both" => json!(r.subject) != body["ref"] && json!(r.target) != body["ref"],
                    _ => json!(r.subject) != body["ref"],
                }) {
                    return Err(protocol(&peer));
                }
            }
            _ => unreachable!(),
        }
        value["peer_id"] = json!(peer.peer_id);
        Ok(Json(value).into_response())
    })
    .await
    .map_err(|e| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "exchange_worker",
            e.to_string(),
        )
    })?
}

fn receipt(
    peer: &UniversePeer,
    request: &UniversePullRequest,
    target: &aros_universe::Scope,
    mut result: Value,
) -> Value {
    let copy = matches!(request.mode, UniversePullMode::Copy);
    let refs = if copy {
        json!([result["ref"]])
    } else {
        result["refs"].clone()
    };
    let mut value = json!({"mode":request.mode,"peer_id":peer.peer_id,"source_ref":request.r#ref,
        "target_scope":target,"refs":refs,"imported_count":if copy{json!(result["copied_count"].as_u64().unwrap_or(1))}else{result["imported_count"].clone()},
        "existing_count":if copy{json!(0)}else{result["existing_count"].clone()}});
    if copy {
        if let Some(object) = result.as_object_mut() {
            object.remove("copied_count");
        }
        value["object"] = result;
    } else {
        value["bundle_sha256"] = result["bundle_sha256"].clone();
        for key in ["refs_count", "next_refs_cursor"] {
            if let Some(field) = result.get(key) {
                value[key] = field.clone();
            }
        }
    }
    value
}
pub(super) async fn pull(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(input): Json<UniversePullRequest>,
) -> Result<Json<Value>, ApiError> {
    let exchange = exchange(&host)?;
    let lookup = exchange.clone();
    let peer = peers::registry(move || lookup.peers.get(&id)).await?;
    let target = discovery::scope(&exchange, input.target_project_id.as_deref())?;
    let transfer = TransferRequest {
        command_id: input.command_id.clone(),
        peer_id: peer.peer_id.clone(),
        repository_origin: peer.origin.clone(),
        source_scope: serde_json::from_value(json!(peer.scope)).map_err(|_| protocol(&peer))?,
        target_scope: target.clone(),
        reference: discovery::reference(input.r#ref.clone()),
        mode: if matches!(input.mode, UniversePullMode::Copy) {
            TransferMode::Copy
        } else {
            TransferMode::Import
        },
    };
    let check = exchange.clone();
    let replay = transfer.clone();
    if let Some(result) = blocking(move || check.store()?.transfer_receipt(&replay)).await? {
        return Ok(Json(receipt(&peer, &input, &target, result)));
    }
    if transfer.mode == TransferMode::Import
        && (target.user_id != peer.scope.user_id || target.workspace_id != peer.scope.workspace_id)
    {
        return Err(error(
            StatusCode::CONFLICT,
            "scope_mismatch",
            "Import retains the remote owner; select copy to publish into this local scope",
        ));
    }
    verify(&exchange, &peer).await?;
    let prepared = json_response(
        &peer,
        send(
            &peer,
            request(&exchange, &peer, reqwest::Method::POST, "bundles/export")?
                .json(&json!({"refs":[input.r#ref],"project_id":peer.scope.project_id})),
        )
        .await?,
    )
    .await?;
    let prepared = &prepared["result"];
    let hash = prepared["bundle_sha256"]
        .as_str()
        .ok_or_else(|| protocol(&peer))?
        .to_owned();
    digest(&hash).map_err(|_| protocol(&peer))?;
    let size = prepared["size_bytes"]
        .as_u64()
        .filter(|s| *s <= MAX_BYTES)
        .ok_or_else(|| protocol(&peer))?;
    if prepared["repository_origin"] != peer.origin || prepared["refs"] != json!([input.r#ref]) {
        return Err(protocol(&peer));
    }
    // Export caches are content-addressed and shared with other readers. Their
    // existing explicit release API owns removal; a pull has no exclusive lease.
    let staging = download(&exchange, &peer, &hash, size).await?;
    let apply = exchange.clone();
    let result = blocking(move || {
        apply
            .store()?
            .receive_version(&transfer, &staging.path().to_string_lossy(), &hash)
    })
    .await?;
    Ok(Json(receipt(&peer, &input, &target, result)))
}
async fn download(
    exchange: &Exchange,
    peer: &UniversePeer,
    hash: &str,
    size: u64,
) -> Result<tempfile::NamedTempFile, ApiError> {
    let response = send(
        peer,
        request(
            exchange,
            peer,
            reqwest::Method::GET,
            &format!("bundles/{hash}"),
        )?,
    )
    .await?;
    if response
        .content_length()
        .is_some_and(|length| length != size)
    {
        return Err(protocol(peer));
    }
    let staging =
        tempfile::NamedTempFile::new_in(&exchange.staging).map_err(|e| domain_error(e.into()))?;
    let mut output =
        tokio::fs::File::from_std(staging.reopen().map_err(|e| domain_error(e.into()))?);
    let mut digest = Sha256::new();
    let mut seen = 0u64;
    let mut stream = response.bytes_stream();
    while let Some(bytes) = stream.next().await {
        let bytes = bytes.map_err(|e| transport(peer, e))?;
        seen += bytes.len() as u64;
        if seen > size {
            return Err(protocol(peer));
        }
        digest.update(&bytes);
        output
            .write_all(&bytes)
            .await
            .map_err(|e| domain_error(e.into()))?;
    }
    if seen != size || format!("{:x}", digest.finalize()) != hash {
        return Err(peer_error(
            peer,
            StatusCode::BAD_GATEWAY,
            "peer_integrity",
            "Peer archive did not match its pinned hash and size",
            None,
        ));
    }
    output
        .sync_all()
        .await
        .map_err(|e| domain_error(e.into()))?;
    drop(output);
    Ok(staging)
}
